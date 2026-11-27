# Versions

vØrk storage is released from this repository, a release being `v0.MINOR.PATCH`, a tag on the repository's commit. Its version is the workspace's (`[workspace.package]` in the root `Cargo.toml`). Since 2026-11-27 it has a repository of its own (vØrk ADR-0033); until then it was released with vØrk under vØrk's version (0.4.0, 0.5.0), and it keeps that series: its first release here is 0.6.0. It works with the vØrk release whose local API it's built against (`vork-api` in `Cargo.toml`, pinned to a vØrk tag) and newer.

- **A build between releases** is the next release's number, `dev` and the commit count (`git rev-list --count HEAD`), which only grows, so newer builds always sort above older ones: `0.6.0-dev.100`.
- **A build is the release's** when its commit carries the tag `v` + the version; the build scripts look for it.

| | release `0.6.0` | build between releases |
|---|---|---|
| Windows | `vork-storage-0.6.0.msi` | `vork-storage-0.6.0-dev.100.msi` |
| Debian, Ubuntu | `vork-storage_0.6.0_amd64.deb` | `vork-storage_0.6.0~dev.100.<commit>_amd64.deb` |
| Android | `vork-storage-0.6.0.apk` (versionName `0.6.0`) | versionName `0.6.0-dev.100` |
| Docker, Home Assistant | `vork-storage-linux-x86_64.tar.gz`, `-aarch64` | — |

The MSI's own version is `MAJOR.MINOR.<1000 + commit count>` and the Android versionCode `1000 + commit count`, so every build is newer than the one before, including those made in vØrk's repository (whose count went up to 210).

Until storage moved to vØrk (2026-11-18), storage (then retifs) and its apps had a version series of their own.
