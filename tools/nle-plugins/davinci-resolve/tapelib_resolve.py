#!/usr/bin/env python3
"""
Tapelib Bridge Script for DaVinci Resolve (Python 3, stdlib-only).

Install into DaVinci Resolve's Scripts/Utility directory (see `tools/nle-plugins/install.sh`)
so it appears under Workspace -> Scripts -> Utility -> tapelib_resolve, OR run directly from
the terminal while `tapelib-desktop` is running!

Capabilities:
  1. Auto-discovers `$XDG_RUNTIME_DIR/tapelib-bridge.json` (Bearer-authenticated loopback bridge).
  2. Lists shoots, search results (`said:"..."`, `visual:...`, `#project`), and Select reels.
  3. Checks out `__vl-<tag>` proxies into Resolve Media Pool bins AND imports Tapelib markers
     directly onto Resolve MediaPoolItems (`AddMarker`).
  4. Checks out a Select reel + exports its `.otio` timeline and imports it into Resolve.
  5. Syncs markers created inside Resolve back to Tapelib (`POST /v1/contents/{cid}/markers`).
  6. Exports the current Resolve timeline to `.otio` and submits it via `POST /v1/projects/send`
     for full-resolution NAS/GPU rendering on Tapelib!
"""

import argparse
import http.client
import json
import os
import re
import socket
import sys
import tempfile
import urllib.parse
from pathlib import Path

VL_TAG_RE = re.compile(r"__vl-([0-9a-fA-F]{16})")

RESOLVE_COLORS = {
    "BLUE": "Blue",
    "CYAN": "Cyan",
    "GREEN": "Green",
    "YELLOW": "Yellow",
    "RED": "Red",
    "MAGENTA": "Pink",
    "PURPLE": "Purple",
    "ORANGE": "Fuchsia",
}


class UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, socket_path: str, timeout: float = 60.0):
        super().__init__("localhost", timeout=timeout)
        self._socket_path = socket_path

    def connect(self) -> None:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self._socket_path)
        self.sock = sock


class BridgeClient:
    def __init__(self, discovery_path: Path | None = None):
        self.discovery_path = discovery_path or self.default_discovery_path()
        if not self.discovery_path.is_file():
            raise RuntimeError(
                f"Tapelib bridge discovery file not found at {self.discovery_path}. "
                "Start tapelib-desktop first."
            )
        info = json.loads(self.discovery_path.read_text(encoding="utf-8"))
        self.token: str = info["token"]
        self.http_url: str | None = info.get("http_url")
        self.unix_socket: str | None = info.get("unix_socket")

    @staticmethod
    def default_discovery_path() -> Path:
        xdg = os.environ.get("XDG_RUNTIME_DIR")
        if xdg:
            p = Path(xdg) / "tapelib-bridge.json"
            if p.is_file():
                return p
        if sys.platform == "darwin":
            mac_p = Path.home() / "Library" / "Application Support" / "tapelib" / "tapelib-bridge.json"
            if mac_p.is_file():
                return mac_p
            return mac_p
        return Path(xdg) / "tapelib-bridge.json" if xdg else Path(tempfile.gettempdir()) / f"tapelib-{os.getuid()}" / "tapelib-bridge.json"

    def request(self, method: str, path: str, payload=None):
        headers = {
            "Authorization": f"Bearer {self.token}",
            "Accept": "application/json",
        }
        body = None
        if payload is not None:
            body = json.dumps(payload).encode("utf-8")
            headers["Content-Type"] = "application/json"

        if self.http_url:
            parsed = urllib.parse.urlparse(self.http_url)
            conn: http.client.HTTPConnection = http.client.HTTPConnection(
                parsed.hostname or "127.0.0.1", parsed.port or 17443, timeout=180
            )
        elif self.unix_socket:
            conn = UnixHTTPConnection(self.unix_socket, timeout=180)
        else:
            raise RuntimeError("Bridge discovery has neither http_url nor unix_socket")

        try:
            conn.request(method, path, body=body, headers=headers)
            resp = conn.getresponse()
            raw = resp.read().decode("utf-8", errors="replace")
            if resp.status >= 400:
                raise RuntimeError(f"Bridge {method} {path} failed ({resp.status}): {raw}")
            return json.loads(raw) if raw.strip() else {}
        finally:
            conn.close()

    def status(self):
        return self.request("GET", "/v1/status")

    def shoots(self):
        return self.request("GET", "/v1/shoots")

    def clips(self):
        return self.request("GET", "/v1/clips")

    def search(self, query: str, tag: str | None = None):
        q = urllib.parse.urlencode({"q": query, **({"tag": tag} if tag else {})})
        return self.request("GET", f"/v1/search?{q}")

    def selects(self):
        return self.request("GET", "/v1/selects")

    def checkout(self, shoot_id: str | None = None, contents: list[str] | None = None, out_dir: str | None = None):
        payload = {}
        if shoot_id:
            payload["shoot_id"] = shoot_id
        if contents:
            payload["contents"] = contents
        if out_dir:
            payload["out_dir"] = out_dir
        return self.request("POST", "/v1/checkout", payload)

    def checkout_select(self, reel_id: str, fmt: str = "otio", out_dir: str | None = None):
        payload = {"reel_id": reel_id, "format": fmt}
        if out_dir:
            payload["out_dir"] = out_dir
        return self.request("POST", "/v1/selects/checkout", payload)

    def markers(self, content_id: str):
        return self.request("GET", f"/v1/contents/{urllib.parse.quote(content_id, safe='')}/markers")

    def add_marker(self, content_id: str, start_s: float, label: str, note: str = "", color: str = "BLUE", duration_s: float = 0.0):
        return self.request(
            "POST",
            f"/v1/contents/{urllib.parse.quote(content_id, safe='')}/markers",
            {
                "start_s": start_s,
                "duration_s": duration_s,
                "label": label,
                "note": note,
                "color": color,
            },
        )

    def send_project(self, path: str, name: str | None = None):
        payload = {"path": path}
        if name:
            payload["name"] = name
        return self.request("POST", "/v1/projects/send", payload)


