# Tasks

## 1. Config, Telemetry Health, Ledger & Defaults (`crates/djm-common`, `crates/djm-daemon`)

- [x] 1.1 Change `default_ambient_enabled()` to `false` in `crates/djm-common/src/config.rs`, update existing config unit tests, and add an informational notice in `djm-box setup` when an existing `config.toml` still has `ambient_mic.enabled = true`
- [x] 1.2 Add disk retention fields (`auto_prune_below_gb`, `target_free_disk_gb`, `retention_days`) to `StorageConfig` and add `CloudConfig` (`enabled`, `remote`, `remote_folder_template`, `upload_mode`, `mastering_preset` defaulting to `"streaming"` matching `Preset::Streaming` / `Preset::Club`, `mp3_bitrate_kbps`, `include_ambient`, `include_djm_mic`, `include_warmups`, `delete_after_upload`, `during_recording`, `live_ring_fill_margin_pct`, `hard_ring_fill_ceiling_pct`, `live_bandwidth_limit`, `idle_quiet_period_secs`, `check_interval_secs`, `bandwidth_limit`) with serde defaults and roundtrip tests
- [x] 1.3 Expose `xrun_count`, `ring_overrun_count`, `ring_buffer_fill_pct`, and rolling window `ring_buffer_peak_pct` in `Telemetry` (`crates/djm-common/src/protocol.rs`) and instrument `crates/djm-daemon/src/alsa_capture.rs` + `audio_engine.rs` with unit tests
- [x] 1.4 Add `CloudSyncLedger` (`.cloud_sync_state.json`) and `CloudSyncStatus` (`/run/user/<uid>/djm-sync-status.json`) models with atomic read/write and unit tests

## 2. Auto-Mastering, `rclone` Uploader, Health Watchdog & Pruner (`crates/djm-cli`)

- [x] 2.1 Implement `rclone` runner wrapper (remote listing, `copy`, `check`/verification, progress parsing, `--bwlimit`, process-group cancellation) with unit tests using a mock binary/script
- [x] 2.2 Implement auto-mastered MP3 rendering worker reusing `djm-common::studio` presets at `nice`/`ionice` priority (`-threads 1` when live), writing atomically into `<output_dir>/.cloud_cache/`
- [x] 2.3 Implement safe retention & low-disk pruner enforcing `never` / `verified_uploaded` / `replace_raw_with_mp3` (explicitly preserving raw `.flac` in `mastered_mp3` mode unless `replace_raw_with_mp3` is set, and never deleting un-uploaded audio); verify with unit tests for every mode
- [x] 2.4 Implement `djm-box cloud daemon` with `during_recording` policy (`off` / `upload_only` / `upload_and_master`), baseline-aware trip-and-hold audio-health circuit-breaker (15 s idle baseline + `baseline + live_ring_fill_margin_pct` / `hard_ring_fill_ceiling_pct` or any xrun/overrun), quiet-period + online/non-hotspot checks, and unit tests simulating a health trip
- [x] 2.5 Implement `djm-box cloud setup | status | sync [--dry-run] | prune [--dry-run] | selftest` subcommands (enforcing `0600` on `rclone.conf`, redacting secrets from logs/status, inspecting I/O scheduler & cgroup `cpu` controller delegation with warnings, and measuring idle baseline before stress-testing in `selftest`) and add `djm-box-sync.service` (`Nice=19`, `IOSchedulingClass=idle`, `CPUQuota=25%`) + optional `rclone` check to `djm-box setup`

## 3. Remote API, Web Dashboard, TUI & Flutter (`djm-remote`, `djm-tui`, `flutter_app`)

- [x] 3.1 Add `GET /api/cloud/status`, `POST /api/cloud/sync` (409 while recording), and `POST /api/cloud/retry` to `djm-remote` with API tests
- [x] 3.2 Add Cloud Sync panel (remote, profile, progress bar, disk headroom, Sync Now / Retry buttons) to `crates/djm-remote/assets/dashboard.html`
- [x] 3.3 Add compact Cloud Sync status badge to `crates/djm-tui`
- [x] 3.4 Add `CloudSyncStatus` model, API calls, and Dashboard Cloud Sync card with widget tests to `flutter_app`

## 4. Documentation & Verification

- [x] 4.1 Document all `[cloud]`, `[storage]`, and `[audio]` settings, upload profiles, deletion safety tiers, disk-space estimates, and Google Drive / Nextcloud / S3 setup guides in `README.md`
- [x] 4.2 Run full `cargo test --workspace` and verify CLI cloud status / selftest locally
