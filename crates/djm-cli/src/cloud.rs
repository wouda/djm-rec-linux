use anyhow::{anyhow, Result};
use chrono::Utc;
use djm_common::cloud::{
    default_sync_status_path, evaluate_live_health_trip, inspect_kernel_throttling, plan_pruning,
    redact_secrets, CloudSyncLedger, CloudSyncStatus, VerifiedUploadRecord,
};
use djm_common::config::AppConfig;
use djm_common::protocol::{default_socket_path, HotspotControl, RecordingState, Telemetry};
use djm_common::studio::{parse_session_log, Preset};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command as TokioCommand;
use tokio::sync::watch;
use tracing::{info, warn};

/// Returns available disk space in GiB for the given directory.
pub fn free_disk_gb(dir: &Path) -> f64 {
    let check_path = if dir.exists() {
        dir
    } else {
        dir.parent().unwrap_or_else(|| Path::new("/"))
    };
    if let Ok(output) = StdCommand::new("df")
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
    StdCommand::new("rclone")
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
        .find(|tok| {
            tok.len() == 10 && tok.chars().nth(4) == Some('-') && tok.chars().nth(7) == Some('-')
        })
        .unwrap_or("unknown-date");
    let mixer = filename.split('_').take(2).collect::<Vec<_>>().join("_");
    template
        .replace("{date}", date)
        .replace("{mixer}", if mixer.is_empty() { "DJM" } else { &mixer })
}

/// Returns true if a segment's `.log` indicates it is a short (< 300 s) warmup soundcheck.
pub fn is_warmup_segment(flac_path: &Path) -> bool {
    let log_path = flac_path.with_extension("log");
    if !log_path.exists() {
        return false;
    }
    if let Ok(parsed) = parse_session_log(&log_path) {
        let short = parsed.total_duration_secs.map(|d| d < 300.0).unwrap_or(false);
        let silence_stopped = parsed
            .stop_reason
            .as_deref()
            .map(|r| r.contains("Silence Timeout"))
            .unwrap_or(false);
        return short && silence_stopped;
    }
    false
}

/// Runs an async child command in its own Unix session/process group (`setsid`),
/// aborting the entire process group immediately (`SIGTERM`, then `SIGKILL` after 2 s)
/// if `abort_rx` transitions to `Some(reason)`.
pub async fn run_abortable_command(
    mut cmd: TokioCommand,
    abort_rx: &mut watch::Receiver<Option<String>>,
) -> Result<std::process::Output> {
    if let Some(reason) = abort_rx.borrow().clone() {
        return Err(anyhow!("Aborted before launch: {}", reason));
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    let child = cmd.spawn()?;
    let pid = child.id();

    let wait_fut = child.wait_with_output();
    tokio::pin!(wait_fut);

    loop {
        tokio::select! {
            res = &mut wait_fut => {
                return Ok(res?);
            }
            changed = abort_rx.changed() => {
                if changed.is_ok() {
                    if let Some(reason) = abort_rx.borrow().clone() {
                        #[cfg(unix)]
                        if let Some(p) = pid {
                            unsafe {
                                libc::kill(-(p as i32), libc::SIGTERM);
                            }
                            let _ = tokio::time::timeout(Duration::from_secs(2), &mut wait_fut).await;
                            unsafe {
                                libc::kill(-(p as i32), libc::SIGKILL);
                            }
                        }
                        return Err(anyhow!("Aborted mid-flight: {}", reason));
                    }
                } else {
                    // Sender dropped; finish waiting normally
                    return Ok(wait_fut.await?);
                }
            }
        }
    }
}

/// Renders an auto-mastered MP3 from a finalized `.flac` file using `djm_common::studio::Preset`
/// ("streaming" = -14 LUFS / -1 dBTP, "club" = -11 LUFS / -1 dBTP), aborting cleanly if signaled.
pub async fn render_auto_mastered_mp3(
    source_flac: &Path,
    dest_mp3: &Path,
    preset_name: &str,
    bitrate_kbps: u32,
    single_threaded: bool,
    abort_rx: &mut watch::Receiver<Option<String>>,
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

    let mut cmd = TokioCommand::new("nice");
    cmd.args([
        "-n", "15", "ionice", "-c3", "ffmpeg", "-y", "-nostats", "-loglevel", "error",
    ]);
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

    let out = match run_abortable_command(cmd, abort_rx).await {
        Ok(o) => o,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_mp3);
            return Err(e);
        }
    };
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp_mp3);
        let stderr = redact_secrets(&String::from_utf8_lossy(&out.stderr));
        return Err(anyhow!("ffmpeg auto-mastering failed: {}", stderr));
    }
    std::fs::rename(&tmp_mp3, dest_mp3)?;
    Ok(())
}

