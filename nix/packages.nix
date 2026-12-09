# Nix-built CoachZ images. The kernel is scarlet-sdk's lib.mkKernel over this
# repository's BSP and driver modules; the images are lib.mkImages over
# projects/aarch64-coachz-limine/images.nix, which layers Scarlet's bundles
# (the Scarlet flake input's `bundles` output) and this repository's bundles
# and files.
{
  pkgs,
  # The Scarlet flake: its source is the kernel, and its `bundles` output
  # the Scarlet userspace the images install.
  scarlet,
  scarlet-sdk,
  # scarlet-rust-nix: the Rust toolchain and its Cargo builders.
  rustNix,
  # The patched Limine EFI loader the ESPs boot.
  limineEfi,
  # The source-built Mesa ir3 compiler the Adreno plugin links.
  ir3Compiler,
}:
let
  inherit (pkgs) lib;
  inherit (pkgs.stdenv.hostPlatform) system;
  sdk = scarlet-sdk.packages.${system}.cargo-scarlet;
  toolchain = rustNix.packages.${system}.scarlet-rust-toolchain;
  nativeRuntime = scarlet-sdk.packages.${system}.scarlet-native-runtime;
  root = ../.;
  source =
    paths:
    lib.fileset.toSource {
      inherit root;
      fileset = lib.fileset.unions (map (path: root + path) paths);
    };

  project = "aarch64-coachz-limine";
  projectDir = "/projects/${project}";
  arch = "aarch64";
  triple = "aarch64-unknown-scarlet";

  # The BSP and the drivers name the Scarlet revision of the kernel; it must
  # be the Scarlet input, which also supplies the bundles, so the kernel and
  # the userspace come from one Scarlet.
  scarletGit = "https://github.com/petitstrawberry/Scarlet";
  scarletBinding = {
    "git:${scarletGit}#rev:${scarlet.rev}" = scarlet.outPath;
  };
  kernelRev = (lib.importTOML (root + "${projectDir}/scarlet.toml")).bsp.kernel.source.rev or null;
  kernel =
    assert lib.assertMsg (kernelRev == scarlet.rev)
      "${projectDir}/scarlet.toml pins the kernel at ${toString kernelRev}, but the scarlet input is ${scarlet.rev}";
    let
      # Without the project's run tools and image layers, which the kernel
      # does not read.
      src = lib.fileset.toSource {
        inherit root;
        fileset = lib.fileset.unions [
          (lib.fileset.difference (root + projectDir) (
            lib.fileset.unions [
              (root + "${projectDir}/tools")
              (root + "${projectDir}/layers")
              (root + "${projectDir}/firmware")
              (root + "${projectDir}/images.nix")
              (lib.fileset.maybeMissing (root + "${projectDir}/bsp/target"))
              (lib.fileset.maybeMissing (root + "${projectDir}/bsp/aarch64-unknown-none-elf"))
            ]
          ))
          (root + "/drivers")
          (root + "/shared")
          # The Adreno driver shares its shader code generator, and the crates
          # that one names, with the userspace plugin.
          (root + "/userspace")
        ];
      };
      vendor = rustNix.lib.vendorCargoDeps {
        inherit pkgs;
        name = "scarlet-kernel-${project}";
        lockFile = "${src}${projectDir}/bsp/Cargo.lock";
        hash = "sha256-sX5OdCSc3vBlivkszssgahPqHW3MKT6/t5C4NvkgSiQ=";
      };
      # The kernel is bound to the Scarlet input by path while the drivers
      # name it by Git revision; without this Cargo would build both.
      cargoConfig = pkgs.runCommand "scarlet-kernel-${project}-cargo-config" { } ''
        cat ${vendor}/.cargo/config.toml > $out
        cat >> $out <<EOF

        [patch."https://github.com/petitstrawberry/Scarlet"]
        scarlet = { path = "${scarlet}/kernel" }
        scarlet-abi = { path = "${scarlet}/user/lib/scarlet-abi" }
        EOF
      '';
    in
    scarlet-sdk.lib.mkKernel {
      inherit pkgs sdk toolchain;
      name = "scarlet-kernel-${project}";
      project = "${src}${projectDir}";
      target = "${scarlet}/kernel/targets/aarch64-unknown-none-elf.json";
      inherit cargoConfig;
      cargoLock = "${src}${projectDir}/bsp/Cargo.lock";
      bindings = scarletBinding;
    };

  # This repository's userspace packages, which its bundles install.
  userspaceSrc = source [
    "/userspace"
    "/shared"
  ];
  # What the cargo-scarlet build's project Cargo configuration sets for
  # every userspace package.
  cargoConfig = pkgs.writeText "chromebook-userspace.toml" ''
    [target.${triple}]
    rustflags = ["--cfg", 'getrandom_backend="custom"', "-Zdefault-visibility=hidden"]
  '';
  crate =
    dir: args:
    rustNix.lib.buildRustPackage (
      {
        inherit pkgs;
        src = userspaceSrc;
        target = triple;
        dir = "userspace/${dir}";
        lockFile = "userspace/${dir}/Cargo.lock";
        cargoConfigs = [ cargoConfig ];
        env = {
          IR3_MESA_LIB_DIR = "${ir3Compiler}/lib";
          SCARLET_NATIVE_RUNTIME = "${nativeRuntime}";
        };
      }
      // args
    );

  adrenoPlugin = crate "sgfx-backend-scarlet-adreno-plugin" {
    name = "sgfx-backend-scarlet-adreno-plugin-${arch}";
    package = "sgfx-backend-scarlet-adreno-plugin";
    cargoHash = "sha256-LsHKbPLvhKyDYluyuRUAdKz8upb9KucsvOpNRPa/+S4=";
    features = [ "programmable" ];
    libraries = [ "sgfx_scarlet_adreno" ];
  };

  adrenoCheck = crate "sgfx-adreno-check" {
    name = "sgfx-adreno-check-${arch}";
    package = "sgfx-adreno-check";
    cargoHash = "sha256-vGpAaGKPiKhJUDXjHSSTmsVv/iXbTEJOsrd6JVJAhEg=";
    bins = [ "sgfx-adreno-check" ];
  };

  # scripts/fetch-wifi-firmware.py's inputs, fetched by their pinned hashes
  # and installed by the script itself, which verifies every file again.
  wifiFirmware =
    let
      pins = lib.importJSON (root + "${projectDir}/wifi-firmware.json");
      fetch =
        source:
        if source.kind == "tar.gz" then
          let
            archive = pkgs.fetchurl {
              inherit (source) url;
              hash = "sha512:${source.sha512}";
            };
          in
          lib.concatMapStrings (file: ''
            mkdir -p "inputs/$(dirname ${file.path})"
            tar -xzOf ${archive} ${lib.escapeShellArg file.member} > inputs/${file.path}
          '') source.files
        else
          let
            file = builtins.head source.files;
          in
          ''
            mkdir -p "inputs/$(dirname ${file.path})"
            cp ${
              pkgs.fetchurl {
                inherit (source) url;
                hash = "sha256:${file.sha256}";
              }
            } inputs/${file.path}
          '';
      scripts = source [
        "/scripts/fetch-wifi-firmware.py"
        "${projectDir}/wifi-firmware.json"
      ];
    in
    pkgs.runCommand "coachz-wifi-firmware" { nativeBuildInputs = [ pkgs.python3 ]; } ''
      ${lib.concatMapStrings fetch pins.sources}
      python3 ${scripts}/scripts/fetch-wifi-firmware.py --output inputs --install $out
    '';

  # What bundle.nix and images.nix files are written in: Scarlet's bundles
  # (`s.scarlet.<name>`), this repository's bundles (`s.bundles.<name>`) and
  # packages, and the directory of the file (`s.here`).
  scope = {
    scarlet = scarlet.bundles.${system}.${arch};
    packages = { inherit adrenoPlugin adrenoCheck wifiFirmware; };
    inherit root;
    bundles = lib.genAttrs [ "sgfx-adreno" "wifi-firmware" ] (
      name: import (root + "/bundles/${name}/bundle.nix") (scope // { here = root + "/bundles/${name}"; })
    );
  };
  images = import (root + "${projectDir}/images.nix") (scope // { here = root + projectDir; });

  image =
    {
      select,
      name,
      withKernel ? true,
    }:
    scarlet-sdk.lib.mkImages {
      inherit pkgs sdk images select name limineEfi;
      target = "aarch64-unknown-none-elf";
      kernel = if withKernel then "${kernel}/kernel.elf" else null;
    };
in
{
  scarlet-kernel-coachz = kernel;
  scarlet-wifi-firmware-coachz = wifiFirmware;
  sgfx-backend-scarlet-adreno-plugin = adrenoPlugin;
  sgfx-adreno-check = adrenoCheck;

  # The USB disk: the ESP with the kernel and initramfs, and the root
  # filesystem. scripts/build-coachz-limine-image.sh's handoff DTB is not
  # part of it; projects/aarch64-coachz-limine/tools/inject-limine-efi.sh
  # adds that to a writable copy (SCARLET_COACHZ_DISK_IMAGE).
  scarlet-image-coachz = image {
    select = [ "disk" ];
    name = "scarlet-image-coachz";
  };

  # The same for removable SD boot.
  scarlet-image-coachz-sd = image {
    select = [ "sd-disk" ];
    name = "scarlet-image-coachz-sd";
  };

  # The ESP alone, for replacing only the boot partition.
  scarlet-boot-coachz = image {
    select = [ "boot" ];
    name = "scarlet-boot-coachz";
  };

  scarlet-rootfs-coachz = image {
    select = [ "rootfs" ];
    name = "scarlet-rootfs-coachz";
    withKernel = false;
  };
}
