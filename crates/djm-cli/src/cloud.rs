use anyhow::{anyhow, Result};
use chrono::Utc;
use djm_common::cloud::{
    default_sync_status_path, evaluate_live_health_trip, inspect_kernel_throttling, plan_pruning,
    redact_secrets, CloudSyncLedger, CloudSyncStatus, VerifiedUploadRecord,
};
use djm_common::config::AppConfig;
use djm_common::protocol::{default_socket_path, HotspotControl, RecordingState, Telemetry};
use djm_common::studio::Preset;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixStream;
use tracing::{info, warn};

/// Returns available disk space in GiB for the given directory.
pub fn free_disk_gb(dir: &Path) -> f64 {
    let check_path = if dir.exists() {
        dir
    } else {
        dir.parent().unwrap_or_else(|| Path::new("/"))
    };
    if let Ok(output) = Command::new("df")
        .args(["-B1", "--output=avail", &check_path.to_string_lossy()])
        .output()
    {
        if let Ok(s) = String::from_utf8(output.stdout) {
            if let Some(line) = s.lines().nth(1) {
                if let Ok(bytes) = line.trim().parse::<u64>() {
                    return bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                }
            }
        }
    }
    0.0
}

pub fn rclone_available() -> bool {
    Command::new("rclone")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Ensures `~/.config/rclone/rclone.conf` has strict `0600` permissions.
pub fn harden_rclone_config_permissions() {
    if let Some(home) = std::env::var_os("HOME") {
        let conf = PathBuf::from(home).join(".config/rclone/rclone.conf");
        if conf.exists() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
}

/// Resolves the destination remote folder using `{date}` and `{mixer}` placeholders.
pub fn resolve_remote_folder(template: &str, filename: &str) -> String {
    let date = filename
        .split('_')
        .find(|tok| tok.len() == 10 && tok.chars().nth(4) == Some('-') && tok.chars().nth(7) == Some('-'))
        .unwrap_or("unknown-date");
    let mixer = filename
        .split('_')
        .take(2)
        .collect::<Vec<_>>()
        .join("_");
    template
        .replace("{date}", date)
        .replace("{mixer}", if mixer.is_empty() { "DJM" } else { &mixer })
}

/// Renders an auto-mastered MP3 from a finalized `.flac` file using `djm_common::studio::Preset`
/// ("streaming" = -14 LUFS / -1 dBTP, "club" = -11 LUFS / -1 dBTP).
pub fn render_auto_mastered_mp3(
    source_flac: &Path,
    dest_mp3: &Path,
    preset_name: &str,
    bitrate_kbps: u32,
    single_threaded: bool,
) -> Result<()> {
    let preset = match preset_name.to_lowercase().as_str() {
        "club" => Preset::Club,
        _ => Preset::Streaming,
    };
    let target_lufs = preset.target_lufs();
    let ceiling_dbtp = preset.ceiling_dbtp();

    if let Some(parent) = dest_mp3.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_mp3 = dest_mp3.with_extension("mp3.tmp");
    let _ = std::fs::remove_file(&tmp_mp3);

    let filter = format!(
        "highpass=f=25,loudnorm=I={}:TP={}:LRA=11",
        target_lufs, ceiling_dbtp
    );

    let mut cmd = Command::new("nice");
    cmd.args(["-n", "15", "ionice", "-c3", "ffmpeg", "-y", "-nostats", "-loglevel", "error"]);
    if single_threaded {
        cmd.args(["-threads", "1"]);
    }
    cmd.args([
        "-i",
        &source_flac.to_string_lossy(),
        "-af",
        &filter,
        "-c:a",
        "libmp3lame",
        "-b:a",
        &format!("{}k", bitrate_kbps),
        "-f",
        "mp3",
        &tmp_mp3.to_string_lossy(),
    ]);

    let out = cmd.output()?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp_mp3);
        let stderr = redact_secrets(&String::from_utf8_lossy(&out.stderr));
        return Err(anyhow!("ffmpeg auto-mastering failed: {}", stderr));
    }
    std::fs::rename(&tmp_mp3, dest_mp3)?;
    Ok(())
}

