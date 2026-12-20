"""Map sealed tapelib ingests to BagIt (RFC 8493) and OCFL 1.1, without touching originals.

Usage: map_layouts.py ARCHIVE OUT
Writes OUT/bags/<ingest-id>/ (one bag per ingest; deduplicated files via fetch.txt) and
OUT/ocfl/ (a storage root, one object per ingest). Prints bytes written per mapping.
"""
import hashlib, json, os, shutil, sys
from datetime import datetime, timezone
from pathlib import Path

archive, out = Path(sys.argv[1]), Path(sys.argv[2])
ingests = sorted(p for p in (archive / "originals").glob("*/*") if (p / "SEALED").exists())
by_id = {p.name.split("_", 1)[1]: p for p in ingests}


def sha512(p):
    h = hashlib.sha512()
    with open(p, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


def lines(d):
    return [json.loads(l) for l in (d / "manifest.jsonl").read_text().splitlines() if l]


def holder_path(holder_id, content):
    h = by_id[holder_id]
    for m in lines(h):
        if m.get("content") == content and m.get("stored") == holder_id:
            return h / "files" / m["path"]
    raise KeyError(content)


def enc(p):  # RFC 8493 2.1.3: only CR, LF and % are percent-encoded
    return p.replace("%", "%25").replace("\n", "%0A").replace("\r", "%0D")


written = {"bagit": 0, "ocfl_dedup_lost": 0, "ocfl_complete": 0}

# --- BagIt: one bag per ingest. Own bytes hard-linked into data/ (no bytes written);
# bytes held by an earlier ingest are listed in fetch.txt as file:// URLs.
for d in ingests:
    iid = d.name.split("_", 1)[1]
    bag = out / "bags" / iid
    shutil.rmtree(bag, ignore_errors=True)
    (bag / "data").mkdir(parents=True)
    man, fetch, oxum = [], [], [0, 0]
    for m in lines(d):
        if not m.get("content"):
            continue
        rel = "data/" + m["path"]
        if m["stored"] == iid:
            src = d / "files" / m["path"]
            dst = bag / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            os.link(src, dst)
            digest = sha512(src)
        else:
            src = holder_path(m["stored"], m["content"])
            digest = sha512(src)
            fetch.append(f"{src.resolve().as_uri()} {m['size']} {enc(rel)}")
        man.append(f"{digest}  {enc(rel)}")
        oxum[0] += m["size"]; oxum[1] += 1
    (bag / "bagit.txt").write_text("BagIt-Version: 1.0\nTag-File-Character-Encoding: UTF-8\n")
    (bag / "manifest-sha512.txt").write_text("\n".join(man) + ("\n" if man else ""))
    if fetch:
        (bag / "fetch.txt").write_text("\n".join(fetch) + "\n")
    # tapelib's own records travel as tag files (2.2.4: other tag files are allowed).
    for t in ["manifest.jsonl", "report.json", "SEALED"]:
        shutil.copy(d / t, bag / f"tapelib-{t}")
    (bag / "bag-info.txt").write_text(
        f"External-Identifier: {iid}\nPayload-Oxum: {oxum[0]}.{oxum[1]}\n"
        f"Bagging-Date: {datetime.now(timezone.utc).date()}\n"
        f"External-Description: tapelib ingest {d.name}; fetch.txt lists bytes held by earlier ingests\n")
    tags = ["bagit.txt", "bag-info.txt", "manifest-sha512.txt"] + (["fetch.txt"] if fetch else []) + \
        [f"tapelib-{t}" for t in ["manifest.jsonl", "report.json", "SEALED"]]
    (bag / "tagmanifest-sha512.txt").write_text("".join(f"{sha512(bag / t)}  {t}\n" for t in tags))
    written["bagit"] += sum((bag / t).stat().st_size for t in tags)


# --- OCFL: one object per ingest. §4.6 forbids hard links, so content is copied.
# Variant A (dedup kept): state = only the bytes this ingest holds -> the object does not
# describe the whole carrier. Variant B (complete): every file of the carrier copied in.
def ocfl_root(name, complete):
    root = out / name
    shutil.rmtree(root, ignore_errors=True)
    root.mkdir(parents=True)
    (root / "0=ocfl_1.1").write_text("ocfl_1.1\n")
    (root / "ocfl_layout.json").write_text(json.dumps(
        {"extension": "0002-flat-direct-storage-layout", "description": "one object per tapelib ingest, directory = ingest id"}))
    total = 0
    for d in ingests:
        iid = d.name.split("_", 1)[1]
        obj = root / iid
        (obj / "v1" / "content").mkdir(parents=True)
        (obj / "0=ocfl_object_1.1").write_text("ocfl_object_1.1\n")
        manifest, state = {}, {}
        files = [m for m in lines(d) if m.get("content") and (complete or m["stored"] == iid)]
        files.append({"path": "tapelib/manifest.jsonl", "stored": iid, "_src": d / "manifest.jsonl"})
        files.append({"path": "tapelib/report.json", "stored": iid, "_src": d / "report.json"})
        for m in files:
            src = m.get("_src") or (d / "files" / m["path"] if m["stored"] == iid else holder_path(m["stored"], m["content"]))
            dig = sha512(src)
            state.setdefault(dig, []).append(m["path"])
            if dig not in manifest:
                cp = f"v1/content/{m['path']}"
                (obj / cp).parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(src, obj / cp)
                total += src.stat().st_size
                manifest[dig] = [cp]
        inv = {"id": f"tapelib:{iid}", "type": "https://ocfl.io/1.1/spec/#inventory",
               "digestAlgorithm": "sha512", "head": "v1", "contentDirectory": "content",
               "manifest": manifest,
               "versions": {"v1": {"created": datetime.now(timezone.utc).isoformat(timespec="seconds"),
                                   "state": state, "message": f"tapelib ingest {d.name}",
                                   "user": {"name": "tapelib"}}}}
        data = json.dumps(inv, indent=1).encode()
        for where in (obj, obj / "v1"):
            (where / "inventory.json").write_bytes(data)
            (where / "inventory.json.sha512").write_text(f"{hashlib.sha512(data).hexdigest()}  inventory.json\n")
    return total


written["ocfl_dedup_lost"] = ocfl_root("ocfl-own-bytes", complete=False)
written["ocfl_complete"] = ocfl_root("ocfl-complete", complete=True)
orig = sum(f.stat().st_size for d in ingests for f in (d / "files").rglob("*") if f.is_file())
print(json.dumps({"ingests": len(ingests), "originals_bytes": orig, "bytes_written": written}))
