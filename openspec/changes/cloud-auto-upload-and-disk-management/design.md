# Design: Cloud Auto-Upload & Disk Space Management

## Architecture & Fault Isolation

To preserve `djm-rec-linux`'s strict fault isolation without adding a 6th compiled Rust binary, the sync daemon runs as a separate systemd user service invoking `djm-box cloud daemon`:

```
djm-daemon (/run/user/1000/djm-box.sock)
     |
     +---> djm-box-sync.service (`djm-box cloud daemon`)
             |-- Watches daemon RecordingState (Idle / Armed / Recording)
             |-- Checks internet reachability & non-hotspot network state
             |-- Runs ffmpeg auto-mastering (nice -n 15, ionice -c3) when mode needs MP3
             |-- Runs rclone copy --checksum --transfers 1 --bwlimit ...
             |-- Persists verified upload ledger to <output_dir>/.cloud_sync_state.json
             |-- Applies delete_after_upload + low-disk auto-prune rules
             +--> Writes lightweight status snapshot to /run/user/1000/djm-sync-status.json
                   |
                   +---> Read by djm-remote (/api/cloud/*), djm-tui, and djm-box cloud status
```

- **Booth-Safety Guardrail & Live-Recording Audio-Health Watchdog**:
  1. `djm-daemon` exposes four backward-compatible JSON `Telemetry` health fields (omitted from legacy 20-byte BLE packets): `xrun_count: u64` (incremented on ALSA `try_recover` in `alsa_capture.rs`), `ring_overrun_count: u64` (incremented when SPSC `producer.push` fails), `ring_buffer_fill_pct: u8` (current occupancy of the 100 ms ring buffer), and `ring_buffer_peak_pct: u8` (rolling high-water mark over the last 5 seconds so brief `fdatasync()` spikes are visible).
  2. `djm-box-sync.service` configures systemd cgroup limits (`Nice=19`, `IOSchedulingClass=idle`, `CPUQuota=25%`) and runs `ffmpeg -threads 1` during live recording. Because `IOSchedulingClass=idle` only takes effect under the `bfq` I/O scheduler (NVMe drives typically use `none`) and user-unit `CPUQuota=` requires systemd CPU controller delegation, `djm-box cloud selftest` and `djm-box cloud status` inspect `/sys/block/<dev>/queue/scheduler` and the user cgroup's `cgroup.controllers`, warning clearly if either kernel knob is inactive.
  3. Configurable `during_recording` policy:
     - `"off"` (default): Never encodes or uploads while `djm-daemon` reports `Recording` or within `idle_quiet_period_secs` (default `300` s) after recording stops; immediately aborts active child process group if recording starts.
     - `"upload_only"`: Allows `rclone` uploads of already-finalized `.flac`/`.mp3`/log files while recording (using `live_bandwidth_limit`, default `"2M"`), deferring `ffmpeg` auto-mastering until idle.
     - `"upload_and_master"`: Allows both single-threaded `ffmpeg` auto-mastering and `rclone` uploads of finalized segments while recording under cgroup + bandwidth limits.
  4. **Baseline-aware trip-and-hold circuit-breaker**: Because `djm-daemon`'s ring buffer is 100 ms and `fdatasync()` runs every 2 s, a fixed 25% threshold could false-trip on idle recording spikes. Instead, `djm-box-sync` measures the idle recording `ring_buffer_peak_pct` baseline over the first 15 s of a recording (with sync paused) before starting live work, and trips only when:
     - `xrun_count` increments by >= 1, OR
     - `ring_overrun_count` increments by >= 1, OR
     - sustained `ring_buffer_peak_pct` exceeds `min(baseline_peak_pct + live_ring_fill_margin_pct, hard_ring_fill_ceiling_pct)` (defaults: margin `20%`, hard ceiling `75%`).
     On trip, it immediately kills the child process group (`SIGTERM`, then `SIGKILL` after 2 s), removes partial temp files, logs the exact trigger metric, and holds paused until recording stops + `idle_quiet_period_secs` elapses.
  5. **Pre-gig hardware verification (`djm-box cloud selftest`)**: Measures the idle recording ring-buffer baseline first (live or `--mock`), then runs a controlled throttled encode + upload workload, reporting kernel scheduler/cgroup status, baseline vs. loaded peak `ring_buffer_peak_pct`, `xrun_count`, and `ring_overrun_count` with a PASS/FAIL recommendation for `during_recording`.
  6. Never attempts cloud uploads when only the local offline booth hotspot (`DJM-Box-Booth` / `10.42.0.1` with no default internet route) is active, and never touches `.flac.part` staged files.

