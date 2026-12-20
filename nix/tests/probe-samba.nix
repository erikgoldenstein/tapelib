# NixOS VM test for D4 (views as relative symlinks inside one SMB share): with
# `follow symlinks = yes` and `wide links = no`, Samba resolves an in-share link on the server,
# so clients that know nothing about links (Windows, macOS Finder, phone apps) get a normal
# file; links leaving the share are refused; the share is read-only. Checked from a Linux
# client with smbclient (pure SMB, like Windows/macOS) and with the kernel cifs client.
# macOS, iOS, Android and Windows themselves are checked by hand (docs/evidence-guide.md 0.8).
{ pkgs }:

pkgs.testers.runNixOSTest {
  name = "probe-samba";
  nodes.server = { ... }: {
    services.samba = {
      enable = true;
      openFirewall = true;
      settings = {
        global = {
          "map to guest" = "Bad User";
          "server min protocol" = "SMB3";
        };
        tapelib = {
          path = "/srv/tapelib";
          "read only" = "yes";
          "guest ok" = "yes";
          "follow symlinks" = "yes";
          "wide links" = "no";
        };
      };
    };
    systemd.tmpfiles.rules = [ "d /srv/tapelib 0755 root root -" ];
  };
  nodes.client = { pkgs, ... }: {
    environment.systemPackages = [ pkgs.samba pkgs.cifs-utils ];
    boot.supportedFilesystems = [ "cifs" ];
  };

  testScript = ''
    start_all()
    server.wait_for_unit("samba-smbd.service")
    server.succeed(
      "mkdir -p /srv/tapelib/originals/ingest-1 /srv/tapelib/views/by-shoot/trip /srv/outside",
      "head -c 1048576 /dev/urandom > /srv/tapelib/originals/ingest-1/C0001.MP4",
      "echo secret > /srv/outside/secret",
      "ln -s ../../../originals/ingest-1/C0001.MP4 /srv/tapelib/views/by-shoot/trip/C0001.MP4",
      "ln -s /srv/outside/secret /srv/tapelib/views/escape",
      "ln -s ../../outside/secret /srv/tapelib/views/escape-relative",
    )
    want = server.succeed("sha256sum < /srv/tapelib/originals/ingest-1/C0001.MP4").split()[0]
    client.wait_for_unit("multi-user.target")
    client.wait_until_succeeds("smbclient -N -L //server", timeout=60)

    smb = "smbclient -N //server/tapelib -m SMB3 -c "
    # Pure SMB client: the in-share link is a plain file with the original's bytes.
    client.succeed(smb + "'get views/by-shoot/trip/C0001.MP4 /tmp/viaview'")
    assert client.succeed("sha256sum < /tmp/viaview").split()[0] == want
    listing = client.succeed(smb + "'ls views/by-shoot/trip/*'")
    print(listing)
    assert "C0001.MP4" in listing and "1048576" in listing, "listed as a 1 MiB file"
    # Links that leave the share are refused (absolute and relative).
    client.fail(smb + "'get views/escape /tmp/escape'")
    client.fail(smb + "'get views/escape-relative /tmp/escape2'")
    # Read-only: no writes, no deletes, through the view or the originals.
    client.succeed("echo x > /tmp/x")
    out = client.succeed(smb + "'put /tmp/x views/new' 2>&1 || true")
    assert "NT_STATUS_ACCESS_DENIED" in out or "NT_STATUS_MEDIA_WRITE_PROTECTED" in out, out
    out = client.succeed(smb + "'del originals/ingest-1/C0001.MP4' 2>&1 || true")
    assert "NT_STATUS" in out, out
    server.succeed("test -f /srv/tapelib/originals/ingest-1/C0001.MP4")

    # Kernel cifs client (SMB 3.1.1, no POSIX extensions): also a regular file.
    client.succeed("mkdir -p /mnt/v && mount -t cifs //server/tapelib /mnt/v -o guest,vers=3.1.1,ro")
    kind = client.succeed("stat -c %F /mnt/v/views/by-shoot/trip/C0001.MP4").strip()
    assert kind == "regular file", kind
    assert client.succeed("sha256sum < /mnt/v/views/by-shoot/trip/C0001.MP4").split()[0] == want
    client.fail("cat /mnt/v/views/escape")
    client.succeed("umount /mnt/v")
  '';
}
