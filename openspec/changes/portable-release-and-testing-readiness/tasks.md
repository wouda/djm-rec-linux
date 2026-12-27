# Tasks

## 1. Static `libFLAC` Support (`crates/djm-daemon`)

- [x] 1.1 Update `crates/djm-daemon/build.rs` to support `DJM_STATIC_FLAC=1` by locating and statically linking `libFLAC.a` and `libogg.a` (falling back to dynamic `libFLAC.so` when unset)

## 2. CI Release Workflow & Packaging (`.github/workflows/release.yml`, `Cargo.toml`)

- [x] 2.1 Update `.github/workflows/release.yml` to build on `ubuntu-22.04` and `ubuntu-22.04-arm` (`glibc 2.35`), install `libogg-dev`, build with `DJM_STATIC_FLAC=1`, and assert with `ldd` and symbol inspection that `djm-daemon` has no dynamic `libFLAC`/`libogg` dependency and no packaged binary requires `GLIBC > 2.35`
- [x] 2.2 Package `djm-prodj` into the release tarball in `.github/workflows/release.yml`
- [x] 2.3 Add `cargo test --workspace` gate and automatic `prerelease: ${{ contains(github.ref_name, '-') }}` to `.github/workflows/release.yml`
- [x] 2.4 Bump workspace version in `Cargo.toml` to `0.3.0-rc.1`

## 3. Studio Test Reliability (`crates/djm-common`)

- [x] 3.1 Fix `test_session_grouping_and_warmup_detection` in `crates/djm-common/src/studio.rs` to check for the specific 2026-10-30 fixture log files before running
- [x] 3.2 Add a self-contained synthetic unit test in `crates/djm-common/src/studio.rs` that verifies session grouping and warmup detection without relying on `/home/bram/Recordings`

## 4. Verification & Release

- [x] 4.1 Run `cargo test --workspace` and `cargo build --release` on `testing` and verify all tests pass
- [ ] 4.2 Commit and push to `origin/testing`, tag `v0.3.0-rc.1`, and install/run the `testing` build locally