/// Uploads a single file to `remote_dir` via `rclone copy` and verifies with `rclone check --one-way`,
/// supporting immediate mid-flight process-group abort.
pub async fn rclone_upload_and_verify(
    rclone_bin: &str,
    local_file: &Path,
    remote_dir: &str,
    bwlimit: &str,
    abort_rx: &mut watch::Receiver<Option<String>>,
) -> Result<()> {
    let mut copy_cmd = TokioCommand::new(rclone_bin);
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
    let copy_out = run_abortable_command(copy_cmd, abort_rx).await?;
    if !copy_out.status.success() {
        let err = redact_secrets(&String::from_utf8_lossy(&copy_out.stderr));
        return Err(anyhow!("rclone copy failed: {}", err));
    }

    let fname = local_file
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("Invalid local filename"))?;
    let mut check_cmd = TokioCommand::new(rclone_bin);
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
    let check_out = run_abortable_command(check_cmd, abort_rx).await?;
    if !check_out.status.success() {
        let err = redact_secrets(&String::from_utf8_lossy(&check_out.stderr));
        return Err(anyhow!("rclone verification failed: {}", err));
    }

    Ok(())
}

/// Uploads a Post-Event Studio output directory (`*_mastered/`) via `rclone copy` + `check`.
async fn rclone_upload_studio_dir(
    rclone_bin: &str,
    local_dir: &Path,
    remote_dir: &str,
    bwlimit: &str,
    abort_rx: &mut watch::Receiver<Option<String>>,
) -> Result<()> {
    let mut copy_cmd = TokioCommand::new(rclone_bin);
    copy_cmd.args([
        "copy",
        &local_dir.to_string_lossy(),
        remote_dir,
        "--transfers",
        "1",
        "--retries",
        "3",
    ]);
    if !bwlimit.trim().is_empty() {
        copy_cmd.args(["--bwlimit", bwlimit.trim()]);
    }
    let copy_out = run_abortable_command(copy_cmd, abort_rx).await?;
    if !copy_out.status.success() {
        let err = redact_secrets(&String::from_utf8_lossy(&copy_out.stderr));
        return Err(anyhow!("rclone studio copy failed: {}", err));
    }

    let mut check_cmd = TokioCommand::new(rclone_bin);
    check_cmd.args([
        "check",
        &local_dir.to_string_lossy(),
        remote_dir,
        "--one-way",
    ]);
    let check_out = run_abortable_command(check_cmd, abort_rx).await?;
    if !check_out.status.success() {
        let err = redact_secrets(&String::from_utf8_lossy(&check_out.stderr));
        return Err(anyhow!("rclone studio verification failed: {}", err));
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
        let status = StdCommand::new("rclone")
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

    println!("Testing connectivity to '{}'...", remote_target);
    let _ = StdCommand::new("rclone")
        .args(["mkdir", &remote_target])
        .status();
    let test = StdCommand::new("rclone")
        .args(["lsd", &remote_target])
        .output()?;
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
    println!(
        "Enabled:          {}",
        if cfg.cloud.enabled {
            "\x1b[32mYES\x1b[0m"
        } else {
            "\x1b[90mNO (run 'djm-box cloud setup')\x1b[0m"
        }
    );
    println!("Service State:    {}", status.state);
    println!("Remote Target:    {}", cfg.cloud.remote);
    println!(
        "Upload Mode:      {} (Preset: {}, {} kbps MP3)",
        cfg.cloud.upload_mode, cfg.cloud.mastering_preset, cfg.cloud.mp3_bitrate_kbps
    );
    println!("During Recording: {}", cfg.cloud.during_recording);
    println!("Delete Policy:    {}", cfg.cloud.delete_after_upload);
    println!("Verified Uploads: {}", ledger.verified_count());
    println!(
        "Free Disk:        {:.1} GB (auto-prune below {:.1} GB -> target {:.1} GB)",
        free_gb, cfg.storage.auto_prune_below_gb, cfg.storage.target_free_disk_gb
    );
    println!(
        "rclone Installed: {}",
        if rclone_available() { "✓ Yes" } else { "✗ No" }
    );

    if let Some(ref reason) = status.circuit_breaker_reason {
        println!("\x1b[33mCircuit-Breaker:  {}\x1b[0m", reason);
    }
    if let Some(ref err) = status.last_error {
        println!("\x1b[31mLast Error:       {}\x1b[0m", redact_secrets(err));
    }

    for w in &inspect_kernel_throttling() {
        println!("\x1b[33mWarning:          {}\x1b[0m", w);
    }
    Ok(())
}

/// Runs a single safe sync cycle with mid-flight abort support.
pub async fn run_sync_cycle(
    dry_run: bool,
    abort_rx: &mut watch::Receiver<Option<String>>,
) -> Result<()> {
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
        return Err(anyhow!(
            "rclone is not installed. Run 'djm-box cloud setup' for instructions."
        ));
    }

    let bwlimit = if is_recording && !cfg.cloud.live_bandwidth_limit.is_empty() {
        cfg.cloud.live_bandwidth_limit.as_str()
    } else {
        cfg.cloud.bandwidth_limit.as_str()
    };

    let mut synced_any = false;

    // 1. Handle `studio_outputs` or `all` (*_mastered directories)
    if matches!(cfg.cloud.upload_mode.as_str(), "studio_outputs" | "all") {
        if let Ok(entries) = std::fs::read_dir(&out_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_dir() {
                    continue;
                }
                let Some(dname) = p.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !dname.ends_with("_mastered") {
                    continue;
                }
                if ledger.is_verified(dname, "studio_outputs") {
                    continue;
                }
                let remote_dir = format!(
                    "{}/studio/{}",
                    cfg.cloud.remote.trim_end_matches('/'),
                    dname
                );
                if dry_run {
                    println!("[dry-run] Would sync studio directory '{}' -> {}", dname, remote_dir);
                    synced_any = true;
                    continue;
                }
                info!("Uploading Post-Event Studio directory '{}' -> {}...", dname, remote_dir);
                rclone_upload_studio_dir("rclone", &p, &remote_dir, bwlimit, abort_rx).await?;
                ledger.mark_verified(VerifiedUploadRecord {
                    local_filename: dname.to_string(),
                    remote_path: remote_dir.clone(),
                    upload_mode: "studio_outputs".to_string(),
                    local_size_bytes: 0,
                    checksum: None,
                    verified: true,
                    verified_at_rfc3339: Utc::now().to_rfc3339(),
                    is_raw_lossless: false,
                    is_mastered_mp3: false,
                });
                ledger.save_atomic(&out_dir)?;
                synced_any = true;
                println!("✓ Verified studio upload: {} -> {}", dname, remote_dir);
            }
        }
    }

    // 2. Handle recording segments (`mastered_mp3` | `raw_flac` | `all`)
    if matches!(
        cfg.cloud.upload_mode.as_str(),
        "mastered_mp3" | "raw_flac" | "all"
    ) {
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
                if !cfg.cloud.include_warmups && is_warmup_segment(&p) {
                    continue;
                }
                if ledger.is_verified(fname, &cfg.cloud.upload_mode) {
                    continue;
                }
                flacs.push((fname.to_string(), p));
            }
        }
        flacs.sort_by(|a, b| a.0.cmp(&b.0));

        for (fname, path) in flacs {
            let remote_sub = resolve_remote_folder(&cfg.cloud.remote_folder_template, &fname);
            let remote_dir = format!(
                "{}/{}",
                cfg.cloud.remote.trim_end_matches('/'),
                remote_sub
            );
            let stem = fname.trim_end_matches(".flac");

            if dry_run {
                println!(
                    "[dry-run] Would sync '{}' (mode={}) -> {}",
                    fname, cfg.cloud.upload_mode, remote_dir
                );
                synced_any = true;
                continue;
            }

            let needs_mp3 = matches!(cfg.cloud.upload_mode.as_str(), "mastered_mp3" | "all");
            let needs_raw = matches!(cfg.cloud.upload_mode.as_str(), "raw_flac" | "all");

            if needs_mp3 {
                if is_recording && cfg.cloud.during_recording == "upload_only" {
                    info!(
                        "Deferring ffmpeg mastering of '{}' until recording stops (during_recording='upload_only')",
                        fname
                    );
                    continue;
                }
                let mp3_path = out_dir
                    .join(".cloud_cache")
                    .join(format!("{}_mastered.mp3", stem));
                info!(
                    "Auto-mastering '{}' -> '{}' (preset={})...",
                    fname,
                    mp3_path.display(),
                    cfg.cloud.mastering_preset
                );
                render_auto_mastered_mp3(
                    &path,
                    &mp3_path,
                    &cfg.cloud.mastering_preset,
                    cfg.cloud.mp3_bitrate_kbps,
                    is_recording,
                    abort_rx,
                )
                .await?;
                rclone_upload_and_verify("rclone", &mp3_path, &remote_dir, bwlimit, abort_rx)
                    .await?;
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
                rclone_upload_and_verify("rclone", &path, &remote_dir, bwlimit, abort_rx).await?;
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

            for suffix in [".log", "_prodj.jsonl"] {
                let sidecar = out_dir.join(format!("{}{}", stem, suffix));
                if sidecar.exists() {
                    let _ = rclone_upload_and_verify(
                        "rclone",
                        &sidecar,
                        &remote_dir,
                        bwlimit,
                        abort_rx,
                    )
                    .await;
                }
            }

            ledger.save_atomic(&out_dir)?;
            synced_any = true;
            println!("✓ Verified upload: {} -> {}", fname, remote_dir);
        }
    }

    if !synced_any {
        println!(
            "✓ All finalized recordings are already synced for mode '{}'.",
            cfg.cloud.upload_mode
        );
    }

    if !dry_run {
        let _ = cmd_cloud_prune(false).await;
    }

    Ok(())
}

