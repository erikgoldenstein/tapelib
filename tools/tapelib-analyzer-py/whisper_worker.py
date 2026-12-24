#!/usr/bin/env python3
"""
Tapelib Local Whisper Speech-to-Text Analyzer Worker (`speech.whisper` v1).

Connects over HTTPS + mTLS (`Role::Analyzer` or `Role::Worker`), claims `speech.whisper` jobs,
downloads the server-prepared 16 kHz mono WAV (`GET /v1/jobs/analyze/{id}/input/0`), runs local
Whisper transcription (`faster-whisper`, `whisper-cli`, or `whisper` CLI), and uploads validated
`speech.segment@1` observations back to Tapelib.
"""

import argparse
import gc
import json
import math
import shutil
import ssl
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import wave
from pathlib import Path

_FASTER_WHISPER_CACHE: dict[str, object] = {"key": None, "model": None, "last_used": 0.0}


def maybe_unload_faster_whisper(idle_unload_s: float) -> None:
    if idle_unload_s <= 0.0 or _FASTER_WHISPER_CACHE["model"] is None:
        return
    if (time.monotonic() - float(_FASTER_WHISPER_CACHE["last_used"])) >= idle_unload_s:
        _FASTER_WHISPER_CACHE["model"] = None
        _FASTER_WHISPER_CACHE["key"] = None
        gc.collect()
        try:
            import torch  # type: ignore

            if torch.cuda.is_available():
                torch.cuda.empty_cache()
        except Exception:
            pass


def make_ssl_context(ca: str, cert: str, key: str) -> ssl.SSLContext:
    ctx = ssl.create_default_context(cafile=ca)
    ctx.load_cert_chain(certfile=cert, keyfile=key)
    return ctx


