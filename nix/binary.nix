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
  version = "0.3.0";
  url = "https://github.com/skea999/log-notify/releases/download/v0.3.0/log-notify-v0.3.0-x86_64-musl.tar.gz";
  # Replace with the release tarball sha256 before a manual flake build.
  sha256 = "fb6658bb526730afba7fd9a7fa62cb20de2bac61a4ff31b57c0db845e9ff015c";
}
