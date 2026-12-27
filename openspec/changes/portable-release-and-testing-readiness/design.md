# Design: Portable Release Packaging & Testing Readiness

## Static `libFLAC` Linking Strategy

`djm-daemon` depends on `flac-bound` -> `flac-sys`, whose crate root emits `#[link(name = "flac")]`.

- **Default (local build)**: `crates/djm-daemon/build.rs` searches standard library directories for `libFLAC.so`, symlinks it to `$OUT_DIR/libflac.so`, and emits `cargo:rustc-link-search=native=$OUT_DIR`. This preserves zero-friction local builds on Arch/CachyOS where only `libFLAC.so` is shipped.
- **Static CI build (`DJM_STATIC_FLAC=1` on `ubuntu-22.04` / `ubuntu-22.04-arm`)**:
  - Building on `ubuntu-22.04` and `ubuntu-22.04-arm` keeps the maximum required glibc symbol at `GLIBC_2.35`, ensuring compatibility with Raspberry Pi OS Bookworm / Debian 12 (`glibc 2.36`), Ubuntu 22.04+, Fedora, and Arch / CachyOS.
  - Ubuntu runners install `libasound2-dev libflac-dev libogg-dev pkg-config`, which provide `libFLAC.a` and `libogg.a`.
  - `build.rs` emits `cargo:rerun-if-env-changed=DJM_STATIC_FLAC`.
  - When `DJM_STATIC_FLAC=1`, `build.rs` searches for `libFLAC.a` and `libogg.a`, symlinks `libFLAC.a` to `$OUT_DIR/libflac.a` (removing any stale `$OUT_DIR/libflac.so`), symlinks `libogg.a` to `$OUT_DIR/libogg.a`, and emits:
    - `cargo:rustc-link-search=native=$OUT_DIR`
    - `cargo:rustc-link-lib=static=flac`
    - `cargo:rustc-link-arg=-Wl,-Bstatic`
    - `cargo:rustc-link-arg=-l:libogg.a`
    - `cargo:rustc-link-arg=-Wl,-Bdynamic`
  - Passing `libogg.a` via `cargo:rustc-link-arg` places it after `flac-sys`'s `-lflac` on the GNU `ld` command line so all Ogg symbols referenced by `libFLAC.a` resolve reliably. Because `$OUT_DIR` contains only `libflac.a` (and we remove the CI step that symlinked `/usr/lib/.../libflac.so`), `-lflac` resolves statically to `libflac.a`.
  - CI verifies all packaged binaries: fails if `ldd djm-daemon` references `libFLAC` or `libogg`, and fails if `readelf -V` / `objdump -T` reports any `GLIBC_2.36` or newer symbol requirement.

## Release Workflow Gating & Prereleases

- Run `cargo test --workspace` in the Linux build job (on `x86_64-unknown-linux-gnu`) before packaging.
- Copy `djm-prodj` into `$PKG_DIR/bin/` alongside `djm-box`, `djm-daemon`, `djm-tui`, and `djm-remote`.
- In the `release` job, detect prerelease tags (`contains(github.ref_name, '-')`) and pass `prerelease: ${{ contains(github.ref_name, '-') }}` to `softprops/action-gh-release@v2`.

## Studio Test Reliability

- `test_session_grouping_and_warmup_detection` currently checks `rec_dir.exists()` instead of checking for the specific `pt06` fixture log, causing false failures on any machine where `/home/bram/Recordings` exists without those files.
- Fix the guard to check for `AlphaTheta_DJM-A9_2026-10-30_23-00-02_pt06.log` (and `pt04`), and add a self-contained synthetic test using a temporary directory so session grouping and warmup detection are always verified in CI.
