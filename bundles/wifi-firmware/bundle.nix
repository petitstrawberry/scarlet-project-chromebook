# The Wi-Fi firmware projects/aarch64-coachz-limine/wifi-firmware.json pins,
# fetched and installed by nix/packages.nix as scripts/fetch-wifi-firmware.py
# would.
s:
[
  { kind = "copy"; source = s.packages.wifiFirmware; to = "/"; }
]