## Configuration Schema (`~/.config/djm-box/config.toml`)

```toml
[storage]
output_dir = "~/Recordings"
min_free_disk_gb = 2.0                # Hard safety floor for live recording
auto_prune_below_gb = 10.0            # Start pruning oldest verified-uploaded files below this (0 = disabled)
target_free_disk_gb = 20.0            # Stop pruning once free space reaches this target
retention_days = 0                    # Optional age-based prune of verified-uploaded files (0 = disabled)

[audio.ambient_mic]
enabled = false                       # Changed default for fresh configs (existing configs keep their explicit value; setup prints a hint)

[cloud]
enabled = false                       # Opt-in until user runs `djm-box cloud setup`
remote = "gdrive:DJM-Recordings"      # Any rclone remote:path (Google Drive, Nextcloud, S3, SFTP, etc.)
remote_folder_template = "{date}_{mixer}" # Per-event remote folder layout
upload_mode = "mastered_mp3"          # "mastered_mp3" | "raw_flac" | "studio_outputs" | "all"
mastering_preset = "streaming"        # Matches djm_common::studio::Preset: "streaming" (-14 LUFS) | "club" (-11 LUFS)
mp3_bitrate_kbps = 320                # 192 | 256 | 320
include_ambient = false               # Include *_ambient.flac in raw/all uploads
include_djm_mic = false               # Include *_djm_mic.flac in raw/all uploads
include_warmups = false               # Skip short warmup segments (< warmup threshold) unless true
delete_after_upload = "never"         # "never" | "verified_uploaded" | "replace_raw_with_mp3"
during_recording = "off"              # "off" | "upload_only" | "upload_and_master"
live_ring_fill_margin_pct = 20        # Circuit-breaker margin (%) above idle recording baseline
hard_ring_fill_ceiling_pct = 75       # Absolute ring-buffer peak ceiling (%)
live_bandwidth_limit = "2M"           # rclone --bwlimit while recording (empty = use bandwidth_limit)
idle_quiet_period_secs = 300          # Wait 5 min after recording stops before idle work resumes
check_interval_secs = 60              # Poll interval when idle
bandwidth_limit = ""                  # Optional idle rclone --bwlimit, e.g. "10M"
```

## Auto-Mastered MP3 Pipeline (`upload_mode = "mastered_mp3"` or `"all"`)

1. Scans `<output_dir>` for finalized master `.flac` files not yet recorded as uploaded for the current `upload_mode` in `.cloud_sync_state.json`.
2. Reuses `djm-common::studio`'s analysis & rendering logic (high-pass 25 Hz, loudnorm gain to preset target LUFS, 4× oversampled peak limiter to preset ceiling, 320 kbps CBR MP3) writing to `<output_dir>/.cloud_cache/<stem>_mastered.mp3.tmp` -> renamed atomically to `.mp3` on completion.
3. Uploads `<stem>_mastered.mp3` along with the session `.log` and `_prodj.jsonl` (if present) into `<remote>/<remote_folder_template>/` via `rclone copy --stats=5s --stats-one-line --retries 3`.
4. Verifies upload via `rclone check --one-way` (or `rclone lsjson` size + hash match for remotes supporting MD5/SHA1, falling back to exact byte-size verification where remotes lack hashes).
5. Records verification metadata (remote path, local size, checksum, verified timestamp, profile) atomically into `.cloud_sync_state.json`.

## Safe Deletion & Low-Disk Auto-Prune Rules