/// Uploads a single file to `remote_dir` via `rclone copy` and verifies with `rclone check --one-way`.
pub fn rclone_upload_and_verify(
    rclone_bin: &str,
    local_file: &Path,
    remote_dir: &str,
    bwlimit: &str,
) -> Result<()> {
    let mut copy_cmd = Command::new(rclone_bin);
    copy_cmd.args([
        "copy",
        &local_file.to_string_lossy(),
        remote_dir,
        "--transfers",
        "1",
        "--retries",
        "3",
    ]);
    if !bwlimit.trim().is_empty() {
        copy_cmd.args(["--bwlimit", bwlimit.trim()]);
    }
    let copy_out = copy_cmd.output()?;
    if !copy_out.status.success() {
        let err = redact_secrets(&String::from_utf8_lossy(&copy_out.stderr));
        return Err(anyhow!("rclone copy failed: {}", err));
    }

    // Verify uploaded copy exists with matching size/checksum
    let fname = local_file
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("Invalid local filename"))?;
    let mut check_cmd = Command::new(rclone_bin);
    check_cmd.args([
        "check",
        &local_file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_string_lossy(),
        remote_dir,
        "--one-way",
        "--include",
        fname,
    ]);
    let check_out = check_cmd.output()?;
    if !check_out.status.success() {
        let err = redact_secrets(&String::from_utf8_lossy(&check_out.stderr));
        return Err(anyhow!("rclone verification failed: {}", err));
    }

    Ok(())
}

async fn read_latest_daemon_telemetry() -> Option<Telemetry> {
    let sock = default_socket_path();
    let stream = tokio::time::timeout(Duration::from_secs(2), UnixStream::connect(&sock))
        .await
        .ok()?
        .ok()?;
    let mut lines = BufReader::new(stream).lines();
    let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
        .await
        .ok()?
        .ok()??;
    serde_json::from_str::<Telemetry>(&line).ok()
}

/// Interactive guided setup wizard (`djm-box cloud setup`)
pub async fn cmd_cloud_setup() -> Result<()> {
    println!("\x1b[1m=== djm-box Cloud Auto-Upload Setup (rclone) ===\x1b[0m");
    if !rclone_available() {
        println!("\x1b[33m✗ rclone is not installed.\x1b[0m");
        println!("Install it first:");
        println!("  Arch / CachyOS: sudo pacman -S rclone");
        println!("  Ubuntu / Debian: sudo apt install rclone");
        return Ok(());
    }

    println!("Choose a cloud backend:");
    println!("  1) Google Drive (recommended — opens OAuth login or headless token paste)");
    println!("  2) Use an existing rclone remote (Nextcloud, S3/R2/B2, Dropbox, OneDrive, SFTP/NAS)");
    print!("Selection [1]: ");
    io::stdout().flush()?;
    let mut choice = String::new();
    io::stdin().read_line(&mut choice)?;
    let choice = choice.trim();

    let remote_target = if choice.is_empty() || choice == "1" {
        println!("\nLaunching `rclone config create djm-gdrive drive`...");
        let status = Command::new("rclone")
            .args(["config", "create", "djm-gdrive", "drive"])
            .status()?;
        if !status.success() {
            return Err(anyhow!("rclone Google Drive configuration did not complete"));
        }
        harden_rclone_config_permissions();
        "djm-gdrive:DJM-Recordings".to_string()
    } else {
        print!("Enter rclone remote:path (e.g. nextcloud:DJM-Recordings or s3:my-bucket/djm): ");
        io::stdout().flush()?;
        let mut r = String::new();
        io::stdin().read_line(&mut r)?;
        harden_rclone_config_permissions();
        r.trim().to_string()
    };

    print!("Upload profile [mastered_mp3 | raw_flac | studio_outputs | all] (default mastered_mp3): ");
    io::stdout().flush()?;
    let mut mode = String::new();
    io::stdin().read_line(&mut mode)?;
    let mode = if mode.trim().is_empty() {
        "mastered_mp3".to_string()
    } else {
        mode.trim().to_string()
    };

    print!("Delete policy [never | verified_uploaded | replace_raw_with_mp3] (default never): ");
    io::stdout().flush()?;
    let mut del = String::new();
    io::stdin().read_line(&mut del)?;
    let del = if del.trim().is_empty() {
        "never".to_string()
    } else {
        del.trim().to_string()
    };

    // Test connectivity
    println!("Testing connectivity to '{}'...", remote_target);
    let _ = Command::new("rclone").args(["mkdir", &remote_target]).status();
    let test = Command::new("rclone").args(["lsd", &remote_target]).output()?;
    if !test.status.success() {
        warn!(
            "Could not list remote '{}': {}",
            remote_target,
            redact_secrets(&String::from_utf8_lossy(&test.stderr))
        );
    } else {
        println!("✓ Remote '{}' is reachable!", remote_target);
    }

    let cfg_path = AppConfig::default_config_path();
    let mut cfg = AppConfig::load_or_create(&cfg_path)?;
    cfg.cloud.enabled = true;
    cfg.cloud.remote = remote_target.clone();
    cfg.cloud.upload_mode = mode.clone();
    cfg.cloud.delete_after_upload = del.clone();
    std::fs::write(&cfg_path, cfg.to_toml()?)?;
    harden_rclone_config_permissions();

    println!("\n✓ Saved [cloud] settings to {}", cfg_path.display());
    println!("  Remote:        {}", remote_target);
    println!("  Upload Mode:   {}", mode);
    println!("  Delete Policy: {}", del);
    println!("\nEnable background sync with:");
    println!("  systemctl --user enable --now djm-box-sync");
    Ok(())
}

