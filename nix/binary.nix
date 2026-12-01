# Pinned musl release artifact consumed by flake.nix.
#
# WHY a prebuilt tarball: nixpkgs does not cache musl toolchains; a source
# build would compile the musl toolchain for hours. The artifact is built in
# the Alpine CI container and pinned here.
#
# RELEASE CHECKLIST: CI updates version/url/sha256 on every `v*` tag; keep this
# as the manual fallback.
#   sha256sum log-notify-<ver>-x86_64-musl.tar.gz
{
  version = "0.2.6";
  url = "https://github.com/skea999/log-notify/releases/download/v0.2.6/log-notify-v0.2.6-x86_64-musl.tar.gz";
  # Replace with the release tarball sha256 before a manual flake build.
  sha256 = "fbdcbbf01e6ed56742aeaec337c5d4fe957ccd6b8824cf6ec3238e5b7e8d5047";
}