pub async fn cmd_cloud_sync(dry_run: bool) -> Result<()> {
    let (_tx, mut rx) = watch::channel(None);
    run_sync_cycle(dry_run, &mut rx).await
}

/// Runs safe local pruning according to `.cloud_sync_state.json`, `delete_after_upload`, `retention_days`, and `auto_prune_below_gb`.
pub async fn cmd_cloud_prune(dry_run: bool) -> Result<()> {
    let cfg = AppConfig::load_or_create(&AppConfig::default_config_path())?;
    let out_dir = cfg.storage.resolved_output_dir();
    let ledger = CloudSyncLedger::load(&out_dir);
    let free_gb = free_disk_gb(&out_dir);
    let telemetry = read_latest_daemon_telemetry().await;
    let active_fname = telemetry
        .as_ref()
        .and_then(|t| t.active_filename.as_deref().map(str::to_string));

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
        println!(
            "✓ No verified files eligible for pruning (free disk: {:.1} GB).",
            free_gb
        );
        return Ok(());
    }

    for path in &plan.files_to_delete {
        if dry_run {
            println!("[dry-run] Would delete verified file: {}", path.display());
        } else if let Err(e) = std::fs::remove_file(path) {
            warn!("Failed to remove {}: {}", path.display(), e);
        } else {
            println!("✓ Pruned verified file: {}", path.display());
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

/// Pre-gig hardware verification (`djm-box cloud selftest`)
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

    println!(
        "Measuring 5s idle baseline from djm-daemon (mixer: {})...",
        t0.mixer_model
    );
    let mut baseline_peak = t0.ring_buffer_peak_pct;
    let init_xruns = t0.xrun_count;
    let init_overruns = t0.ring_overrun_count;
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if let Some(t) = read_latest_daemon_telemetry().await {
            baseline_peak = baseline_peak.max(t.ring_buffer_peak_pct);
        }
    }

    println!("Running controlled single-threaded ffmpeg stress check (Nice=19, -threads 1)...");
    let tmp_mp3 = std::env::temp_dir().join(format!("djm_selftest_{}.mp3", std::process::id()));
    let status = StdCommand::new("nice")
        .args([
            "-n",
            "19",
            "ffmpeg",
            "-y",
            "-nostats",
            "-loglevel",
            "error",
            "-threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=96000:duration=15",
            "-af",
            "highpass=f=25,loudnorm=I=-14:TP=-1:LRA=11",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "320k",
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
    println!(
        "Delta Xruns / Overruns:   +{} / +{}",
        t1.xrun_count.saturating_sub(init_xruns),
        t1.ring_overrun_count.saturating_sub(init_overruns)
    );
    match (status, trip) {
        (Ok(s), None) if s.success() => {
            println!("\x1b[32;1m✓ PASS: Hardware maintained clean audio headroom under load.\x1b[0m");
            println!(
                "  Recommendation: `during_recording = \"upload_only\"` is safe on this machine."
            );
        }
        (_, Some(reason)) => {
            println!(
                "\x1b[31;1m✗ FAIL: Circuit-breaker would trip — {}\x1b[0m",
                reason
            );
            println!("  Recommendation: Keep `during_recording = \"off\"` on this machine.");
        }
        _ => {
            println!("\x1b[33m⚠ ffmpeg stress check could not execute (check ffmpeg installation).\x1b[0m");
        }
    }
    Ok(())
}

/// Fault-isolated background daemon (`djm-box-sync.service` -> `djm-box cloud daemon`)
/// Continuously monitors `djm-daemon` telemetry in a background task to:
/// 1. Measure a 15 s idle recording ring-buffer baseline before permitting live sync, and
/// 2. Immediately abort any running `ffmpeg`/`rclone` child process group if recording starts
///    (when `during_recording == "off"`) or if the audio-health circuit-breaker trips.
pub async fn cmd_cloud_daemon() -> Result<()> {
    info!("Starting djm-box cloud sync daemon...");
    let status_path = default_sync_status_path();
    let mut last_recording_ended: Option<Instant> = None;
    let mut recording_started_at: Option<Instant> = None;
    let mut recording_baseline_peak: u8 = 0;
    let mut was_recording = false;
    let mut circuit_tripped_for_session = false;
    let mut circuit_reason: Option<String> = None;

    // Continuous telemetry stream from djm-daemon
    let (telem_tx, telem_rx) = watch::channel::<Option<Telemetry>>(None);
    tokio::spawn(async move {
        let sock = default_socket_path();
        loop {
            match UnixStream::connect(&sock).await {
                Ok(stream) => {
                    let mut lines = BufReader::new(stream).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if let Ok(t) = serde_json::from_str::<Telemetry>(&line) {
                            let _ = telem_tx.send(Some(t));
                        }
                    }
                }
                Err(_) => {
                    let _ = telem_tx.send(None);
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
        }
    });

    loop {
        let cfg = AppConfig::load_or_create(&AppConfig::default_config_path()).unwrap_or_default();
        let out_dir = cfg.storage.resolved_output_dir();
        let ledger = CloudSyncLedger::load(&out_dir);
        let free_gb = free_disk_gb(&out_dir);
        let telemetry = telem_rx.borrow().clone();
        let is_recording = telemetry
            .as_ref()
            .map(|t| t.state == RecordingState::Recording)
            .unwrap_or(false);

        if is_recording && !was_recording {
            recording_started_at = Some(Instant::now());
            recording_baseline_peak = telemetry
                .as_ref()
                .map(|t| t.ring_buffer_peak_pct)
                .unwrap_or(0);
        } else if is_recording {
            if let Some(started) = recording_started_at {
                if started.elapsed() < Duration::from_secs(15) {
                    if let Some(ref t) = telemetry {
                        recording_baseline_peak =
                            recording_baseline_peak.max(t.ring_buffer_peak_pct);
                    }
                }
            }
        } else if was_recording && !is_recording {
            last_recording_ended = Some(Instant::now());
            recording_started_at = None;
            recording_baseline_peak = 0;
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

        let baseline_ready = !is_recording
            || recording_started_at
                .map(|s| s.elapsed() >= Duration::from_secs(15))
                .unwrap_or(false);

        if !cfg.cloud.enabled {
            status.state = "disabled".to_string();
        } else if !HotspotControl::has_active_network() {
            status.state = "offline".to_string();
        } else if is_recording
            && (cfg.cloud.during_recording == "off" || circuit_tripped_for_session || !baseline_ready)
        {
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
            // Launch live mid-flight abort watchdog alongside sync cycle
            let (abort_tx, mut abort_rx) = watch::channel::<Option<String>>(None);
            let mut watch_telem = telem_rx.clone();
            let during_rec = cfg.cloud.during_recording.clone();
            let margin = cfg.cloud.live_ring_fill_margin_pct;
            let ceiling = cfg.cloud.hard_ring_fill_ceiling_pct;
            let init_xruns = telemetry.as_ref().map(|t| t.xrun_count).unwrap_or(0);
            let init_overruns = telemetry.as_ref().map(|t| t.ring_overrun_count).unwrap_or(0);
            let baseline_snap = recording_baseline_peak;

            let watchdog = tokio::spawn(async move {
                while watch_telem.changed().await.is_ok() {
                    let Some(t) = watch_telem.borrow().clone() else {
                        continue;
                    };
                    if t.state == RecordingState::Recording {
                        if during_rec == "off" {
                            let _ = abort_tx.send(Some(
                                "Live recording started while during_recording='off'".to_string(),
                            ));
                            break;
                        }
                        if let Some(reason) = evaluate_live_health_trip(
                            init_xruns,
                            t.xrun_count,
                            init_overruns,
                            t.ring_overrun_count,
                            baseline_snap,
                            t.ring_buffer_peak_pct,
                            margin,
                            ceiling,
                        ) {
                            let _ = abort_tx.send(Some(reason));
                            break;
                        }
                    }
                }
            });

            status.state = "uploading".to_string();
            let _ = status.save_atomic(&status_path);

            let sync_res = run_sync_cycle(false, &mut abort_rx).await;
            watchdog.abort();

            let aborted_reason = abort_rx.borrow().clone();
            if let Some(reason) = aborted_reason {
                warn!("Cloud sync aborted by live audio watchdog: {}", reason);
                circuit_tripped_for_session = true;
                circuit_reason = Some(reason.clone());
                status.state = "tripped".to_string();
                status.circuit_breaker_reason = Some(reason);
            } else if let Err(e) = sync_res {
                status.state = "error".to_string();
                status.last_error = Some(redact_secrets(&e.to_string()));
            } else {
                status.state = "idle".to_string();
            }
        }

        status.verified_count = CloudSyncLedger::load(&out_dir).verified_count();
        status.updated_at_rfc3339 = Utc::now().to_rfc3339();
        let _ = status.save_atomic(&status_path);

        let sleep_secs = if is_recording && !baseline_ready {
            3
        } else {
            cfg.cloud.check_interval_secs.max(10)
        };
        tokio::time::sleep(Duration::from_secs(sleep_secs)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_remote_folder_template() {
        let folder = resolve_remote_folder(
            "{date}_{mixer}",
            "Pioneer_DJM-V10_2026-12-27_23-00-00_pt01.flac",
        );
        assert_eq!(folder, "2026-12-27_Pioneer_DJM-V10");
    }

    #[tokio::test]
    async fn test_run_abortable_command_kills_process_group_mid_flight() {
        let (abort_tx, mut abort_rx) = watch::channel::<Option<String>>(None);
        let mut cmd = TokioCommand::new("sleep");
        cmd.arg("30");

        let start = Instant::now();
        let aborter = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = abort_tx.send(Some("Test audio xrun trip".to_string()));
        });

        let res = run_abortable_command(cmd, &mut abort_rx).await;
        aborter.await.unwrap();
        assert!(res.is_err());
        assert!(res.unwrap_err().to_string().contains("Test audio xrun trip"));
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "Process group must abort immediately, not wait 30s"
        );
    }

    #[tokio::test]
    async fn test_rclone_upload_and_verify_with_mock_script() {
        let tmp = std::env::temp_dir().join(format!("djm_rclone_mock_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let mock_rclone = tmp.join("mock_rclone.sh");
        let log_file = tmp.join("invocations.log");
        std::fs::write(
            &mock_rclone,
            format!("#!/bin/sh\necho \"$@\" >> {}\nexit 0\n", log_file.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&mock_rclone, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let dummy_flac = tmp.join("test_pt01.flac");
        std::fs::write(&dummy_flac, b"fLaC").unwrap();

        let (_tx, mut rx) = watch::channel(None);
        rclone_upload_and_verify(
            &mock_rclone.to_string_lossy(),
            &dummy_flac,
            "gdrive:DJM-Test/2026-12-27",
            "2M",
            &mut rx,
        )
        .await
        .expect("mock rclone upload + check");

        let logged = std::fs::read_to_string(&log_file).unwrap();
        assert!(logged.contains("copy"));
        assert!(logged.contains("--bwlimit 2M"));
        assert!(logged.contains("check"));
        assert!(logged.contains("--one-way"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