/// Prints current cloud sync status, disk headroom, and kernel throttling warnings.
pub async fn cmd_cloud_status() -> Result<()> {
    let cfg = AppConfig::load_or_create(&AppConfig::default_config_path())?;
    let out_dir = cfg.storage.resolved_output_dir();
    let ledger = CloudSyncLedger::load(&out_dir);
    let free_gb = free_disk_gb(&out_dir);
    let status = CloudSyncStatus::load(&default_sync_status_path()).unwrap_or_else(|| {
        CloudSyncStatus {
            enabled: cfg.cloud.enabled,
            state: if cfg.cloud.enabled { "idle" } else { "disabled" }.to_string(),
            remote: cfg.cloud.remote.clone(),
            upload_mode: cfg.cloud.upload_mode.clone(),
            delete_after_upload: cfg.cloud.delete_after_upload.clone(),
            during_recording: cfg.cloud.during_recording.clone(),
            verified_count: ledger.verified_count(),
            free_disk_gb: free_gb,
            auto_prune_below_gb: cfg.storage.auto_prune_below_gb,
            ..Default::default()
        }
    });

    println!("\x1b[1m=== djm-box Cloud Auto-Upload & Disk Status ===\x1b[0m");
    println!("Enabled:          {}", if cfg.cloud.enabled { "\x1b[32mYES\x1b[0m" } else { "\x1b[90mNO (run 'djm-box cloud setup')\x1b[0m" });
    println!("Service State:    {}", status.state);
    println!("Remote Target:    {}", cfg.cloud.remote);
    println!("Upload Mode:      {} (Preset: {}, {} kbps MP3)", cfg.cloud.upload_mode, cfg.cloud.mastering_preset, cfg.cloud.mp3_bitrate_kbps);
    println!("During Recording: {}", cfg.cloud.during_recording);
    println!("Delete Policy:    {}", cfg.cloud.delete_after_upload);
    println!("Verified Uploads: {}", ledger.verified_count());
    println!("Free Disk:        {:.1} GB (auto-prune below {:.1} GB -> target {:.1} GB)", free_gb, cfg.storage.auto_prune_below_gb, cfg.storage.target_free_disk_gb);
    println!("rclone Installed: {}", if rclone_available() { "✓ Yes" } else { "✗ No" });

    if let Some(ref reason) = status.circuit_breaker_reason {
        println!("\x1b[33mCircuit-Breaker:  {}\x1b[0m", reason);
    }
    if let Some(ref err) = status.last_error {
        println!("\x1b[31mLast Error:       {}\x1b[0m", redact_secrets(err));
    }

    let kernel_warnings = inspect_kernel_throttling();
    for w in &kernel_warnings {
        println!("\x1b[33mWarning:          {}\x1b[0m", w);
    }
    Ok(())
}

