# filmcraft-roundtrip — Phase 0.11: the edit → render loop through FilmCraft, headless
# (PLAN.md §The edit → render loop). Frame-numbered originals and ½-res proxies are generated;
# FilmCraft edits the proxies (cuts, a gap, a timecode-based start, 50 % speed, a grade, a
# scaled VFR phone clip), exports OTIO / FCP7 XML / EDL and renders; tapelib conforms the OTIO
# to the originals; FilmCraft imports it and renders from the originals; every render is
# checked frame by frame against what the OTIO says. Results: <out>/results.json.
#
# Needs a built `filmcraft-cli` (github.com/storytold/filmcraft): --filmcraft PATH.

usage() {
  echo "usage: filmcraft-roundtrip --filmcraft PATH/TO/filmcraft-cli --out DIR" >&2
  exit 64
}
fc="" out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --filmcraft) fc="$2"; shift 2 ;;
    --out) out="$2"; shift 2 ;;
    *) usage ;;
  esac
done
[ -n "$fc" ] && [ -n "$out" ] || usage
[ -x "$fc" ] || { echo "not executable: $fc" >&2; exit 66; }
[ ! -e "$out" ] || { echo "$out exists" >&2; exit 73; }

mkdir -p "$out"
out=$(cd "$out" && pwd)
fx="$out/fx"
tapelib-roundtrip fixtures "$fx" --seconds 4 > /dev/null
m="$fx/manifest.json"
cd "$out"
fcj() { "$fc" --compact "$@"; }
proxy() { jq -r ".assets[] | select(.clip == $1) | .proxy" "$m"; }

# Project with a 25 fps 1080p sequence and the three proxies.
fcj --save-as p.fcproj exec file.newSequence name=probe fps=25 > /dev/null
items=$(fcj --project p.fcproj --save exec file.import \
  "$(jq -nc --arg a "$(proxy 1)" --arg b "$(proxy 2)" --arg c "$(proxy 3)" '{paths: [$a, $b, $c]}')")
read -r ia ib ic < <(jq -r '.items | map(tostring) | join(" ")' <<<"$items")

place() { # item frame sourceIn duration → video clip id
  fcj --project p.fcproj --save exec timeline.place \
    "$(jq -nc --argjson i "$1" --argjson f "$2" --argjson s "$3" --argjson d "$4" \
      '{item: $i, track: "V1", frame: $f, sourceIn: {frame: $s}, duration: {frame: $d}}')" |
    jq -r '.clips[0]'
}
ca=$(place "$ia" 0 10 20)  # A001 from timecode 01:00:00:10, 20 frames
cb=$(place "$ib" 25 30 10) # 5-frame gap, then B002 from frame 30
cc=$(place "$ic" 45 40 15) # the VFR phone clip from (its) frame 40

cat > edit.jsonl <<EOF
{"id":"clip.speedDuration","params":{"clips":[$cb],"speed":50,"ripple":true,"interpolation":"frameSampling"}}
{"id":"effects.setParam","params":{"clip":$cc,"effect":"motion","param":"scale","value":50.0}}
{"id":"effects.apply","params":{"clips":[$ca],"effect":"lumetri"}}
{"id":"effects.setParam","params":{"clip":$ca,"effect":"lumetri","param":"exposure","value":0.5}}
{"id":"timeline.select","params":{"clips":[$ca,$cb,$cc],"add":false,"toggle":false}}
{"id":"clip.scaleToFrameSize","params":{}}
{"id":"file.exportOtio","params":{"path":"$out/edit.otio"}}
{"id":"file.exportFcp7Xml","params":{"path":"$out/edit.xml"}}
{"id":"file.exportEdl","params":{"path":"$out/edit.edl"}}
EOF
fcj --project p.fcproj --save run edit.jsonl > edit.log
"$fc" --project p.fcproj export proxy-render.mov --format prores 2> /dev/null

# Conform to originals (tapelib), as is and with FilmCraft's source-pixel motion anchor moved to
# the original's centre (what a FilmCraft adapter has to do; see results).
tapelib-roundtrip conform edit.otio --manifest "$m" --out conformed.otio
jq '(.. | objects | select(.effect? == "motion") | .params.anchor.value.Vec2) |= {x: 960.0, y: 540.0}' \
  conformed.otio > conformed-anchor.otio
for v in conformed conformed-anchor; do
  fcj --save-as "$v.fcproj" exec file.import "$(jq -nc --arg p "$out/$v.otio" '{paths: [$p]}')" > /dev/null
  "$fc" --project "$v.fcproj" export "$v-render.mov" --format prores 2> /dev/null
done
tapelib-roundtrip reference conformed.otio --out reference.mp4

check() { # otio render → {matching, expected, rendered}
  tapelib-roundtrip verify "$1" --manifest "$m" --render "$2" 2> /dev/null |
    jq -c '.result | {matching, expected, rendered}'
}
jq -n \
  --arg version "$("$fc" --version)" \
  --argjson items "$(tapelib-roundtrip inspect edit.otio | jq -c '[.[] | select(.kind == "Video")]')" \
  --argjson proxy "$(check edit.otio proxy-render.mov)" \
  --argjson orig "$(check conformed.otio conformed-render.mov)" \
  --argjson orig_anchor "$(check conformed.otio conformed-anchor-render.mov)" \
  --argjson reference "$(check conformed.otio reference.mp4)" \
  --argjson motion_in_otio_metadata "$(jq '[.. | objects | select(.effect? == "motion")] | length > 0' edit.otio)" \
  --argjson exposure_in_otio_metadata "$(jq '[.. | objects | select(.effect? == "lumetri")] | length > 0' edit.otio)" \
  --arg fcp7_report "$(jq -r 'select(.id == "file.exportFcp7Xml") | .result.report | join("; ")' edit.log)" \
  --arg edl_report "$(jq -r 'select(.id == "file.exportEdl") | .result.report | join("; ")' edit.log)" \
  --arg edl_reels "$(awk '/^[0-9]{3} /{print $2}' edit.edl | sort -u | tr '\n' ' ')" \
  '{filmcraft: $version, otio_video_items: $items,
    renders: {proxy_vs_otio: $proxy, originals_after_conform: $orig,
              originals_after_conform_anchor_fixed: $orig_anchor, ffmpeg_reference: $reference},
    filmcraft_private_metadata: {motion: $motion_in_otio_metadata, grade: $exposure_in_otio_metadata},
    fcp7_export_report: $fcp7_report, edl_export_report: $edl_report, edl_reel_names: $edl_reels}' \
  | tee results.json
