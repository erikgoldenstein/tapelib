#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

echo "==> Installing Tapelib DaVinci Resolve bridge script..."
if [[ "$(uname -s)" == "Darwin" ]]; then
  RESOLVE_DIR="$HOME/Library/Application Support/Blackmagic Design/DaVinci Resolve/Fusion/Scripts/Utility"
else
  RESOLVE_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/DaVinciResolve/Fusion/Scripts/Utility"
fi
mkdir -p "$RESOLVE_DIR"
cp "$SCRIPT_DIR/davinci-resolve/tapelib_resolve.py" "$RESOLVE_DIR/tapelib_resolve.py"
chmod +x "$RESOLVE_DIR/tapelib_resolve.py"
echo "    Installed: $RESOLVE_DIR/tapelib_resolve.py"
echo "    In DaVinci Resolve: Workspace -> Scripts -> Utility -> tapelib_resolve"
echo ""
echo "==> Adobe Premiere Pro UXP Panel:"
echo "    Load manifest via Adobe UXP Developer Tool:"
echo "    $SCRIPT_DIR/premiere-pro/manifest.json"