/// Runs a single safe sync cycle (respecting recording guardrails unless dry_run).
pub async fn cmd_cloud_sync(dry_run: bool) -> Result<()> {
    let cfg = AppConfig::load_or_create(&AppConfig::default_config_path())?;
    let out_dir = cfg.storage.resolved_output_dir();
    let mut ledger = CloudSyncLedger::load(&out_dir);
    let telemetry = read_latest_daemon_telemetry().await;

    let is_recording = telemetry
        .as_ref()
        .map(|t| t.state == RecordingState::Recording)
        .unwrap_or(false);
    let active_file = telemetry.as_ref().and_then(|t| t.active_filename.clone());

    if is_recording && cfg.cloud.during_recording == "off" && !dry_run {
        println!("⏸ Recording is active and during_recording='off' — skipping sync.");
        return Ok(());
    }

    if !dry_run && !HotspotControl::has_active_network() {
        println!("⏸ Offline / booth-hotspot-only mode — skipping cloud sync.");
        return Ok(());
    }

    if !dry_run && !rclone_available() {
        return Err(anyhow!("rclone is not installed. Run 'djm-box cloud setup' for instructions."));
    }

    let mut flacs = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&out_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !fname.ends_with(".flac") || fname.ends_with(".flac.part") {
                continue;
            }
            if active_file.as_deref() == Some(fname) {
                continue;
            }
            if fname.ends_with("_ambient.flac") && !cfg.cloud.include_ambient {
                continue;
            }
            if fname.ends_with("_djm_mic.flac") && !cfg.cloud.include_djm_mic {
                continue;
            }
            if ledger.is_verified(fname, &cfg.cloud.upload_mode) {
                continue;
            }
            flacs.push((fname.to_string(), p));
        }
    }
    flacs.sort_by(|a, b| a.0.cmp(&b.0));

    if flacs.is_empty() {
        println!("✓ All finalized recordings are already synced for mode '{}'.", cfg.cloud.upload_mode);
        return Ok(());
    }

    let bwlimit = if is_recording && !cfg.cloud.live_bandwidth_limit.is_empty() {
        cfg.cloud.live_bandwidth_limit.as_str()
    } else {
        cfg.cloud.bandwidth_limit.as_str()
    };

    for (fname, path) in flacs {
        let remote_sub = resolve_remote_folder(&cfg.cloud.remote_folder_template, &fname);
        let remote_dir = format!("{}/{}", cfg.cloud.remote.trim_end_matches('/'), remote_sub);
        let stem = fname.trim_end_matches(".flac");

        if dry_run {
            println!("[dry-run] Would sync '{}' (mode={}) -> {}", fname, cfg.cloud.upload_mode, remote_dir);
            continue;
        }

        let needs_mp3 = matches!(cfg.cloud.upload_mode.as_str(), "mastered_mp3" | "all");
        let needs_raw = matches!(cfg.cloud.upload_mode.as_str(), "raw_flac" | "all");

        if needs_mp3 {
            if is_recording && cfg.cloud.during_recording == "upload_only" {
                info!("Deferring ffmpeg mastering of '{}' until recording stops (during_recording='upload_only')", fname);
                continue;
            }
            let mp3_path = out_dir
                .join(".cloud_cache")
                .join(format!("{}_mastered.mp3", stem));
            info!("Auto-mastering '{}' -> '{}' (preset={})...", fname, mp3_path.display(), cfg.cloud.mastering_preset);
            render_auto_mastered_mp3(
                &path,
                &mp3_path,
                &cfg.cloud.mastering_preset,
                cfg.cloud.mp3_bitrate_kbps,
                is_recording,
            )?;
            rclone_upload_and_verify("rclone", &mp3_path, &remote_dir, bwlimit)?;
            let sz = std::fs::metadata(&mp3_path).map(|m| m.len()).unwrap_or(0);
            ledger.mark_verified(VerifiedUploadRecord {
                local_filename: fname.clone(),
                remote_path: format!("{}/{}_mastered.mp3", remote_dir, stem),
                upload_mode: cfg.cloud.upload_mode.clone(),
                local_size_bytes: sz,
                checksum: None,
                verified: true,
                verified_at_rfc3339: Utc::now().to_rfc3339(),
                is_raw_lossless: needs_raw,
                is_mastered_mp3: true,
            });
        }

        if needs_raw {
            info!("Uploading raw FLAC '{}' -> {}...", fname, remote_dir);
            rclone_upload_and_verify("rclone", &path, &remote_dir, bwlimit)?;
            let sz = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            ledger.mark_verified(VerifiedUploadRecord {
                local_filename: fname.clone(),
                remote_path: format!("{}/{}", remote_dir, fname),
                upload_mode: cfg.cloud.upload_mode.clone(),
                local_size_bytes: sz,
                checksum: None,
                verified: true,
                verified_at_rfc3339: Utc::now().to_rfc3339(),
                is_raw_lossless: true,
                is_mastered_mp3: needs_mp3,
            });
        }

        // Upload matching .log and _prodj.jsonl sidecars if present
        for suffix in [".log", "_prodj.jsonl"] {
            let sidecar = out_dir.join(format!("{}{}", stem, suffix));
            if sidecar.exists() {
                let _ = rclone_upload_and_verify("rclone", &sidecar, &remote_dir, bwlimit);
            }
        }

        ledger.save_atomic(&out_dir)?;
        println!("✓ Verified upload: {} -> {}", fname, remote_dir);
    }

    if !dry_run {
        let _ = cmd_cloud_prune(false).await;
    }

    Ok(())
}

