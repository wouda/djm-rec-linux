# Release Packaging Specification

## Requirements

### Requirement: Portable `djm-daemon` Binary Without Dynamic `libFLAC` or New `glibc` Dependencies
CI release builds MUST run on `ubuntu-22.04` / `ubuntu-22.04-arm` (`glibc 2.35`) and MUST statically link `libFLAC` and `libogg` into `djm-daemon` so pre-compiled tarballs run across Raspberry Pi OS Bookworm / Debian 12 (`glibc 2.36`), Ubuntu 22.04+, Fedora, and Arch / CachyOS regardless of system `libFLAC` SONAME (`libFLAC.so.12` vs `libFLAC.so.14`).

#### Scenario: CI builds release binary with `DJM_STATIC_FLAC=1`
- **WHEN** `cargo build --release` runs with `DJM_STATIC_FLAC=1` on `ubuntu-22.04` / `ubuntu-22.04-arm` with `libflac-dev` and `libogg-dev`
- **THEN** `djm-daemon` links `libFLAC.a` and `libogg.a` statically
- **AND** `ldd djm-daemon` reports no dynamic dependency on `libFLAC` or `libogg`
- **AND** no packaged binary requires a `GLIBC` symbol newer than `2.35`

#### Scenario: Local developer builds without `DJM_STATIC_FLAC`
- **WHEN** `cargo build --release` runs without `DJM_STATIC_FLAC=1` on a system with only `libFLAC.so` (e.g. Arch Linux)
- **THEN** `djm-daemon` links dynamically against the system `libFLAC.so` and builds cleanly

### Requirement: Complete Appliance Binary Packaging
Release tarballs MUST include all appliance binaries referenced by `djm-box setup`: `djm-box`, `djm-daemon`, `djm-tui`, `djm-remote`, and `djm-prodj`.

#### Scenario: Packaging Linux release tarball
- **WHEN** the release workflow packages `djm-rec-linux-<tag>-<arch>.tar.gz`
- **THEN** `bin/` contains `djm-box`, `djm-daemon`, `djm-tui`, `djm-remote`, and `djm-prodj`

### Requirement: CI Test Gate and Tag-Based Prereleases
The release workflow MUST verify `cargo test --workspace` passes before publishing assets and MUST mark tags containing `-` (e.g. `v0.3.0-rc.1`) as GitHub prereleases.

#### Scenario: Pushing a prerelease tag
- **WHEN** a tag matching `v*-*` (such as `v0.3.0-rc.1`) is pushed
- **THEN** the release workflow runs workspace tests, builds portable binaries, and publishes a GitHub Release with `prerelease: true`
