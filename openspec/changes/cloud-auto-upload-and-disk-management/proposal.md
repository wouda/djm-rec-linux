# Proposal

## Why

A single club night recorded at 96 kHz / 24-bit FLAC can easily consume 15–35 GB (especially when secondary room-mic and DJM-mic streams are also written), while dedicated recording laptops and Raspberry Pis often have limited local SSD/SD storage (e.g. 20–64 GB free). Today:
- Recordings stay trapped on the appliance until someone manually copies them off.
- `audio.ambient_mic.enabled` defaults to `true`, silently writing a 48 kHz stereo FLAC from the built-in laptop mic even when no external room mic is connected, wasting 30–40% extra disk space.
- Full 24-bit raw FLAC archives are often too large for free-tier cloud accounts (e.g. 15 GB Google Drive) or slow venue uploads, whereas an auto-mastered 320 kbps MP3 (~140 MB/hour) is immediately listenable, shareable, and tiny.
- There is no automated, safe disk-retention policy to free space on the appliance once recordings have been verified in cloud storage.

## What Changes

- **Cloud Auto-Upload Service (`djm-box-sync.service` via `djm-box cloud daemon`)**:
  - Separate, fault-isolated systemd user service that subscribes to `djm-daemon`'s Unix socket and **never** runs heavy encoding or uploading during live audio recording.
  - Wraps `rclone` as the upload backend, enabling one-command OAuth setup for Google Drive as well as Nextcloud/WebDAV, S3/R2/B2, Dropbox, OneDrive, and SFTP/NAS with built-in chunked resumable uploads, checksum/size verification, and bandwidth throttling.
  - Supports configurable upload payload profiles:
    - `mastered_mp3`: Automatically normalizes and limits each completed recording segment/session using a configurable Post-Event Studio preset into a 320 kbps MP3 + session `.log` / `_prodj.jsonl` (without waiting for a timetable) and uploads those.
    - `raw_flac`: Uploads raw lossless `.flac` segments + `.log` + `_prodj.jsonl`.
    - `studio_outputs`: Uploads rendered Post-Event Studio deliverables (artist sets, full-event renders, tracklists, `.cue`, `Event_Report.*`).
    - `all`: Uploads both raw archives and mastered/studio outputs.
  - Independent toggles for including/excluding `_ambient.flac` and `_djm_mic.flac`, configurable quiet-period delay after recording stops, online/non-hotspot detection, systemd cgroup limits (`Nice=19`, `IOSchedulingClass=idle`, `CPUQuota=25%`), optional `rclone --bwlimit`, and configurable `during_recording = "off" | "upload_only" | "upload_and_master"` (default `"off"`).
  - Real-time audio-health telemetry in `djm-daemon` (`xrun_count`, `ring_overrun_count`, `ring_buffer_fill_pct`, and rolling window `ring_buffer_peak_pct`) driving a **trip-and-hold circuit-breaker** in `djm-box-sync.service`: measures idle recording baseline first (since the 100 ms ring buffer can spike briefly on 2 s `fdatasync()`), and if live upload/mastering is enabled and any xrun/overrun occurs or fill exceeds `baseline + margin` (or hard ceiling), the child process group is immediately aborted, logged, and held paused until the recording session ends; plus `djm-box cloud selftest` to verify hardware headroom and kernel I/O/cgroup enforcement before a gig.
- **Disk Space & Safe Retention Plan (`[storage]` + `[audio.ambient_mic]` + `[cloud]`)**:
  - Change default `audio.ambient_mic.enabled` from `true` to `false` (opt-in) for newly generated configs while keeping `audio.djm_mic.separate_recording = true` (existing `config.toml` files retain their explicit value; `djm-box setup` prints a one-line notice if an existing config still has `ambient_mic.enabled = true`).
  - Add a persistent upload ledger (`.cloud_sync_state.json`) tracking verified remote uploads (remote path, size/hash, timestamp, uploaded profile).
  - Add a tiered, safe `delete_after_upload` policy:
    - `never` (default): Keep all local files.
    - `verified_uploaded`: Delete only the exact local files whose matching copy is verified on the remote (e.g. removes temp mastered MP3s after upload, or removes raw FLACs only when raw FLACs were uploaded & verified).
    - `replace_raw_with_mp3`: Explicit opt-in for tiny drives — deletes local raw FLACs once their auto-mastered 320 kbps MP3 is verified in the cloud (clearly warned in config & README).
  - Add low-disk auto-pruning (`auto_prune_below_gb`, `target_free_disk_gb`, optional `retention_days`): prunes the oldest **already verified-uploaded** recordings first when free disk drops below threshold, and **never** deletes un-uploaded live recordings.
- **Full-Surface CLI, Web, TUI, Flutter & Documentation**:
  - CLI subcommands: `djm-box cloud setup`, `djm-box cloud status`, `djm-box cloud sync`, `djm-box cloud prune`, `djm-box cloud daemon`.
  - `djm-box setup` installs `rclone` (optional/recommended) and `djm-box-sync.service`.
  - Sync state & controls exposed over `djm-remote` (`/api/cloud/status`, `/api/cloud/sync`, `/api/cloud/retry`) and rendered in the Web Dashboard, TUI status bar, and Flutter Companion app.
  - Comprehensive `README.md` guide documenting every `[cloud]`, `[storage]`, and `[audio]` setting, preset combinations, disk usage math, and copy-paste setup walkthroughs for Google Drive, Nextcloud, and S3/R2.

## Capabilities

### New Capabilities
- `cloud-sync`: Fault-isolated background auto-mastering and `rclone`-based cloud uploading with configurable payload profiles, booth-safe idle/abort guardrails, and multi-surface status/controls.
- `disk-retention`: Safe default stream footprint (`ambient_mic.enabled = false`), verified upload ledger, tiered post-upload deletion modes, and low-disk auto-pruning that never discards un-uploaded audio.

## Impact

- **Crates & binaries**: `djm-common` (`CloudConfig`, retention fields in `StorageConfig`, `ambient_mic.enabled = false` default, sync ledger types), `djm-cli` (`cloud` subcommands, `djm-box-sync.service` in `setup.rs`, auto-mastering + `rclone` sync worker), `djm-remote` (`/api/cloud/*` endpoints + Web Dashboard sync panel), `djm-tui` (compact cloud sync badge), `flutter_app` (cloud sync status/action card), `README.md`.
- **Dependencies**: `rclone` (installed by `djm-box setup` or user package manager; cloud sync degrades cleanly with an actionable message if missing).
- **Operational**: Zero impact on `djm-daemon` live audio path — sync runs in a separate OS process, only when idle and online, and aborts immediately upon recording resume.