/// Runs safe local pruning according to `.cloud_sync_state.json`, `delete_after_upload`, and `auto_prune_below_gb`.
pub async fn cmd_cloud_prune(dry_run: bool) -> Result<()> {
    let cfg = AppConfig::load_or_create(&AppConfig::default_config_path())?;
    let out_dir = cfg.storage.resolved_output_dir();
    let ledger = CloudSyncLedger::load(&out_dir);
    let free_gb = free_disk_gb(&out_dir);
    let telemetry = read_latest_daemon_telemetry().await;
    let active_fname = telemetry.as_ref().and_then(|t| t.active_filename.as_deref().map(str::to_string));

    let plan = plan_pruning(
        &out_dir,
        &ledger,
        &cfg.cloud,
        &cfg.storage,
        free_gb,
        active_fname.as_deref(),
    );

    for w in &plan.warnings {
        println!("\x1b[33mWarning: {}\x1b[0m", w);
    }

    if plan.files_to_delete.is_empty() {
        println!("✓ No verified files eligible for pruning (free disk: {:.1} GB).", free_gb);
        return Ok(());
    }

    for path in &plan.files_to_delete {
        if dry_run {
            println!("[dry-run] Would delete verified file: {}", path.display());
        } else {
            if let Err(e) = std::fs::remove_file(path) {
                warn!("Failed to remove {}: {}", path.display(), e);
            } else {
                println!("✓ Pruned verified file: {}", path.display());
            }
        }
    }
    println!(
        "{} {:.1} MB across {} file(s).",
        if dry_run { "Would reclaim" } else { "Reclaimed" },
        plan.bytes_to_reclaim as f64 / (1024.0 * 1024.0),
        plan.files_to_delete.len()
    );
    Ok(())
}

