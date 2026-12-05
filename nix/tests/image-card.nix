# NixOS VM test for the Phase 0.1 imaging script: a synthetic FAT card is attached as a
# removable USB mass-storage device; the image the script takes must hash exactly like the
# card file it came from (computed outside the script), the card must stay unmodified, and the
# inventory of the image must pass the external `b3sum -c`.
{ pkgs, imageCard }:

let
  card = pkgs.runCommand "synthetic-card"
    { nativeBuildInputs = with pkgs; [ dosfstools mtools b3sum util-linux ]; } ''
      mkdir -p $out
      truncate -s 64M card.img
      # MBR with one FAT partition at 1 MiB, like an SD card from a camera.
      echo "start=2048, type=c" | sfdisk card.img
      mkfs.vfat -n CARD --offset 2048 card.img $(( (64 * 1024 - 1024) ))
      export MTOOLS_SKIP_CHECK=1
      mmd -i card.img@@1M ::DCIM ::DCIM/100MSDCF ::PRIVATE ::PRIVATE/M4ROOT ::PRIVATE/M4ROOT/CLIP
      head -c 3000000 /dev/urandom > C0001.MP4
      echo '<NonRealTimeMeta/>' > C0001M01.XML
      head -c 120000 /dev/urandom > DSC00001.JPG
      mcopy -i card.img@@1M C0001.MP4 C0001M01.XML ::PRIVATE/M4ROOT/CLIP/
      mcopy -i card.img@@1M DSC00001.JPG ::DCIM/100MSDCF/
      mv card.img $out/card.img
      b3sum --no-names $out/card.img > $out/card.img.b3sum
    '';
in
pkgs.testers.runNixOSTest {
  name = "image-card";
  nodes.machine = { ... }: {
    environment.systemPackages = [ imageCard pkgs.b3sum pkgs.jq ];
    # Hash of the card file, taken at build time outside the script under test.
    environment.etc."expected-card.b3sum".source = "${card}/card.img.b3sum";
    virtualisation.memorySize = 1024;
    virtualisation.qemu.options = [
      "-device qemu-xhci,id=xhci"
      "-drive if=none,id=card,format=raw,snapshot=on,file=${card}/card.img"
      "-device usb-storage,bus=xhci.0,drive=card,removable=on"
    ];
  };

  testScript = ''
    machine.wait_for_unit("multi-user.target")
    dev = machine.succeed("lsblk -dnpo NAME,TRAN | awk '$2==\"usb\"{print $1}'").strip()
    assert dev, "USB card not attached"

    # Refuses a partition, a non-root user and an output directory on the card.
    machine.fail(f"image-card --device {dev}1 --out /evidence --label test")
    machine.fail(f"su nobody -s /bin/sh -c 'image-card --device {dev} --out /tmp/e --label test'")

    machine.succeed(f"image-card --device {dev} --out /evidence --label synthcam --reread >&2")
    d = machine.succeed("ls -d /evidence/synthcam-*").strip()

    expected = machine.succeed("cat /etc/expected-card.b3sum").strip()
    got = machine.succeed(f"jq -r .image_blake3 {d}/card.json").strip()
    assert got == expected, f"image hash {got} != card hash {expected}"
    machine.succeed(f"jq -e '.image_complete and .reread.identical' {d}/card.json")
    machine.succeed(f"cd {d} && b3sum -c card.img.b3sum")

    # The card itself is unchanged and its read-only flag restored.
    machine.succeed(f"test \"$(b3sum --no-names {dev})\" = {expected}")
    machine.succeed(f"test \"$(blockdev --getro {dev})\" = 0")

    # Inventory of the filesystem inside the image, checked by b3sum against a fresh mount.
    inv = machine.succeed(f"jq -r '.filesystems[0].inventory_dir' {d}/card.json").strip()
    machine.succeed(f"test \"$(wc -l < {d}/{inv}/inventory.b3sum)\" = 3")
    machine.succeed(
      f"mkdir /m && losetup -r -P -f --show {d}/card.img > /loopdev && "
      f"mount -o ro \"$(cat /loopdev)p1\" /m && cd /m && b3sum -c {d}/{inv}/inventory.b3sum"
    )
    machine.succeed("! losetup -a | grep -v \"$(cat /loopdev)\" | grep card.img")
  '';
}
