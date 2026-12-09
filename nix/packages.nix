# Nix-built CoachZ images. The kernel is scarlet-sdk's lib.mkKernel over this
# repository's BSP and driver modules; the images are lib.mkImage over the
# artifact manifest projects/aarch64-coachz-limine/artifact-aarch64, which
# composes Scarlet's artifact bundles from the pinned Scarlet flake input and
# this repository's own artifacts built here.
{
  pkgs,
  # The Scarlet flake: its source is the kernel and the bundles, and its
  # scarlet-artifacts-aarch64.bindings the userspace those bundles compose.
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

  # Every Scarlet Git source in the manifests is this flake input, bound by
  # revision, so the kernel and the userspace come from one Scarlet.
  scarletGit = "https://github.com/petitstrawberry/Scarlet";
  scarletBinding = {
    "git:${scarletGit}#rev:${scarlet.rev}" = scarlet.outPath;
  };

  # The kernel and the bundles must come from the bound Scarlet.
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
              (root + "${projectDir}/artifact-aarch64")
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

  # This repository's userspace artifacts, the `input:chromebook/...`
  # identities of its artifact bundles.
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

  bindings =
    scarlet.packages.${system}.scarlet-artifacts-aarch64.bindings
    // {
      "input:chromebook/libsgfx_scarlet_adreno.so" = "${adrenoPlugin}/lib/libsgfx_scarlet_adreno.so";
      "input:chromebook/sgfx-adreno-check" = "${adrenoCheck}/bin/sgfx-adreno-check";
      "input:chromebook/wifi-firmware" = wifiFirmware;
    };

  # `input:` identities and archive URLs the selected images use, following
  # bundles in this repository and in the bound Scarlet checkout, so that
  # evaluation names any artifact without a build.
  # The files the images read: the artifact manifest and the bundles and
  # copy sources it names.
  imagePaths = [
    "${projectDir}/artifact-${arch}"
    "${projectDir}/firmware/qcom"
    "${projectDir}/layers"
    "/bundles"
    "/userspace/sgfx-backend-scarlet-adreno-plugin/scarlet-adreno.sgfx-driver"
  ];
  imageSource = source imagePaths;
  # Whether a repository path is part of imageSource.
  inImageSource =
    path:
    lib.any (
      included:
      let
        prefix = toString (root + included);
      in
      toString path == prefix || lib.hasPrefix "${prefix}/" (toString path)
    ) imagePaths;
  manifest = root + "${projectDir}/artifact-${arch}/scarlet.toml";
  imageInputs =
    selected:
    let
      bundleFile =
        file: layer:
        if layer ? path then
          dirOf file + "/${builtins.replaceStrings [ "{arch}" ] [ arch ] layer.path}"
        else if layer.source.git or null == scarletGit && layer.source.rev or null == scarlet.rev then
          "${scarlet}/${layer.subdir or ""}/${layer.bundle or "bundle.toml"}"
        else
          throw "${toString file}: bundle source ${builtins.toJSON layer.source} is not the Scarlet flake input";
      inputsOf =
        file: layers:
        lib.concatMap (
          layer:
          if layer.kind == "copy" && lib.hasPrefix "input:" layer.source then
            [ layer.source ]
          else if
            layer.kind == "copy"
            && (
              let
                path = dirOf file + "/${layer.source}";
              in
              !builtins.pathExists path || (builtins.isPath path && !inImageSource path)
            )
          then
            throw "${toString file}: copy source ${layer.source} is not in the image source"
          else if layer.kind == "archive" && builtins.elem arch (layer.architectures or [ arch ]) then
            [ (builtins.replaceStrings [ "{arch}" ] [ arch ] layer.url) ]
          else if layer.kind == "bundle" then
            let
              path = bundleFile file layer;
            in
            inputsOf path (lib.importTOML path).layers or [ ]
          else if builtins.elem layer.kind [ "cargo" "script" "app" ] then
            throw "${toString file}: a ${layer.kind} layer has no artifact; use the artifact bundle"
          else
            [ ]
        ) layers;
      images = (lib.importTOML manifest).images;
      closure =
        names:
        let
          next = lib.unique (names ++ lib.concatMap (name: images.${name}.deps or [ ]) names);
        in
        if next == names then names else closure next;
    in
    lib.unique (lib.concatMap (name: inputsOf manifest images.${name}.layers or [ ]) (closure selected));

  image =
    {
      images,
      name,
      withKernel ? true,
    }:
    let
      used = imageInputs images;
      unbound = builtins.filter (identity: !(bindings ? ${identity})) used;
    in
    if unbound != [ ] then
      throw "${name}: no artifact for ${lib.concatStringsSep ", " unbound}"
    else
      scarlet-sdk.lib.mkImage {
        inherit pkgs sdk images name limineEfi;
        target = "aarch64-unknown-none-elf";
        bindings = lib.getAttrs used bindings // scarletBinding;
        project = "${imageSource}${projectDir}/artifact-${arch}";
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
    images = [ "disk" ];
    name = "scarlet-image-coachz";
  };

  # The same for removable SD boot.
  scarlet-image-coachz-sd = image {
    images = [ "sd-disk" ];
    name = "scarlet-image-coachz-sd";
  };

  # The ESP alone, for replacing only the boot partition.
  scarlet-boot-coachz = image {
    images = [ "boot" ];
    name = "scarlet-boot-coachz";
  };

  scarlet-rootfs-coachz = image {
    images = [ "rootfs" ];
    name = "scarlet-rootfs-coachz";
    withKernel = false;
  };
}