/// Pre-gig hardware verification (`djm-box cloud selftest`):
/// Inspects kernel I/O scheduler & cgroup delegation, measures idle recording ring-buffer baseline,
/// and evaluates whether `during_recording` is safe on this host.
pub async fn cmd_cloud_selftest() -> Result<()> {
    println!("\x1b[1m=== djm-box Cloud Live-Recording Self-Test ===\x1b[0m");
    let cfg = AppConfig::load_or_create(&AppConfig::default_config_path())?;

    let warnings = inspect_kernel_throttling();
    if warnings.is_empty() {
        println!("✓ Kernel throttling checks passed (BFQ scheduler + cgroup cpu delegation active).");
    } else {
        for w in &warnings {
            println!("\x1b[33m⚠ {}\x1b[0m", w);
        }
    }

    let Some(t0) = read_latest_daemon_telemetry().await else {
        println!("\x1b[33m⚠ djm-daemon is not running — cannot measure live ring-buffer baseline.\x1b[0m");
        println!("Start djm-daemon (or `djm-box daemon --mock`) and re-run `djm-box cloud selftest`.");
        return Ok(());
    };

    println!("Measuring 5s idle baseline from djm-daemon (mixer: {})...", t0.mixer_model);
    let mut baseline_peak = t0.ring_buffer_peak_pct;
    let init_xruns = t0.xrun_count;
    let init_overruns = t0.ring_overrun_count;
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if let Some(t) = read_latest_daemon_telemetry().await {
            baseline_peak = baseline_peak.max(t.ring_buffer_peak_pct);
        }
    }

    // Run a short controlled single-threaded ffmpeg workload (synthetic 15s tone -> MP3) while monitoring health
    println!("Running controlled single-threaded ffmpeg stress check (Nice=19, -threads 1)...");
    let tmp_mp3 = std::env::temp_dir().join(format!("djm_selftest_{}.mp3", std::process::id()));
    let status = Command::new("nice")
        .args([
            "-n", "19", "ffmpeg", "-y", "-nostats", "-loglevel", "error",
            "-threads", "1", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=96000:duration=15",
            "-af", "highpass=f=25,loudnorm=I=-14:TP=-1:LRA=11",
            "-c:a", "libmp3lame", "-b:a", "320k",
            &tmp_mp3.to_string_lossy(),
        ])
        .status();
    let _ = std::fs::remove_file(&tmp_mp3);

    let t1 = read_latest_daemon_telemetry().await.unwrap_or(t0);
    let trip = evaluate_live_health_trip(
        init_xruns,
        t1.xrun_count,
        init_overruns,
        t1.ring_overrun_count,
        baseline_peak,
        t1.ring_buffer_peak_pct,
        cfg.cloud.live_ring_fill_margin_pct,
        cfg.cloud.hard_ring_fill_ceiling_pct,
    );

    println!("Baseline Peak Ring Fill:  {}%", baseline_peak);
    println!("Loaded Peak Ring Fill:    {}%", t1.ring_buffer_peak_pct);
    println!("Delta Xruns / Overruns:   +{} / +{}", t1.xrun_count.saturating_sub(init_xruns), t1.ring_overrun_count.saturating_sub(init_overruns));
    match (status, trip) {
        (Ok(s), None) if s.success() => {
            println!("\x1b[32;1m✓ PASS: Hardware maintained clean audio headroom under load.\x1b[0m");
            println!("  Recommendation: `during_recording = \"upload_only\"` is safe on this machine.");
        }
        (_, Some(reason)) => {
            println!("\x1b[31;1m✗ FAIL: Circuit-breaker would trip — {}\x1b[0m", reason);
            println!("  Recommendation: Keep `during_recording = \"off\"` on this machine.");
        }
        _ => {
            println!("\x1b[33m⚠ ffmpeg stress check could not execute (check ffmpeg installation).\x1b[0m");
        }
    }
    Ok(())
}

