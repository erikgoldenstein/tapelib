#!/usr/bin/env python3
"""
Tapelib Local Semantic Visual Embedding Analyzer Worker (`visual.embed` v1)
+ Live Text-to-Vector Query Encoder Server (`--serve-text-encoder host:port`).

Connects over HTTPS + mTLS (`Role::Analyzer` or `Role::Worker`), claims `visual.embed` jobs,
downloads server-prepared sampled keyframes (`input-0.frames.jsonl`), computes L2-normalized
CLIP/SigLIP embeddings + zero-shot visual concept tags, and uploads validated
`visual.embedding@1` and `visual.tag@1` observations back to Tapelib.

In `--daemon` mode with `--serve-text-encoder 0.0.0.0:18443`, the same process also serves
`POST /encode-text` (`{"text": "sunset over lake"}` -> `{"model": "...", "vector": [...]}`)
and `GET /health` using the shared GPU model with optional `--idle-unload-s` VRAM unloading.
"""

import argparse
import base64
import gc
import io
import json
import math
import ssl
import threading
import time
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

DEFAULT_CONCEPTS = [
    "sunset",
    "sunrise",
    "lake",
    "ocean",
    "river",
    "water",
    "mountain",
    "forest",
    "trees",
    "sky",
    "clouds",
    "snow",
    "rain",
    "night",
    "city",
    "street",
    "architecture",
    "indoor",
    "portrait",
    "people",
    "crowd",
    "animal",
    "bird",
    "dog",
    "cat",
    "drone aerial view",
    "fpv drone flight",
    "car",
    "bicycle",
    "boat",
    "airplane",
    "food",
    "closeup detail",
    "window view",
    "fire",
    "beach",
    "field",
    "bridge",
]

# CLIP-IQA antonym pairs `(pos_label, neg_label, pos_prompt, neg_prompt, pos_thresh, neg_thresh)`.
# Evaluated via a single dot product against the already-computed GPU keyframe embeddings
# (~0.1 ms extra per clip) for decisive perceptual quality & artifact classification.
QUALITY_ANTONYM_PAIRS: list[tuple[str | None, str | None, str, str, float, float]] = [
    (
        "quality:sharp",
        "quality:blurry",
        "a sharp, crisp, in-focus video frame",
        "a blurry, out-of-focus, soft video frame",
        0.72,
        0.28,
    ),
    (
        "quality:analog-breakup",
        None,
        "a video frame with heavy analog static snow, RF interference, and horizontal tearing",
        "a clean video frame without analog static or RF interference",
        0.65,
        0.0,
    ),
    (
        "quality:digital-artifacts",
        None,
        "a heavily compressed pixelated blocky video frame with digital macroblock artifacts",
        "a clean high-bitrate video frame without compression blocking",
        0.68,
        0.0,
    ),
    (
        None,
        "quality:bad-exposure",
        "a well-exposed balanced video frame",
        "a badly overexposed blown-out or pitch-dark underexposed video frame",
        1.0,
        0.28,
    ),
    (
        "quality:cinematic",
        "quality:unusable",
        "high quality professional cinematic video footage",
        "low quality accidental shaky unusable camera footage",
        0.72,
        0.28,
    ),
]


def clip_iqa_pair_prob(pos_sim: float, neg_sim: float, temp: float = 0.04) -> float:
    """Two-class softmax probability for a CLIP-IQA antonym prompt pair."""
    diff = max(-40.0, min(40.0, (pos_sim - neg_sim) / max(temp, 1e-4)))
    return 1.0 / (1.0 + math.exp(-diff))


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


def l2_norm(vec: list[float]) -> list[float]:
    n = math.sqrt(sum(x * x for x in vec))
    if not math.isfinite(n) or n <= 1e-12:
        return vec
    return [round(x / n, 6) for x in vec]