def get_resolve():
    """Returns DaVinci Resolve scripting handle when running inside Resolve (or via PYTHONPATH)."""
    if "resolve" in globals():
        return globals()["resolve"]
    try:
        import DaVinciResolveScript as dvr  # type: ignore

        return dvr.scriptapp("Resolve")
    except Exception:
        return None


def apply_markers_to_resolve_item(media_item, markers: list[dict]) -> int:
    if not markers:
        return 0
    fps_raw = media_item.GetClipProperty("FPS")
    try:
        fps = float(fps_raw) if fps_raw else 25.0
    except ValueError:
        fps = 25.0
    added = 0
    for m in markers:
        frame = int(round(float(m.get("start_s", 0.0)) * fps))
        dur_frames = max(1, int(round(float(m.get("duration_s", 0.0)) * fps)))
        color = RESOLVE_COLORS.get(str(m.get("color", "BLUE")).upper(), "Blue")
        name = str(m.get("label", "Marker"))
        note = str(m.get("note", ""))
        if media_item.AddMarker(frame, color, name, note, dur_frames):
            added += 1
    return added


def import_checkout_into_resolve(client: BridgeClient, report: dict, bin_name: str) -> dict:
    resolve = get_resolve()
    if resolve is None:
        return {"resolve": False, "checkout": report}
    pm = resolve.GetProjectManager()
    proj = pm.GetCurrentProject()
    if not proj:
        raise RuntimeError("No active DaVinci Resolve project open")
    mp = proj.GetMediaPool()
    root_folder = mp.GetRootFolder()
    target_bin = mp.AddSubFolder(root_folder, bin_name) or root_folder
    mp.SetCurrentFolder(target_bin)

    paths = [item["path"] for item in report.get("items", []) if item.get("path")]
    imported = mp.ImportMedia(paths) if paths else []
    by_path = {item["path"]: item.get("content") for item in report.get("items", [])}
    markers_applied = 0
    for clip_item in imported or []:
        fp = clip_item.GetClipProperty("File Path")
        cid = by_path.get(fp)
        if cid:
            mks = client.markers(cid)
            markers_applied += apply_markers_to_resolve_item(clip_item, mks)
    return {
        "resolve": True,
        "bin": bin_name,
        "imported_clips": len(imported or []),
        "markers_applied": markers_applied,
    }


def import_select_into_resolve(client: BridgeClient, reel_id: str) -> dict:
    res = client.checkout_select(reel_id, fmt="otio")
    reel = res["reel"]
    timeline_path = res["timeline_path"]
    imp = import_checkout_into_resolve(client, res["checkout"], f"Tapelib - {reel['name']}")
    resolve = get_resolve()
    timeline_imported = False
    if resolve is not None:
        proj = resolve.GetProjectManager().GetCurrentProject()
        if proj:
            mp = proj.GetMediaPool()
            tl = mp.ImportTimelineFromFile(timeline_path)
            timeline_imported = tl is not None
    return {**imp, "timeline_path": timeline_path, "timeline_imported": timeline_imported}