/// Fault-isolated background daemon (`djm-box-sync.service` -> `djm-box cloud daemon`)
pub async fn cmd_cloud_daemon() -> Result<()> {
    info!("Starting djm-box cloud sync daemon...");
    let status_path = default_sync_status_path();
    let mut last_recording_ended: Option<Instant> = None;
    let mut was_recording = false;
    let mut circuit_tripped_for_session = false;
    let mut circuit_reason: Option<String> = None;

    loop {
        let cfg = AppConfig::load_or_create(&AppConfig::default_config_path()).unwrap_or_default();
        let out_dir = cfg.storage.resolved_output_dir();
        let ledger = CloudSyncLedger::load(&out_dir);
        let free_gb = free_disk_gb(&out_dir);
        let telemetry = read_latest_daemon_telemetry().await;
        let is_recording = telemetry
            .as_ref()
            .map(|t| t.state == RecordingState::Recording)
            .unwrap_or(false);

        if was_recording && !is_recording {
            last_recording_ended = Some(Instant::now());
            circuit_tripped_for_session = false;
            circuit_reason = None;
        }
        was_recording = is_recording;

        let mut status = CloudSyncStatus {
            enabled: cfg.cloud.enabled,
            state: "idle".to_string(),
            remote: cfg.cloud.remote.clone(),
            upload_mode: cfg.cloud.upload_mode.clone(),
            delete_after_upload: cfg.cloud.delete_after_upload.clone(),
            during_recording: cfg.cloud.during_recording.clone(),
            verified_count: ledger.verified_count(),
            free_disk_gb: free_gb,
            auto_prune_below_gb: cfg.storage.auto_prune_below_gb,
            warnings: inspect_kernel_throttling(),
            circuit_breaker_reason: circuit_reason.clone(),
            updated_at_rfc3339: Utc::now().to_rfc3339(),
            ..Default::default()
        };

        if !cfg.cloud.enabled {
            status.state = "disabled".to_string();
        } else if !HotspotControl::has_active_network() {
            status.state = "offline".to_string();
        } else if is_recording && (cfg.cloud.during_recording == "off" || circuit_tripped_for_session) {
            status.state = if circuit_tripped_for_session {
                "tripped".to_string()
            } else {
                "paused_recording".to_string()
            };
        } else if !is_recording
            && last_recording_ended
                .map(|t| t.elapsed().as_secs() < cfg.cloud.idle_quiet_period_secs)
                .unwrap_or(false)
        {
            status.state = "paused_recording".to_string();
        } else {
            let init_xruns = telemetry.as_ref().map(|t| t.xrun_count).unwrap_or(0);
            let init_overruns = telemetry.as_ref().map(|t| t.ring_overrun_count).unwrap_or(0);
            let baseline_peak = telemetry.as_ref().map(|t| t.ring_buffer_peak_pct).unwrap_or(0);

            status.state = "uploading".to_string();
            let _ = status.save_atomic(&status_path);

            if let Err(e) = cmd_cloud_sync(false).await {
                status.state = "error".to_string();
                status.last_error = Some(redact_secrets(&e.to_string()));
            } else {
                status.state = "idle".to_string();
            }

            if is_recording {
                if let Some(after_t) = read_latest_daemon_telemetry().await {
                    if let Some(reason) = evaluate_live_health_trip(
                        init_xruns,
                        after_t.xrun_count,
                        init_overruns,
                        after_t.ring_overrun_count,
                        baseline_peak,
                        after_t.ring_buffer_peak_pct,
                        cfg.cloud.live_ring_fill_margin_pct,
                        cfg.cloud.hard_ring_fill_ceiling_pct,
                    ) {
                        warn!("Cloud sync circuit-breaker tripped: {}", reason);
                        circuit_tripped_for_session = true;
                        circuit_reason = Some(reason.clone());
                        status.state = "tripped".to_string();
                        status.circuit_breaker_reason = Some(reason);
                    }
                }
            }
        }

        status.verified_count = CloudSyncLedger::load(&out_dir).verified_count();
        status.updated_at_rfc3339 = Utc::now().to_rfc3339();
        let _ = status.save_atomic(&status_path);

        tokio::time::sleep(Duration::from_secs(cfg.cloud.check_interval_secs.max(10))).await;
    }
}
