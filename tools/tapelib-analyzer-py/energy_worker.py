#!/usr/bin/env python3
"""
Tapelib Reference External Analyzer Worker (stdlib-only Python 3, zero third-party deps).

Proves language-agnostic extensibility of `/v1/jobs/analyze/*` over HTTPS + mTLS:
1. Claims an `audio.energy` job via `POST /v1/jobs/analyze/claim`.
2. Streams server-prepared mono WAV audio via `GET /v1/jobs/analyze/{id}/input/0`
   (authenticated with `x-tapelib-lease-token`, zero access to raw video originals).
3. Computes deterministic per-second RMS and peak dBFS (`audio.energy@1` JSONL).
4. Uploads observations via `PUT /v1/jobs/analyze/{id}/result` and publishes via
   `POST /v1/jobs/analyze/{id}/complete`.
"""

import argparse
import json
import math
import ssl
import struct
import tempfile
import urllib.error
import urllib.parse
import urllib.request
import wave
from pathlib import Path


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
    with urllib.request.urlopen(req, context=ctx, timeout=60) as resp:
        if resp.status == 204:
            return None
        return json.loads(resp.read().decode("utf-8"))


def analyze_wav(wav_path: Path) -> tuple[list[dict], int]:
    observations = []
    with wave.open(str(wav_path), "rb") as w:
        sr = w.getframerate()
        ch = w.getnchannels()
        sw = w.getsampwidth()
        total_frames = w.getnframes()
        if sw != 2:
            raise ValueError(f"expected 16-bit PCM WAV, got {sw * 8}-bit")
        duration_us = round((total_frames / max(sr, 1)) * 1_000_000)
        window_frames = max(sr, 1)  # 1-second windows
        offset_frames = 0
        while offset_frames < total_frames:
            raw = w.readframes(window_frames)
            n_frames = len(raw) // (sw * ch)
            if n_frames == 0:
                break
            samples = struct.unpack(f"<{n_frames * ch}h", raw)
            sq_sum = 0.0
            peak = 0
            for s in samples:
                a = abs(s)
                if a > peak:
                    peak = a
                sq_sum += float(s) * float(s)
            rms = math.sqrt(sq_sum / max(len(samples), 1)) / 32768.0
            peak_norm = peak / 32768.0
            rms_db = round(20.0 * math.log10(max(rms, 1e-6)), 2)
            peak_db = round(20.0 * math.log10(max(peak_norm, 1e-6)), 2)
            start_us = round((offset_frames / sr) * 1_000_000)
            end_us = round(((offset_frames + n_frames) / sr) * 1_000_000)
            observations.append(
                {
                    "kind": "audio.energy",
                    "schema": 1,
                    "start_us": start_us,
                    "end_us": end_us,
                    "payload": {
                        "rms_db": rms_db,
                        "peak_db": peak_db,
                        "silent": rms_db < -50.0,
                    },
                }
            )
            offset_frames += n_frames
    return observations, duration_us


def run_once(base_url: str, ctx: ssl.SSLContext, analyzer_id: str) -> bool:
    base = base_url.rstrip("/")
    claim = request_json(
        ctx,
        "POST",
        f"{base}/v1/jobs/analyze/claim",
        payload={"analyzers": [analyzer_id], "lease_seconds": 300},
    )
    if claim is None:
        return False

    job_id = claim["job_id"]
    token = claim["lease_token"]
    encoded_id = urllib.parse.quote(job_id, safe="")
    headers = {"x-tapelib-lease-token": token}

    with tempfile.TemporaryDirectory(prefix="tapelib-py-analyzer-") as tmpdir:
        wav_path = Path(tmpdir) / "input.wav"
        try:
            in_url = base + claim["inputs"][0]["url"]
            req = urllib.request.Request(in_url, headers=headers, method="GET")
            with urllib.request.urlopen(req, context=ctx, timeout=120) as resp:
                wav_path.write_bytes(resp.read())

            obs, duration_us = analyze_wav(wav_path)
            jsonl = "\n".join(json.dumps(o, separators=(",", ":")) for o in obs) + "\n"
            put_req = urllib.request.Request(
                f"{base}/v1/jobs/analyze/{encoded_id}/result",
                data=jsonl.encode("utf-8"),
                headers={**headers, "Content-Type": "application/octet-stream"},
                method="PUT",
            )
            with urllib.request.urlopen(put_req, context=ctx, timeout=60) as resp:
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
            request_json(
                ctx,
                "POST",
                f"{base}/v1/jobs/analyze/{encoded_id}/fail",
                payload={"lease_token": token, "kind": "retryable", "error": str(exc)},
            )
            raise


def main() -> None:
    ap = argparse.ArgumentParser(description="Tapelib reference Python audio-energy analyzer")
    ap.add_argument("--server", required=True, help="Server base URL (https://...)")
    ap.add_argument("--ca", required=True, help="CA certificate PEM")
    ap.add_argument("--cert", required=True, help="Analyzer client cert PEM (CN=analyzer:<name>)")
    ap.add_argument("--key", required=True, help="Analyzer client key PEM")
    ap.add_argument("--analyzer-id", default="audio.energy", help="Registered analyzer ID")
    args = ap.parse_args()
    ctx = make_ssl_context(args.ca, args.cert, args.key)
    processed = 0
    while run_once(args.server, ctx, args.analyzer_id):
        processed += 1
    print(json.dumps({"processed": processed}))


if __name__ == "__main__":
    main()