def request_json(ctx: ssl.SSLContext, method: str, url: str, payload=None, headers=None):
    hdrs = {"Accept": "application/json"}
    if headers:
        hdrs.update(headers)
    data = None
    if payload is not None:
        data = json.dumps(payload).encode("utf-8")
        hdrs["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    with urllib.request.urlopen(req, context=ctx, timeout=120) as resp:
        if resp.status == 204:
            return None
        return json.loads(resp.read().decode("utf-8"))


def wav_duration_us(wav_path: Path) -> int:
    with wave.open(str(wav_path), "rb") as w:
        sr = max(w.getframerate(), 1)
        return round((w.getnframes() / sr) * 1_000_000)


def transcribe_faster_whisper(
    wav_path: Path, model_name: str, device: str, language: str | None
) -> list[dict]:
    from faster_whisper import WhisperModel  # type: ignore

    compute = "float16" if device == "cuda" else "int8"
    cache_key = (model_name, device, compute)
    if _FASTER_WHISPER_CACHE["key"] != cache_key or _FASTER_WHISPER_CACHE["model"] is None:
        _FASTER_WHISPER_CACHE["model"] = WhisperModel(model_name, device=device, compute_type=compute)
        _FASTER_WHISPER_CACHE["key"] = cache_key
    _FASTER_WHISPER_CACHE["last_used"] = time.monotonic()
    model = _FASTER_WHISPER_CACHE["model"]
    segments, info = model.transcribe(
        str(wav_path),
        language=language,
        vad_filter=True,
        beam_size=5,
    )
    detected_lang = getattr(info, "language", None) or language
    out = []
    for seg in segments:
        text = (seg.text or "").strip()
        if not text:
            continue
        start_us = max(0, round(float(seg.start) * 1_000_000))
        end_us = max(start_us, round(float(seg.end) * 1_000_000))
        avg_logprob = getattr(seg, "avg_logprob", None)
        conf = None
        if isinstance(avg_logprob, (int, float)) and math.isfinite(avg_logprob):
            conf = round(max(0.0, min(1.0, math.exp(avg_logprob))), 4)
        payload = {"text": text}
        if detected_lang:
            payload["language"] = detected_lang
        env = {
            "kind": "speech.segment",
            "schema": 1,
            "start_us": start_us,
            "end_us": end_us,
            "payload": payload,
        }
        if conf is not None:
            env["confidence"] = conf
        out.append(env)
    return out


def transcribe_whisper_cli(
    wav_path: Path, model_path: str, language: str | None, tmpdir: Path
) -> list[dict]:
    exe = shutil.which("whisper-cli") or shutil.which("whisper-cpp")
    if not exe:
        raise RuntimeError("whisper-cli / whisper-cpp binary not found on PATH")
    out_prefix = tmpdir / "whisper_out"
    cmd = [exe, "-m", model_path, "-f", str(wav_path), "-oj", "-of", str(out_prefix)]
    if language:
        cmd.extend(["-l", language])
    subprocess.run(cmd, check=True, capture_output=True, text=True)
    json_path = Path(f"{out_prefix}.json")
    data = json.loads(json_path.read_text(encoding="utf-8"))
    lang = data.get("result", {}).get("language") or language
    out = []
    for item in data.get("transcription", []):
        text = (item.get("text") or "").strip()
        if not text:
            continue
        offsets = item.get("offsets") or {}
        start_us = max(0, int(offsets.get("from", 0)) * 1000)
        end_us = max(start_us, int(offsets.get("to", 0)) * 1000)
        payload = {"text": text}
        if lang:
            payload["language"] = lang
        out.append(
            {
                "kind": "speech.segment",
                "schema": 1,
                "start_us": start_us,
                "end_us": end_us,
                "payload": payload,
            }
        )
    return out


def transcribe_openai_whisper_cli(
    wav_path: Path, model_name: str, language: str | None, tmpdir: Path
) -> list[dict]:
    exe = shutil.which("whisper")
    if not exe:
        raise RuntimeError("openai whisper CLI not found on PATH")
    cmd = [
        exe,
        str(wav_path),
        "--model",
        model_name,
        "--output_format",
        "json",
        "--output_dir",
        str(tmpdir),
    ]
    if language:
        cmd.extend(["--language", language])
    subprocess.run(cmd, check=True, capture_output=True, text=True)
    json_path = tmpdir / f"{wav_path.stem}.json"
    data = json.loads(json_path.read_text(encoding="utf-8"))
    lang = data.get("language") or language
    out = []
    for seg in data.get("segments", []):
        text = (seg.get("text") or "").strip()
        if not text:
            continue
        start_us = max(0, round(float(seg.get("start", 0.0)) * 1_000_000))
        end_us = max(start_us, round(float(seg.get("end", 0.0)) * 1_000_000))
        payload = {"text": text}
        if lang:
            payload["language"] = lang
        out.append(
            {
                "kind": "speech.segment",
                "schema": 1,
                "start_us": start_us,
                "end_us": end_us,
                "payload": payload,
            }
        )
    return out


def transcribe(
    wav_path: Path, backend: str, model: str, device: str, language: str | None, tmpdir: Path
) -> list[dict]:
    if backend == "faster-whisper":
        return transcribe_faster_whisper(wav_path, model, device, language)
    if backend == "whisper-cli":
        return transcribe_whisper_cli(wav_path, model, language, tmpdir)
    if backend == "whisper":
        return transcribe_openai_whisper_cli(wav_path, model, language, tmpdir)
    # auto detection
    try:
        import faster_whisper  # noqa: F401  # type: ignore

        return transcribe_faster_whisper(wav_path, model, device, language)
    except ImportError:
        pass
    if shutil.which("whisper-cli") or shutil.which("whisper-cpp"):
        return transcribe_whisper_cli(wav_path, model, language, tmpdir)
    if shutil.which("whisper"):
        return transcribe_openai_whisper_cli(wav_path, model, language, tmpdir)
    raise RuntimeError(
        "No local Whisper backend available. Install `faster-whisper`, `whisper-cli` (whisper.cpp), or `openai-whisper`."
    )


def run_once(
    base_url: str,
    ctx: ssl.SSLContext,
    analyzer_id: str,
    backend: str,
    model: str,
    device: str,
    language: str | None,
) -> bool:
    base = base_url.rstrip("/")
    claim = request_json(
        ctx,
        "POST",
        f"{base}/v1/jobs/analyze/claim",
        payload={"analyzers": [analyzer_id], "lease_seconds": 600},
    )
    if claim is None:
        return False

    job_id = claim["job_id"]
    token = claim["lease_token"]
    encoded_id = urllib.parse.quote(job_id, safe="")
    headers = {"x-tapelib-lease-token": token}

    with tempfile.TemporaryDirectory(prefix="tapelib-whisper-") as tmp:
        tmpdir = Path(tmp)
        wav_path = tmpdir / "input.wav"
        try:
            in_url = base + claim["inputs"][0]["url"]
            req = urllib.request.Request(in_url, headers=headers, method="GET")
            try:
                with urllib.request.urlopen(req, context=ctx, timeout=180) as resp:
                    wav_path.write_bytes(resp.read())
            except urllib.error.HTTPError as he:
                if he.code == 422:
                    # Silent / no-audio clip -> mark unsupported cleanly so it doesn't retry forever.
                    request_json(
                        ctx,
                        "POST",
                        f"{base}/v1/jobs/analyze/{encoded_id}/fail",
                        payload={
                            "lease_token": token,
                            "kind": "unsupported",
                            "error": "clip has no audio track for speech transcription",
                        },
                    )
                    return True
                raise

            duration_us = wav_duration_us(wav_path)
            obs = transcribe(wav_path, backend, model, device, language, tmpdir)
            jsonl = "".join(json.dumps(o, separators=(",", ":")) + "\n" for o in obs)
            put_req = urllib.request.Request(
                f"{base}/v1/jobs/analyze/{encoded_id}/result",
                data=jsonl.encode("utf-8"),
                headers={**headers, "Content-Type": "application/octet-stream"},
                method="PUT",
            )
            with urllib.request.urlopen(put_req, context=ctx, timeout=120) as resp:
                resp.read()

            request_json(
                ctx,
                "POST",
                f"{base}/v1/jobs/analyze/{encoded_id}/complete",
                payload={
                    "lease_token": token,
                    "duration_us": duration_us,
                    "coverage": {
                        "mode": "full",
                        "spans": [{"start_us": 0, "end_us": duration_us}],
                    },
                },
            )
            return True
        except Exception as exc:
            try:
                request_json(
                    ctx,
                    "POST",
                    f"{base}/v1/jobs/analyze/{encoded_id}/fail",
                    payload={"lease_token": token, "kind": "retryable", "error": str(exc)},
                )
            except Exception:
                pass
            raise


def main() -> None:
    ap = argparse.ArgumentParser(description="Tapelib local Whisper speech analyzer worker")
    ap.add_argument("--server", required=True, help="Server base URL (https://...)")
    ap.add_argument("--ca", required=True, help="CA certificate PEM")
    ap.add_argument("--cert", required=True, help="Client cert PEM (CN=analyzer:<name> or worker:<name>)")
    ap.add_argument("--key", required=True, help="Client key PEM")
    ap.add_argument("--analyzer-id", default="speech.whisper", help="Registered analyzer ID")
    ap.add_argument(
        "--backend",
        default="auto",
        choices=["auto", "faster-whisper", "whisper-cli", "whisper"],
        help="Local Whisper backend",
    )
    ap.add_argument("--model", default="small", help="Whisper model name or GGML model path")
    ap.add_argument("--device", default="auto", help="Device for faster-whisper (auto, cpu, cuda)")
    ap.add_argument("--language", default=None, help="Optional ISO-639-1 language hint (e.g. en, de)")
    ap.add_argument("--daemon", action="store_true", help="Poll continuously instead of exiting when idle")
    ap.add_argument("--interval", type=float, default=15.0, help="Idle poll interval in seconds")
    ap.add_argument(
        "--idle-unload-s",
        type=float,
        default=600.0,
        help="Unload cached faster-whisper GPU model after this many idle seconds (0 disables)",
    )
    args = ap.parse_args()

    ctx = make_ssl_context(args.ca, args.cert, args.key)
    processed = 0
    while True:
        did_work = False
        try:
            while run_once(
                args.server, ctx, args.analyzer_id, args.backend, args.model, args.device, args.language
            ):
                processed += 1
                did_work = True
        except Exception as exc:
            if not args.daemon:
                raise
            print(f"whisper_worker error: {exc}", flush=True)
        if not args.daemon:
            break
        if not did_work:
            maybe_unload_faster_whisper(args.idle_unload_s)
            time.sleep(args.interval)
    print(json.dumps({"processed": processed}))


if __name__ == "__main__":
    main()
