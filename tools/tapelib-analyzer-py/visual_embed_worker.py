#!/usr/bin/env python3
"""
Tapelib Local Semantic Visual Embedding Analyzer Worker (`visual.embed` v1).

Connects over HTTPS + mTLS (`Role::Analyzer` or `Role::Worker`), claims `visual.embed` jobs,
downloads server-prepared sampled keyframes (`input-0.frames.jsonl`), computes L2-normalized
CLIP/SigLIP embeddings + zero-shot visual concept tags, and uploads validated
`visual.embedding@1` and `visual.tag@1` observations back to Tapelib.

Also supports `--encode-text "sunset over lake"` to emit a normalized query vector JSON payload
for `POST /v1/clips/search/visual`.
"""

import argparse
import base64
import io
import json
import math
import ssl
import time
import urllib.parse
import urllib.request
from pathlib import Path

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
            vecs = img_cpu.tolist()

        results = []
        for vec, sim_row in zip(vecs, sims):
            scored = sorted(
                [(c, float(s)) for c, s in zip(self.concepts, sim_row)],
                key=lambda x: x[1],
                reverse=True,
            )
            top_tags = [(c, max(0.0, min(1.0, round(s, 4)))) for c, s in scored[:5] if s >= 0.22]
            results.append(([round(float(x), 6) for x in vec], top_tags))
        return results


class ColorHistEmbedder:
    """Zero-ML lightweight 48-dim RGB histogram fallback (for CPU-only environments or tests)."""

    def __init__(self):
        self.model_id = "color-hist-48"

    def encode_text(self, _text: str) -> list[float]:
        raise RuntimeError("--encode-text requires open_clip backend")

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
                # Deterministic byte-distribution fallback when Pillow is absent.
                for idx, byte in enumerate(raw):
                    bins[idx % 48] += float(byte) / 255.0
            results.append((l2_norm(bins), []))
        return results


def build_embedder(backend: str, model: str, pretrained: str, device: str):
    if backend == "color-hist":
        return ColorHistEmbedder()
    if backend == "open-clip":
        return OpenClipEmbedder(model, pretrained, device, DEFAULT_CONCEPTS)
    try:
        return OpenClipEmbedder(model, pretrained, device, DEFAULT_CONCEPTS)
    except ImportError:
        return ColorHistEmbedder()


def run_once(base_url: str, ctx: ssl.SSLContext, analyzer_id: str, embedder) -> bool:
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

        encoded = embedder.encode_jpegs(jpegs)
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
                        "model": embedder.model_id,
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
        "--encode-text",
        default=None,
        help="Encode one text query to a JSON vector for POST /v1/clips/search/visual and exit",
    )
    ap.add_argument("--daemon", action="store_true", help="Poll continuously instead of exiting when idle")
    ap.add_argument("--interval", type=float, default=15.0, help="Idle poll interval in seconds")
    args = ap.parse_args()

    embedder = build_embedder(args.backend, args.model, args.pretrained, args.device)
    if args.encode_text is not None:
        vec = embedder.encode_text(args.encode_text)
        print(json.dumps({"model": embedder.model_id, "vector": vec}))
        return

    if not (args.server and args.ca and args.cert and args.key):
        ap.error("--server, --ca, --cert, and --key are required unless --encode-text is set")

    ctx = make_ssl_context(args.ca, args.cert, args.key)
    processed = 0
    while True:
        did_work = False
        while run_once(args.server, ctx, args.analyzer_id, embedder):
            processed += 1
            did_work = True
        if not args.daemon:
            break
        if not did_work:
            time.sleep(args.interval)
    print(json.dumps({"processed": processed, "model": embedder.model_id}))


if __name__ == "__main__":
    main()
