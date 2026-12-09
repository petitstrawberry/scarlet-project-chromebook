# The CoachZ images, composed by scarlet-sdk's lib.mkImages (nix/packages.nix):
# Scarlet's bundles from the Scarlet flake input, then this repository's
# bundles and layers.
s:
let
  # Kernel drivers use the global VFS, whose root remains the initramfs after
  # userspace pivots to the block root. Keep firmware available in that
  # trusted namespace as well as in the persistent rootfs below.
  firmware = [
    { kind = "copy"; source = s.here + "/firmware/qcom"; to = "/lib/firmware/qcom"; }
    s.bundles.wifi-firmware
  ];
  boot = cmdline: {
    format = "limine-uefi";
    inherit cmdline;
    deps = [ "initramfs" ];
    layers = [ { kind = "image"; source = "initramfs"; to = "/boot/initramfs"; } ];
  };
  disk = bootImage: {
    format = "gpt";
    deps = [ bootImage "rootfs" ];
    partitions = [
      { source = bootImage; name = "SCARLET_BOOT"; type = "efi-system"; }
      { source = "rootfs"; name = "SCARLET_ROOT"; type = "linux-filesystem"; }
    ];
  };
in
{
  initramfs = {
    format = "newc";
    output = ".scarlet/images/initramfs-aarch64-coachz.cpio";
    layers = [
      s.scarlet.sgfx-native
      s.scarlet.base
      s.scarlet.cli-utils
      firmware
      { kind = "copy"; source = s.here + "/layers/common"; to = "/"; }
      # Local-only additions are untracked, so a flake build never sees them;
      # the tracked directory keeps the layer's place.
      { kind = "copy"; source = s.here + "/layers/private/common"; to = "/"; }
    ];
  };
  rootfs = {
    console-root = true;
    format = "ext2";
    output = ".scarlet/images/rootfs-aarch64-coachz-full.ext2";
    # Match Scarlet dev full: room for bundled applications and guest data.
    min-size-mib = 8192;
    layers = [
      s.scarlet.full
      s.bundles.sgfx-adreno
      firmware
      { kind = "copy"; source = s.here + "/layers/common"; to = "/"; }
      { kind = "copy"; source = s.here + "/layers/rootfs"; to = "/"; }
      { kind = "copy"; source = s.here + "/layers/private/common"; to = "/"; }
      { kind = "copy"; source = s.here + "/layers/private/rootfs"; to = "/"; }
    ];
  };
  boot = boot "root=/dev/usbblk0p2 rootfstype=ext2 rootwait boot=/dev/usbblk0p1 bootfstype=fat32" // {
    output = ".scarlet/images/esp-aarch64-coachz.img";
  };
  disk = disk "boot" // { output = ".scarlet/images/scarlet-aarch64-coachz-full.img"; };
  # Removable SD boot keeps a separate root selector from the USB image.
  sd-boot = boot "root=/dev/mmcblk1p2 rootfstype=ext2 rootwait boot=/dev/mmcblk1p1 bootfstype=fat32" // {
    output = ".scarlet/images/esp-aarch64-coachz-sd.img";
  };
  sd-disk = disk "sd-boot" // { output = ".scarlet/images/scarlet-aarch64-coachz-sd.img"; };
}