class OpenClipEmbedder:
    def __init__(self, model_name: str, pretrained: str, device: str, concepts: list[str]):
        import open_clip  # type: ignore
        import torch  # type: ignore

        if device == "auto":
            device = "cuda" if torch.cuda.is_available() else "cpu"
        self.torch = torch
        self.device = device
        self.model_id = f"{model_name}:{pretrained}"
        self.model, _, self.preprocess = open_clip.create_model_and_transforms(
            model_name, pretrained=pretrained, device=device
        )
        self.model.eval()
        self.tokenizer = open_clip.get_tokenizer(model_name)
        self.concepts = concepts
        with torch.no_grad():
            toks = self.tokenizer([f"a photo of {c}" for c in concepts]).to(device)
            feats = self.model.encode_text(toks)
            feats = feats / feats.norm(dim=-1, keepdim=True)
            self.concept_feats = feats.cpu()

            q_prompts: list[str] = []
            for _pl, _nl, pos_p, neg_p, _pt, _nt in QUALITY_ANTONYM_PAIRS:
                q_prompts.append(pos_p)
                q_prompts.append(neg_p)
            q_toks = self.tokenizer(q_prompts).to(device)
            q_feats = self.model.encode_text(q_toks)
            q_feats = q_feats / q_feats.norm(dim=-1, keepdim=True)
            self.quality_feats = q_feats.cpu()

    def encode_text(self, text: str) -> list[float]:
        with self.torch.no_grad():
            toks = self.tokenizer([text]).to(self.device)
            feats = self.model.encode_text(toks)
            feats = feats / feats.norm(dim=-1, keepdim=True)
            return [round(float(x), 6) for x in feats[0].cpu().tolist()]

    def encode_jpegs(self, jpegs: list[bytes]) -> list[tuple[list[float], list[tuple[str, float]]]]:
        from PIL import Image  # type: ignore

        tensors = []
        for raw in jpegs:
            img = Image.open(io.BytesIO(raw)).convert("RGB")
            tensors.append(self.preprocess(img))
        batch = self.torch.stack(tensors).to(self.device)
        with self.torch.no_grad():
            img_feats = self.model.encode_image(batch)
            img_feats = img_feats / img_feats.norm(dim=-1, keepdim=True)
            img_cpu = img_feats.cpu()
            sims = (img_cpu @ self.concept_feats.T).tolist()
            q_sims = (img_cpu @ self.quality_feats.T).tolist()
            vecs = img_cpu.tolist()

        results = []
        for vec, sim_row, q_row in zip(vecs, sims, q_sims):
            scored = sorted(
                [(c, float(s)) for c, s in zip(self.concepts, sim_row)],
                key=lambda x: x[1],
                reverse=True,
            )
            top_tags = [(c, max(0.0, min(1.0, round(s, 4)))) for c, s in scored[:5] if s >= 0.22]
            for idx, (pos_lbl, neg_lbl, _pp, _np, pos_th, neg_th) in enumerate(QUALITY_ANTONYM_PAIRS):
                prob = clip_iqa_pair_prob(float(q_row[2 * idx]), float(q_row[2 * idx + 1]))
                if pos_lbl and prob >= pos_th:
                    top_tags.append((pos_lbl, round(prob, 4)))
                elif neg_lbl and prob <= neg_th:
                    top_tags.append((neg_lbl, round(1.0 - prob, 4)))
            results.append(([round(float(x), 6) for x in vec], top_tags))
        return results

    def unload(self) -> None:
        del self.model
        del self.concept_feats
        del self.quality_feats
        gc.collect()
        if self.device == "cuda" and self.torch.cuda.is_available():
            self.torch.cuda.empty_cache()


