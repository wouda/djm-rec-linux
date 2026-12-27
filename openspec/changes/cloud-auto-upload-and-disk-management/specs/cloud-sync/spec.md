# Cloud Sync Specification

## Requirements

### Requirement: Multi-Cloud Backend via `rclone`
The appliance MUST support automatic cloud uploading via `rclone`, including guided setup for Google Drive as well as any `rclone`-supported remote (Nextcloud/WebDAV, S3/R2/B2, Dropbox, OneDrive, SFTP/NAS).

#### Scenario: Guided Google Drive setup and credential protection
- **WHEN** the user runs `djm-box cloud setup` and chooses Google Drive
- **THEN** the CLI runs `rclone` OAuth configuration (supporting local browser and headless token paste), enforces `0600` permissions on `~/.config/rclone/rclone.conf`, verifies access to the destination folder, writes `[cloud]` settings to `config.toml` without storing credentials there, and enables `djm-box-sync.service`
- **AND** OAuth tokens and remote credentials MUST NEVER appear in logs, `djm-sync-status.json`, or `/api/cloud/status`

### Requirement: Configurable Upload Profiles Including Auto-Mastered 320 kbps MP3
`[cloud].upload_mode` MUST support `mastered_mp3`, `raw_flac`, `studio_outputs`, and `all`, with `mastering_preset` mapping to `djm_common::studio::Preset` (`"streaming"` default at -14 LUFS / -1 dBTP, or `"club"` at -11 LUFS / -1 dBTP), plus independent `include_ambient`, `include_djm_mic`, and `include_warmups` toggles.

#### Scenario: Auto-mastered MP3 upload without a timetable
- **WHEN** `upload_mode = "mastered_mp3"` and a master `.flac` recording segment finishes
- **THEN** once idle past `idle_quiet_period_secs`, the sync service auto-normalizes and limits the segment using the configured `mastering_preset` into a 320 kbps MP3, uploads the MP3 together with its `.log` and `_prodj.jsonl` into `<remote>/<remote_folder_template>/`, and verifies the remote copy

#### Scenario: Raw FLAC archival upload
- **WHEN** `upload_mode = "raw_flac"`
- **THEN** the sync service uploads finalized master `.flac` segments and logs, including `*_ambient.flac` and `*_djm_mic.flac` only when their respective config toggles are `true`

### Requirement: Booth-Safe Fault Isolation, Live-Recording Policy, and Baseline-Aware Health Circuit-Breaker
Cloud encoding and uploading MUST run in a separate OS process (`djm-box-sync.service`) configured with `Nice=19`, `IOSchedulingClass=idle`, and `CPUQuota=25%`, and MUST NEVER degrade live audio capture. `djm-daemon` MUST expose `xrun_count`, `ring_overrun_count`, `ring_buffer_fill_pct`, and rolling window `ring_buffer_peak_pct` in JSON `Telemetry`.

#### Scenario: Live recording resumes with `during_recording = "off"` (default)
- **WHEN** `during_recording = "off"` and `djm-daemon` transitions to `Recording` while `ffmpeg` auto-mastering or `rclone` upload is active
- **THEN** `djm-box-sync.service` immediately terminates the active child process group, cleans partial temp output, marks the item pending for retry, and remains paused until recording stops and `idle_quiet_period_secs` has elapsed

#### Scenario: Live upload permitted and audio health stays within baseline margin
- **WHEN** `during_recording = "upload_only"` (or `"upload_and_master"`) and finalized segments exist while `djm-daemon` is recording, after measuring the 15 s idle recording `ring_buffer_peak_pct` baseline
- **THEN** `djm-box-sync.service` processes only already-finalized files (never `.flac.part`) under `live_bandwidth_limit` and throttling while continuously watching `djm-daemon` health telemetry

#### Scenario: Audio-health circuit-breaker trips during live recording
- **WHEN** background sync work is active during `Recording` and (`xrun_count` increases OR `ring_overrun_count` increases OR sustained `ring_buffer_peak_pct` exceeds `min(baseline_peak_pct + live_ring_fill_margin_pct, hard_ring_fill_ceiling_pct)`)
- **THEN** `djm-box-sync.service` immediately terminates the child process group, logs the exact trigger metric, and stays paused (trip-and-hold) until recording stops and `idle_quiet_period_secs` elapses

#### Scenario: Pre-gig hardware & kernel enforcement check via `djm-box cloud selftest`
- **WHEN** the user runs `djm-box cloud selftest` (or `djm-box cloud status`)
- **THEN** it checks whether the storage device uses a scheduler supporting `IOSchedulingClass=idle` (warning on NVMe `none`) and whether systemd user cgroup `cpu` controller delegation is active (warning if `CPUQuota=` is unenforced)
- **AND** `selftest` measures the idle recording `ring_buffer_peak_pct` baseline first, then runs a controlled throttled workload and prints baseline vs. loaded peak fill, `xrun_count`, `ring_overrun_count`, and a PASS/FAIL recommendation for `during_recording`

#### Scenario: Offline booth hotspot mode
- **WHEN** the appliance is offline or only broadcasting the local booth hotspot without an internet route
- **THEN** `djm-box-sync.service` remains idle without raising disruptive errors and resumes automatically once internet connectivity returns

### Requirement: Multi-Surface Visibility, Controls, and Documentation
Cloud sync state and controls MUST be accessible via `djm-box cloud`, `djm-remote` (`/api/cloud/*`), Web Dashboard, TUI, and Flutter Companion app, and every `[cloud]` / `[storage]` / `[audio]` option MUST be documented in `README.md`.

#### Scenario: Triggering manual sync during active recording
- **WHEN** a client calls `POST /api/cloud/sync` while `djm-daemon` is recording
- **THEN** `djm-remote` rejects the request with `409 Conflict`
