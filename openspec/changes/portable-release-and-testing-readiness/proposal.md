# Proposal

## Why

Pre-compiled Linux release tarballs built on Ubuntu 24.04 fail to start `djm-daemon` on Arch Linux / CachyOS (and newer distros shipping FLAC 1.5+) because `djm-daemon` dynamically links against `libFLAC.so.12` while those systems ship `libFLAC.so.14`. Additionally, Ubuntu 24.04 runners link against `glibc 2.39`, which breaks Raspberry Pi OS Bookworm and Debian 12 (`glibc 2.36`).

Additionally, the `testing` branch introduces `djm-prodj` (`djm-box-prodj.service`) and new Post-Event Studio tests, but:
- `.github/workflows/release.yml` does not package `djm-prodj` in the release tarballs.
- `.github/workflows/release.yml` does not run `cargo test --workspace` before releasing and does not mark `v*-*` prerelease tags as GitHub prereleases.
- `studio::tests::test_session_grouping_and_warmup_detection` fails whenever `/home/bram/Recordings` exists without the 2026-10-30 fixture logs.

## What Changes

- **Static `libFLAC` + `libogg` linking for CI releases (`crates/djm-daemon/build.rs`, `.github/workflows/release.yml`)**:
  - When `DJM_STATIC_FLAC=1` is set (used by CI), `djm-daemon/build.rs` locates `libFLAC.a` and `libogg.a`, symlinks `libFLAC.a` to `$OUT_DIR/libflac.a`, and links both statically so `djm-daemon` has no runtime `libFLAC.so.*` or `libogg.so.*` dependency.
  - Local developer builds without `DJM_STATIC_FLAC=1` continue to dynamically link `libFLAC.so` so building on distros without static archives (such as Arch Linux) keeps working out of the box.
  - Build Linux release artifacts on `ubuntu-22.04` and `ubuntu-22.04-arm` (`glibc 2.35`) so binaries run on Debian 12 / Raspberry Pi OS Bookworm (`glibc 2.36`), Ubuntu 22.04+, Fedora, and Arch / CachyOS.
  - Add CI verification steps asserting `djm-daemon` has no dynamic `libFLAC`/`libogg` dependency (`ldd`) and that no packaged binary requires a `GLIBC` symbol newer than `2.35`.
- **Complete `testing` binary packaging & CI prerelease workflow (`.github/workflows/release.yml`, `Cargo.toml`)**:
  - Package `djm-prodj` alongside `djm-box`, `djm-daemon`, `djm-tui`, and `djm-remote`.
  - Add a `cargo test --workspace` gate in CI before building/publishing release artifacts.
  - Automatically set `prerelease: true` on GitHub Releases when the tag contains `-` (e.g. `v0.3.0-rc.1`).
- **Fix machine-dependent studio test (`crates/djm-common/src/studio.rs`)**:
  - Guard `test_session_grouping_and_warmup_detection` on the presence of the actual 2026-10-30 fixture log file (matching the sibling tests) and add a self-contained synthetic unit test covering session grouping and warmup detection so CI always exercises it.

## Capabilities

### New Capabilities
- `release-packaging`: Portable static-FLAC Linux release artifacts including all appliance binaries (`djm-box`, `djm-daemon`, `djm-tui`, `djm-remote`, `djm-prodj`), CI test gating, and tag-based prerelease publishing.

## Impact

- **Crates & CI**: `crates/djm-daemon/build.rs`, `crates/djm-common/src/studio.rs`, `.github/workflows/release.yml`, `Cargo.toml`.
- **Runtime compatibility**: Single pre-compiled x86_64/aarch64 tarballs work across Debian 12 / Raspberry Pi OS Bookworm (`glibc 2.36`), Ubuntu 22.04+, Fedora, and Arch / CachyOS without `libFLAC.so` SONAME or `GLIBC` version mismatches.