- **Strict invariant**: Un-uploaded audio files are **NEVER** deleted automatically under any `delete_after_upload` or `auto_prune_below_gb` setting.
- **`delete_after_upload = "never"`**: Keep local raw FLACs and keep/clean only internal `.cloud_cache/` temp MP3s (temp cache MP3s are cleaned after verified upload so they don't bloat disk).
- **`delete_after_upload = "verified_uploaded"`**:
  - In `raw_flac` / `all` mode: deletes a local raw `.flac` (and its uploaded sidecars) only after that exact file's upload is verified in `.cloud_sync_state.json`.
  - In `mastered_mp3` mode: deletes only the temporary mastered MP3 cache file — **never** deletes the raw `.flac`, because the raw lossless file was not uploaded.
  - In `studio_outputs` mode: deletes verified rendered Studio outputs while keeping raw `.flac` untouched.
- **`delete_after_upload = "replace_raw_with_mp3"`**:
  - Explicitly allows deleting the local raw `.flac` (and optional companion streams) once its `mastered_mp3` + session `.log` have been verified on the cloud remote.
  - Logged with a prominent warning in the audit log and clearly marked as lossy-replacement in `README.md` and `djm-box cloud status`.
- **Low-disk auto-prune (`auto_prune_below_gb > 0`)**:
  - Triggered while idle whenever free disk on `output_dir` drops below `auto_prune_below_gb`.
  - Always cleans already-verified temp files in `.cloud_cache/` first.
  - Sorts sessions oldest-first and deletes only files eligible under the active upload mode + deletion policy:
    - In `raw_flac` / `all` mode: raw `.flac` files verified in `.cloud_sync_state.json` are eligible.
    - In `mastered_mp3` mode: raw `.flac` files are **NOT** uploaded and are therefore **NOT** eligible for auto-pruning unless `delete_after_upload == "replace_raw_with_mp3"`; otherwise auto-prune logs a warning that disk space is low with no eligible raw files to delete.
  - Stops pruning once free disk >= `target_free_disk_gb`, and never deletes any file belonging to the currently active or un-verified session.

## Guided Setup & Credential Hygiene (`djm-box cloud setup`)

- Checks if `rclone` is installed; prints distro install hint (e.g. `sudo pacman -S rclone` / `sudo apt install rclone`) if absent.
- Interactive wizard supporting:
  1. **Google Drive** (calls `rclone config create djm-gdrive drive` — handles browser OAuth locally or `rclone authorize "drive"` headless paste for SSH/Raspberry Pi).
  2. **Nextcloud / WebDAV**, **S3 / Cloudflare R2 / Backblaze B2**, **SFTP / Home NAS**, or **Existing rclone remote**.
- Enforces `0600` permissions on `~/.config/rclone/rclone.conf` (which stores OAuth refresh tokens / secret keys) and guarantees that OAuth tokens, passwords, and `rclone.conf` secrets are **never** printed to logs, written to `djm-sync-status.json`, or exposed over `/api/cloud/status`.
- Lets the user pick their upload profile (`mastered_mp3` with `"streaming"` or `"club"` preset recommended for Google Drive free tier / fast sync, or `raw_flac` / `all`), deletion policy, and low-disk prune threshold.
- Tests connectivity (`rclone lsd <remote>`) before saving `[cloud]` into `config.toml` and enabling `djm-box-sync.service`.

## Multi-Surface Integration

- **CLI**: `djm-box cloud setup | status | sync [--dry-run] | prune [--dry-run] | daemon`.
- **`djm-remote` API**:
  - `GET /api/cloud/status`: returns enabled flag, configured remote & profile, active transfer progress (file, %, speed, ETA), queue count, last verified upload, disk free/prune status, and recent errors.
  - `POST /api/cloud/sync`: triggers an immediate sync cycle (returns `409 Conflict` if `djm-daemon` is actively recording).
  - `POST /api/cloud/retry`: clears backoff on failed items and retries when idle.
- **Web Dashboard**: Dedicated Cloud Sync card showing remote target, upload profile, live upload progress bar, queue/uploaded counts, disk headroom bar, and "Sync Now" / "Retry Failed" buttons.
- **TUI**: Compact status badge in header/footer (`Cloud: Idle (12 synced)` / `Cloud: Uploading 42%` / `Cloud: Paused (Rec)` / `Cloud: Error`).
- **Flutter Companion**: Cloud Sync status card on Dashboard with live progress, disk space summary, and one-tap "Sync Now" / "Retry".
