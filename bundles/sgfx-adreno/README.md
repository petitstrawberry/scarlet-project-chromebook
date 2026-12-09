# Adreno SGFX bundle

Installs the AArch64 Adreno ABI v2 shared driver,
`/lib/sgfx/libsgfx_scarlet_adreno.so`, its `scarlet-adreno.sgfx-driver`
manifest, and the `sgfx-adreno-check` tool. `bundle.nix` lists the layers;
`nix/packages.nix` builds the driver and the tool from this checkout's
`userspace/`, so they always match its sources.

Include it after Scarlet's `sgfx-native` bundle, as
[`images.nix`](../../projects/aarch64-coachz-limine/images.nix) does.
