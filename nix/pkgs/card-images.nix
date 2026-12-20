# FAT card images from a synthetic device spec (tapelib-testkit): one image per snapshot, the
# way a card looks after each step (as recorded, formatted, recorded again, …). Each image is
# a plain vfat filesystem the VM tests hot-plug as USB storage.
{ runCommand, tapelib-testkit, dosfstools, mtools, spec }:

runCommand "card-images" { nativeBuildInputs = [ tapelib-testkit dosfstools mtools ]; } ''
  tapelib-testkit card --out tree ${spec}
  mkdir -p $out
  for snap in tree/*/*/; do
    name=$(basename "$snap")
    img=$out/$name.img
    mkfs.vfat -C -n SYNCARD "$img" 65536 > /dev/null
    if [ -n "$(ls -A "$snap/card")" ]; then
      # -m keeps modification times, -s recurses.
      mcopy -m -s -i "$img" "$snap"/card/* ::/
    fi
    cp "$snap/truth.json" "$out/$name.truth.json"
  done
  ls -la $out
''