def push_resolve_markers_to_tapelib(client: BridgeClient) -> dict:
    resolve = get_resolve()
    if resolve is None:
        raise RuntimeError("DaVinci Resolve scripting API is not available in this environment")
    proj = resolve.GetProjectManager().GetCurrentProject()
    if not proj:
        raise RuntimeError("No active DaVinci Resolve project open")
    clips_index = client.clips()
    by_tag = {}
    for c in clips_index:
        cid = str(c.get("id", ""))
        if len(cid) >= 16:
            by_tag[cid[:16].lower()] = cid

    mp = proj.GetMediaPool()
    folder = mp.GetCurrentFolder()
    pushed = 0
    for item in folder.GetClipList() or []:
        fp = item.GetClipProperty("File Path") or item.GetName() or ""
        m = VL_TAG_RE.search(fp)
        if not m:
            continue
        cid = by_tag.get(m.group(1).lower())
        if not cid:
            continue
        fps_raw = item.GetClipProperty("FPS")
        try:
            fps = float(fps_raw) if fps_raw else 25.0
        except ValueError:
            fps = 25.0
        existing = {
            (round(float(x.get("start_s", 0.0)), 2), str(x.get("label", "")))
            for x in client.markers(cid)
        }
        for frame_id, info in (item.GetMarkers() or {}).items():
            start_s = round(float(frame_id) / max(fps, 1.0), 2)
            label = str(info.get("name") or "Resolve Marker").strip()
            note = str(info.get("note") or "").strip()
            color = str(info.get("color") or "BLUE").upper()
            if (start_s, label) in existing:
                continue
            client.add_marker(cid, start_s=start_s, label=label, note=note, color=color)
            pushed += 1
    return {"pushed_markers": pushed}


def send_active_resolve_timeline(client: BridgeClient) -> dict:
    resolve = get_resolve()
    if resolve is None:
        raise RuntimeError("DaVinci Resolve scripting API is not available in this environment")
    proj = resolve.GetProjectManager().GetCurrentProject()
    if not proj:
        raise RuntimeError("No active DaVinci Resolve project open")
    tl = proj.GetCurrentTimeline()
    if not tl:
        raise RuntimeError("No active timeline in DaVinci Resolve")
    name = tl.GetName() or "ResolveTimeline"
    out_path = Path(tempfile.gettempdir()) / f"{re.sub(r'[^A-Za-z0-9_-]+', '_', name)}.otio"
    if not tl.Export(str(out_path), resolve.EXPORT_OTIO):
        raise RuntimeError(f"Resolve failed to export OTIO to {out_path}")
    return client.send_project(str(out_path), name=name)


def main() -> None:
    ap = argparse.ArgumentParser(description="Tapelib DaVinci Resolve Bridge CLI")
    ap.add_argument("--bridge-json", type=Path, default=None, help="Override tapelib-bridge.json path")
    sub = ap.add_subparsers(dest="cmd")

    sub.add_parser("status", help="Show Tapelib bridge status")
    sub.add_parser("shoots", help="List Tapelib shoots")
    sub.add_parser("selects", help="List Tapelib Select reels")

    p_search = sub.add_parser("search", help="Search Tapelib clips (speech, visual, tags, lenses)")
    p_search.add_argument("query")
    p_search.add_argument("--tag", default=None)

    p_imp_shoot = sub.add_parser("import-shoot", help="Check out shoot proxies + markers into Resolve")
    p_imp_shoot.add_argument("shoot_id")

    p_imp_sel = sub.add_parser("import-select", help="Check out Select reel + OTIO + markers into Resolve")
    p_imp_sel.add_argument("reel_id")

    sub.add_parser("push-markers", help="Push Resolve clip markers back to Tapelib")
    sub.add_parser("send-timeline", help="Export active Resolve timeline to OTIO and queue Tapelib render")

    args = ap.parse_args()
    client = BridgeClient(args.bridge_json)

    if args.cmd in (None, "status"):
        print(json.dumps(client.status(), indent=2))
    elif args.cmd == "shoots":
        print(json.dumps(client.shoots(), indent=2))
    elif args.cmd == "selects":
        print(json.dumps(client.selects(), indent=2))
    elif args.cmd == "search":
        print(json.dumps(client.search(args.query, args.tag), indent=2))
    elif args.cmd == "import-shoot":
        rep = client.checkout(shoot_id=args.shoot_id)
        print(json.dumps(import_checkout_into_resolve(client, rep, f"Tapelib {args.shoot_id[:8]}"), indent=2))
    elif args.cmd == "import-select":
        print(json.dumps(import_select_into_resolve(client, args.reel_id), indent=2))
    elif args.cmd == "push-markers":
        print(json.dumps(push_resolve_markers_to_tapelib(client), indent=2))
    elif args.cmd == "send-timeline":
        print(json.dumps(send_active_resolve_timeline(client), indent=2))


if __name__ == "__main__":
    main()
