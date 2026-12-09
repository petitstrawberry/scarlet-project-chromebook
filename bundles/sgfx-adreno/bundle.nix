# Native Adreno ABI v2 driver. Include after Scarlet's sgfx-native bundle.
s:
[
  { kind = "copy"; source = "${s.packages.adrenoPlugin}/lib/libsgfx_scarlet_adreno.so"; to = "/lib/sgfx/libsgfx_scarlet_adreno.so"; }
  {
    kind = "copy";
    source = s.root + "/userspace/sgfx-backend-scarlet-adreno-plugin/scarlet-adreno.sgfx-driver";
    to = "/lib/sgfx/scarlet-adreno.sgfx-driver";
  }
  { kind = "copy"; source = "${s.packages.adrenoCheck}/bin/sgfx-adreno-check"; to = "/bin/sgfx-adreno-check"; }
]
