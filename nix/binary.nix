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
  version = "0.2.2";
  url = "https://github.com/skea999/log-notify/releases/download/v0.2.2/log-notify-v0.2.2-x86_64-musl.tar.gz";
  # Replace with the release tarball sha256 before a manual flake build.
  sha256 = "d84ad73b6eb0e9c76ffc766deedda6c4ffd01fd858026be1df03607351440e07";
}