class ColorHistEmbedder:
    """Zero-ML lightweight 48-dim RGB histogram fallback (for CPU-only environments or tests)."""

    def __init__(self):
        self.model_id = "color-hist-48"

    def encode_text(self, _text: str) -> list[float]:
        raise RuntimeError("text encoding requires open_clip backend")

    def encode_jpegs(self, jpegs: list[bytes]) -> list[tuple[list[float], list[tuple[str, float]]]]:
        try:
            from PIL import Image  # type: ignore

            use_pil = True
        except ImportError:
            use_pil = False

        results = []
        for raw in jpegs:
            bins = [0.0] * 48
            if use_pil:
                img = Image.open(io.BytesIO(raw)).convert("RGB").resize((64, 36))
                for r, g, b in img.getdata():
                    bins[r // 16] += 1.0
                    bins[16 + g // 16] += 1.0
                    bins[32 + b // 16] += 1.0
            else:
                for idx, byte in enumerate(raw):
                    bins[idx % 48] += float(byte) / 255.0
            results.append((l2_norm(bins), []))
        return results

    def unload(self) -> None:
        pass


class ManagedEmbedder:
    """Thread-safe lazy loader + idle GPU VRAM unloader shared between worker loop and HTTP server."""

    def __init__(self, backend: str, model: str, pretrained: str, device: str, idle_unload_s: float):
        self.backend = backend
        self.model = model
        self.pretrained = pretrained
        self.device = device
        self.idle_unload_s = max(0.0, idle_unload_s)
        self._lock = threading.Lock()
        self._inner = None
        self._last_used = 0.0
        self.model_id = f"{model}:{pretrained}" if backend != "color-hist" else "color-hist-48"

    def _ensure_loaded_locked(self):
        if self._inner is None:
            if self.backend == "color-hist":
                self._inner = ColorHistEmbedder()
            elif self.backend == "open-clip":
                self._inner = OpenClipEmbedder(self.model, self.pretrained, self.device, DEFAULT_CONCEPTS)
            else:
                try:
                    self._inner = OpenClipEmbedder(self.model, self.pretrained, self.device, DEFAULT_CONCEPTS)
                except ImportError:
                    self._inner = ColorHistEmbedder()
            self.model_id = self._inner.model_id
        self._last_used = time.monotonic()
        return self._inner

    def encode_text(self, text: str) -> tuple[str, list[float]]:
        with self._lock:
            emb = self._ensure_loaded_locked()
            return emb.model_id, emb.encode_text(text)

    def encode_jpegs(self, jpegs: list[bytes]) -> tuple[str, list[tuple[list[float], list[tuple[str, float]]]]]:
        with self._lock:
            emb = self._ensure_loaded_locked()
            return emb.model_id, emb.encode_jpegs(jpegs)

    def maybe_unload(self) -> None:
        if self.idle_unload_s <= 0.0:
            return
        with self._lock:
            if self._inner is not None and (time.monotonic() - self._last_used) >= self.idle_unload_s:
                self._inner.unload()
                self._inner = None


def start_text_encoder_server(bind: str, managed: ManagedEmbedder, token: str | None):
    host, _, port_s = bind.rpartition(":")
    host = host or "127.0.0.1"
    port = int(port_s)

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, _fmt, *_args):
            return

        def _send_json(self, code: int, obj: dict):
            raw = json.dumps(obj).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self):
            if self.path == "/health":
                self._send_json(200, {"ok": True, "model": managed.model_id})
            else:
                self._send_json(404, {"error": "not found"})

        def do_POST(self):
            if self.path != "/encode-text":
                self._send_json(404, {"error": "not found"})
                return
            if token:
                auth = self.headers.get("Authorization", "")
                if auth != f"Bearer {token}":
                    self._send_json(401, {"error": "unauthorized"})
                    return
            try:
                length = int(self.headers.get("Content-Length", "0"))
                if length <= 0 or length > 65536:
                    self._send_json(400, {"error": "invalid body length"})
                    return
                body = json.loads(self.rfile.read(length).decode("utf-8"))
                text = str(body.get("text", "")).strip()
                if not text:
                    self._send_json(400, {"error": "empty text"})
                    return
                model_id, vec = managed.encode_text(text)
                self._send_json(200, {"model": model_id, "vector": vec})
            except Exception as exc:
                self._send_json(500, {"error": str(exc)})

    srv = ThreadingHTTPServer((host, port), Handler)
    t = threading.Thread(target=srv.serve_forever, daemon=True, name="tapelib-text-encoder")
    t.start()
    return srv


def run_once(base_url: str, ctx: ssl.SSLContext, analyzer_id: str, managed: ManagedEmbedder) -> bool:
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

    try:
        in_url = base + claim["inputs"][0]["url"]
        req = urllib.request.Request(in_url, headers=headers, method="GET")
        with urllib.request.urlopen(req, context=ctx, timeout=180) as resp:
            raw_lines = resp.read().decode("utf-8").splitlines()

        timestamps: list[int] = []
        jpegs: list[bytes] = []
        for line in raw_lines:
            if not line.strip():
                continue
            item = json.loads(line)
            timestamps.append(int(item["t_us"]))
            jpegs.append(base64.b64decode(item["jpeg_b64"]))

        if not jpegs:
            raise RuntimeError("sampled-frames input contained zero frames")

        model_id, encoded = managed.encode_jpegs(jpegs)
        obs = []
        for t_us, (vec, top_tags) in zip(timestamps, encoded):
            tag_names = [label for label, _ in top_tags]
            obs.append(
                {
                    "kind": "visual.embedding",
                    "schema": 1,
                    "start_us": t_us,
                    "end_us": t_us,
                    "payload": {
                        "model": model_id,
                        "dim": len(vec),
                        "vector": vec,
                        "tags": tag_names,
                    },
                }
            )
            for label, score in top_tags:
                obs.append(
                    {
                        "kind": "visual.tag",
                        "schema": 1,
                        "start_us": t_us,
                        "end_us": t_us,
                        "confidence": score,
                        "payload": {
                            "label": label,
                            "score": score,
                            "category": "zero-shot",
                        },
                    }
                )

        jsonl = "".join(json.dumps(o, separators=(",", ":")) + "\n" for o in obs)
        put_req = urllib.request.Request(
            f"{base}/v1/jobs/analyze/{encoded_id}/result",
            data=jsonl.encode("utf-8"),
            headers={**headers, "Content-Type": "application/octet-stream"},
            method="PUT",
        )
        with urllib.request.urlopen(put_req, context=ctx, timeout=120) as resp:
            resp.read()

        max_t = max(timestamps)
        request_json(
            ctx,
            "POST",
            f"{base}/v1/jobs/analyze/{encoded_id}/complete",
            payload={
                "lease_token": token,
                "duration_us": max_t,
                "sampled_frames": len(jpegs),
                "coverage": {
                    "mode": "sparse",
                    "spans": [{"start_us": 0, "end_us": max_t}],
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
    ap = argparse.ArgumentParser(description="Tapelib local CLIP/SigLIP visual embedding worker")
    ap.add_argument("--server", help="Server base URL (https://...)")
    ap.add_argument("--ca", help="CA certificate PEM")
    ap.add_argument("--cert", help="Client cert PEM (CN=analyzer:<name> or worker:<name>)")
    ap.add_argument("--key", help="Client key PEM")
    ap.add_argument("--analyzer-id", default="visual.embed", help="Registered analyzer ID")
    ap.add_argument(
        "--backend",
        default="auto",
        choices=["auto", "open-clip", "color-hist"],
        help="Embedding backend (`open-clip` uses SigLIP/CLIP; `color-hist` is zero-ML fallback)",
    )
    ap.add_argument("--model", default="ViT-B-16-SigLIP", help="open_clip model name")
    ap.add_argument("--pretrained", default="webli", help="open_clip pretrained tag")
    ap.add_argument("--device", default="auto", help="cuda or cpu")
    ap.add_argument(
        "--idle-unload-s",
        type=float,
        default=600.0,
        help="Unload GPU model after this many idle seconds (0 disables unloading)",
    )
    ap.add_argument(
        "--serve-text-encoder",
        default=None,
        help="Optional host:port to serve live POST /encode-text queries (e.g. 0.0.0.0:18443)",
    )
    ap.add_argument(
        "--text-encoder-token",
        default=None,
        help="Optional Bearer token required by POST /encode-text",
    )
    ap.add_argument(
        "--encode-text",
        default=None,
        help="Encode one text query to a JSON vector for POST /v1/clips/search/visual and exit",
    )
    ap.add_argument("--daemon", action="store_true", help="Poll continuously instead of exiting when idle")
    ap.add_argument("--interval", type=float, default=15.0, help="Idle poll interval in seconds")
    args = ap.parse_args()

    managed = ManagedEmbedder(args.backend, args.model, args.pretrained, args.device, args.idle_unload_s)
    if args.encode_text is not None:
        model_id, vec = managed.encode_text(args.encode_text)
        print(json.dumps({"model": model_id, "vector": vec}))
        return

    if args.serve_text_encoder:
        start_text_encoder_server(args.serve_text_encoder, managed, args.text_encoder_token)

    if not (args.server and args.ca and args.cert and args.key):
        if args.serve_text_encoder:
            while True:
                time.sleep(args.interval)
                managed.maybe_unload()
        ap.error("--server, --ca, --cert, and --key are required unless --encode-text or --serve-text-encoder is set")

    ctx = make_ssl_context(args.ca, args.cert, args.key)
    processed = 0
    while True:
        did_work = False
        try:
            while run_once(args.server, ctx, args.analyzer_id, managed):
                processed += 1
                did_work = True
        except Exception as exc:
            if not args.daemon:
                raise
            print(f"visual_embed_worker error: {exc}", flush=True)
        if not args.daemon:
            break
        if not did_work:
            managed.maybe_unload()
            time.sleep(args.interval)
    print(json.dumps({"processed": processed, "model": managed.model_id}))


if __name__ == "__main__":
    main()
