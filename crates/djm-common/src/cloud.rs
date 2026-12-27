use crate::config::{CloudConfig, StorageConfig};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub fn default_sync_status_path() -> PathBuf {
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        PathBuf::from(runtime_dir).join("djm-sync-status.json")
    } else if Path::new("/run/user/1000").exists() {
        PathBuf::from("/run/user/1000/djm-sync-status.json")
    } else {
        let uid = unsafe { libc::getuid() };
        PathBuf::from(format!("/tmp/djm-sync-status-{}.json", uid))
    }
}

/// Persisted ledger record for a verified cloud upload (`.cloud_sync_state.json`)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifiedUploadRecord {
    pub local_filename: String,
    pub remote_path: String,
    pub upload_mode: String,
    pub local_size_bytes: u64,
    pub checksum: Option<String>,
    pub verified: bool,
    pub verified_at_rfc3339: String,
    /// True if this record represents a verified raw lossless upload of the source `.flac`
    pub is_raw_lossless: bool,
    /// True if this record represents a verified auto-mastered MP3 derived from `local_filename`
    pub is_mastered_mp3: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CloudSyncLedger {
    /// Map keyed by `<local_filename>::<upload_mode>`
    pub records: HashMap<String, VerifiedUploadRecord>,
}

impl CloudSyncLedger {
    pub fn ledger_path(output_dir: &Path) -> PathBuf {
        output_dir.join(".cloud_sync_state.json")
    }

    pub fn load(output_dir: &Path) -> Self {
        let path = Self::ledger_path(output_dir);
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(ledger) = serde_json::from_str::<Self>(&raw) {
                return ledger;
            }
        }
        Self::default()
    }

    pub fn save_atomic(&self, output_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(output_dir)?;
        let path = Self::ledger_path(output_dir);
        let tmp = output_dir.join(".cloud_sync_state.json.tmp");
        let content = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        std::fs::write(&tmp, content)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn key(local_filename: &str, upload_mode: &str) -> String {
        format!("{}::{}", local_filename, upload_mode)
    }

    pub fn mark_verified(&mut self, record: VerifiedUploadRecord) {
        let k = Self::key(&record.local_filename, &record.upload_mode);
        self.records.insert(k, record);
    }

    pub fn is_verified(&self, local_filename: &str, upload_mode: &str) -> bool {
        self.records
            .get(&Self::key(local_filename, upload_mode))
            .map(|r| r.verified)
            .unwrap_or(false)
    }

    pub fn has_verified_raw(&self, local_filename: &str) -> bool {
        self.records
            .values()
            .any(|r| r.local_filename == local_filename && r.verified && r.is_raw_lossless)
    }

    pub fn has_verified_mp3(&self, local_filename: &str) -> bool {
        self.records
            .values()
            .any(|r| r.local_filename == local_filename && r.verified && r.is_mastered_mp3)
    }

    pub fn verified_count(&self) -> usize {
        self.records.values().filter(|r| r.verified).count()
    }
}

/// Live status snapshot written by `djm-box cloud daemon` and read by `djm-remote`, `djm-tui`, and CLI.
/// NEVER contains OAuth tokens, passwords, or remote credentials.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CloudSyncStatus {
    pub enabled: bool,
    pub state: String, // "disabled" | "idle" | "mastering" | "uploading" | "paused_recording" | "tripped" | "offline" | "error"
    pub remote: String,
    pub upload_mode: String,
    pub delete_after_upload: String,
    pub during_recording: String,
    pub active_file: Option<String>,
    pub progress_pct: Option<f32>,
    pub transfer_speed: Option<String>,
    pub eta: Option<String>,
    pub pending_count: usize,
    pub verified_count: usize,
    pub last_verified_file: Option<String>,
    pub last_verified_at: Option<String>,
    pub last_error: Option<String>,
    pub circuit_breaker_reason: Option<String>,
    pub free_disk_gb: f64,
    pub auto_prune_below_gb: f64,
    pub warnings: Vec<String>,
    pub updated_at_rfc3339: String,
}

impl Default for CloudSyncStatus {
    fn default() -> Self {
        Self {
            enabled: false,
            state: "disabled".to_string(),
            remote: String::new(),
            upload_mode: "mastered_mp3".to_string(),
            delete_after_upload: "never".to_string(),
            during_recording: "off".to_string(),
            active_file: None,
            progress_pct: None,
            transfer_speed: None,
            eta: None,
            pending_count: 0,
            verified_count: 0,
            last_verified_file: None,
            last_verified_at: None,
            last_error: None,
            circuit_breaker_reason: None,
            free_disk_gb: 0.0,
            auto_prune_below_gb: 10.0,
            warnings: Vec::new(),
            updated_at_rfc3339: String::new(),
        }
    }
}

impl CloudSyncStatus {
    pub fn load(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn save_atomic(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let content = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        std::fs::write(&tmp, content)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// Redacts potential OAuth tokens, bearer headers, and passwords case-insensitively
/// while preserving surrounding error context.
pub fn redact_secrets(input: &str) -> String {
    let mut out = input.to_string();
    for key in [
        "access_token",
        "refresh_token",
        "client_secret",
        "authorization",
        "password",
        "secret",
        "token",
    ] {
        let mut search_from = 0;
        loop {
            let lower = out.to_ascii_lowercase();
            let Some(rel_idx) = lower[search_from..].find(key) else {
                break;
            };
            let idx = search_from + rel_idx;
            let after_key = idx + key.len();
            let rest = &out[after_key..];
            // Check for `=value`, `: value`, or `":"value"` separators
            let sep_len = if rest.starts_with("\":\"") {
                3
            } else if rest.starts_with("\": \"") {
                4
            } else if rest.starts_with('=') || rest.starts_with(':') {
                let mut l = 1;
                while rest.as_bytes().get(l) == Some(&b' ') {
                    l += 1;
                }
                l
            } else {
                search_from = after_key;
                continue;
            };

            let val_start = after_key + sep_len;
            if out[val_start..].starts_with("[REDACTED]") {
                search_from = val_start + 10;
                continue;
            }
            let val_end = out[val_start..]
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '}' | '&' | ';'))
                .map(|p| val_start + p)
                .unwrap_or(out.len());
            out.replace_range(val_start..val_end, "[REDACTED]");
            search_from = val_start + 10;
        }
    }
    out
}

/// Evaluates whether the live-recording audio-health circuit-breaker should trip.
/// Returns `Some(reason)` on trip, `None` when healthy.
pub fn evaluate_live_health_trip(
    initial_xruns: u64,
    current_xruns: u64,
    initial_overruns: u64,
    current_overruns: u64,
    baseline_peak_pct: u8,
    current_peak_pct: u8,
    margin_pct: u8,
    hard_ceiling_pct: u8,
) -> Option<String> {
    if current_xruns > initial_xruns {
        return Some(format!(
            "ALSA xrun detected during live sync (+{} xrun(s))",
            current_xruns - initial_xruns
        ));
    }
    if current_overruns > initial_overruns {
        return Some(format!(
            "Audio ring-buffer overrun detected during live sync (+{} overrun(s))",
            current_overruns - initial_overruns
        ));
    }
    let threshold = baseline_peak_pct
        .saturating_add(margin_pct)
        .min(hard_ceiling_pct);
    if current_peak_pct >= threshold {
        return Some(format!(
            "Ring-buffer peak {}% exceeded safe live threshold {}% (baseline {}% + margin {}%, ceiling {}%)",
            current_peak_pct, threshold, baseline_peak_pct, margin_pct, hard_ceiling_pct
        ));
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
pub struct PruneDecision {
    pub files_to_delete: Vec<PathBuf>,
    pub bytes_to_reclaim: u64,
    pub warnings: Vec<String>,
}

/// Determines which local files are eligible for safe deletion/pruning.
/// Invariant: un-uploaded audio files are NEVER returned for deletion.
pub fn plan_pruning(
    output_dir: &Path,
    ledger: &CloudSyncLedger,
    cloud_cfg: &CloudConfig,
    storage_cfg: &StorageConfig,
    free_disk_gb: f64,
    active_filename: Option<&str>,
) -> PruneDecision {
    let mut files_to_delete = Vec::new();
    let mut bytes_to_reclaim = 0u64;
    let mut warnings = Vec::new();

    // 1. Always clean verified temporary MP3s inside `.cloud_cache/`
    let cache_dir = output_dir.join(".cloud_cache");
    if let Ok(entries) = std::fs::read_dir(&cache_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("mp3") {
                if let Some(fname) = p.file_name().and_then(|n| n.to_str()) {
                    let source_flac = fname.replace("_mastered.mp3", ".flac");
                    if ledger.has_verified_mp3(&source_flac) {
                        let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        files_to_delete.push(p);
                        bytes_to_reclaim += sz;
                    }
                }
            }
        }
    }

    // Collect finalized `.flac` files sorted oldest-first (by filename timestamp / mtime)
    let mut flac_candidates: Vec<(String, PathBuf, u64)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(output_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !fname.ends_with(".flac") || fname.ends_with(".flac.part") {
                continue;
            }
            if active_filename == Some(fname) {
                continue;
            }
            let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
            flac_candidates.push((fname.to_string(), p, sz));
        }
    }
    flac_candidates.sort_by(|a, b| a.0.cmp(&b.0));

    let is_eligible_raw = |fname: &str| -> bool {
        match cloud_cfg.delete_after_upload.as_str() {
            "verified_uploaded" => ledger.has_verified_raw(fname),
            "replace_raw_with_mp3" => {
                ledger.has_verified_raw(fname) || ledger.has_verified_mp3(fname)
            }
            _ => false,
        }
    };

    // 2. Immediate post-upload deletion when delete_after_upload != "never"
    if cloud_cfg.delete_after_upload != "never" {
        for (fname, path, sz) in &flac_candidates {
            if is_eligible_raw(fname) {
                files_to_delete.push(path.clone());
                bytes_to_reclaim += *sz;
            }
        }
    }

    // 3. Optional age-based pruning (retention_days > 0) for verified-eligible files only
    if storage_cfg.retention_days > 0 {
        let max_age = std::time::Duration::from_secs(storage_cfg.retention_days as u64 * 86_400);
        let now_sys = std::time::SystemTime::now();
        for (fname, path, sz) in &flac_candidates {
            if files_to_delete.contains(path) {
                continue;
            }
            let can_prune = ledger.has_verified_raw(fname)
                || (cloud_cfg.delete_after_upload == "replace_raw_with_mp3"
                    && ledger.has_verified_mp3(fname));
            if !can_prune {
                continue;
            }
            let is_old = std::fs::metadata(path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|mtime| now_sys.duration_since(mtime).ok())
                .map(|age| age >= max_age)
                .unwrap_or(false);
            if is_old {
                files_to_delete.push(path.clone());
                bytes_to_reclaim += *sz;
            }
        }
    }

    // 4. Low-disk auto-prune when free_disk_gb < auto_prune_below_gb
    if storage_cfg.auto_prune_below_gb > 0.0 && free_disk_gb < storage_cfg.auto_prune_below_gb {
        let target_bytes = ((storage_cfg.target_free_disk_gb - free_disk_gb).max(0.0)
            * 1024.0
            * 1024.0
            * 1024.0) as u64;
        let mut eligible_found = false;

        for (fname, path, sz) in &flac_candidates {
            if bytes_to_reclaim >= target_bytes {
                break;
            }
            if files_to_delete.contains(path) {
                eligible_found = true;
                continue;
            }
            // Low-disk prune eligibility:
            // - raw_flac / all: raw file verified uploaded
            // - mastered_mp3: ONLY eligible if delete_after_upload == "replace_raw_with_mp3"
            let can_prune = ledger.has_verified_raw(fname)
                || (cloud_cfg.delete_after_upload == "replace_raw_with_mp3"
                    && ledger.has_verified_mp3(fname));

            if can_prune {
                eligible_found = true;
                files_to_delete.push(path.clone());
                bytes_to_reclaim += *sz;
            }
        }

        if !eligible_found && cloud_cfg.upload_mode == "mastered_mp3" && cloud_cfg.delete_after_upload != "replace_raw_with_mp3" {
            warnings.push(
                "Disk space is below auto_prune_below_gb, but upload_mode='mastered_mp3' does not upload raw FLACs; set delete_after_upload='replace_raw_with_mp3' or upload raw FLACs to allow pruning raw files.".to_string()
            );
        }
    }

    PruneDecision {
        files_to_delete,
        bytes_to_reclaim,
        warnings,
    }
}

/// Checks whether the host kernel enforces `IOSchedulingClass=idle` (BFQ) and user cgroup `cpu` delegation.
pub fn inspect_kernel_throttling() -> Vec<String> {
    let mut warnings = Vec::new();

    // Check user cgroup cpu controller delegation
    if let Ok(cgroup_info) = std::fs::read_to_string("/proc/self/cgroup") {
        if let Some(rel_path) = cgroup_info.lines().next().and_then(|l| l.split(':').nth(2)) {
            let controllers_path = PathBuf::from("/sys/fs/cgroup")
                .join(rel_path.trim_start_matches('/'))
                .join("cgroup.controllers");
            if let Ok(controllers) = std::fs::read_to_string(&controllers_path) {
                if !controllers.split_whitespace().any(|c| c == "cpu") {
                    warnings.push(
                        "Systemd user cgroup does not delegate the 'cpu' controller; CPUQuota=25% on djm-box-sync.service may not be enforced.".to_string()
                    );
                }
            }
        }
    }

    // Check block schedulers under /sys/block/*/queue/scheduler
    if let Ok(entries) = std::fs::read_dir("/sys/block") {
        let mut saw_any = false;
        let mut saw_bfq = false;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("loop") || name.starts_with("ram") || name.starts_with("zram") {
                continue;
            }
            let sched_path = entry.path().join("queue/scheduler");
            if let Ok(content) = std::fs::read_to_string(&sched_path) {
                saw_any = true;
                if content.contains("[bfq]") {
                    saw_bfq = true;
                }
            }
        }
        if saw_any && !saw_bfq {
            warnings.push(
                "Storage devices are not using the 'bfq' I/O scheduler (NVMe commonly uses 'none'); IOSchedulingClass=idle may be a no-op.".to_string()
            );
        }
    }

    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_live_health_circuit_breaker_baseline_and_xruns() {
        // Healthy: baseline 15%, current 30% < 15 + 20 = 35%
        assert_eq!(
            evaluate_live_health_trip(0, 0, 0, 0, 15, 30, 20, 75),
            None
        );

        // Trips when peak exceeds baseline + margin (15 + 20 = 35%)
        let trip = evaluate_live_health_trip(0, 0, 0, 0, 15, 36, 20, 75);
        assert!(trip.is_some());
        assert!(trip.unwrap().contains("36%"));

        // Trips on any xrun
        let trip_xrun = evaluate_live_health_trip(2, 3, 0, 0, 10, 10, 20, 75);
        assert!(trip_xrun.unwrap().contains("xrun"));

        // Trips on any ring overrun
        let trip_overrun = evaluate_live_health_trip(0, 0, 0, 1, 10, 10, 20, 75);
        assert!(trip_overrun.unwrap().contains("overrun"));

        // Hard ceiling caps baseline + margin
        let trip_ceil = evaluate_live_health_trip(0, 0, 0, 0, 65, 76, 20, 75);
        assert!(trip_ceil.is_some());
    }

    #[test]
    fn test_pruning_protects_raw_flac_in_mastered_mp3_mode() {
        let tmp = std::env::temp_dir().join(format!("djm_prune_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join(".cloud_cache")).unwrap();

        let raw_flac = tmp.join("Pioneer_DJM-V10_2026-12-27_23-00-00_pt01.flac");
        let cached_mp3 = tmp.join(".cloud_cache/Pioneer_DJM-V10_2026-12-27_23-00-00_pt01_mastered.mp3");
        let unuploaded = tmp.join("Pioneer_DJM-V10_2026-12-28_02-00-00_pt02.flac");
        std::fs::write(&raw_flac, vec![0u8; 4096]).unwrap();
        std::fs::write(&cached_mp3, vec![0u8; 1024]).unwrap();
        std::fs::write(&unuploaded, vec![0u8; 4096]).unwrap();

        let mut ledger = CloudSyncLedger::default();
        ledger.mark_verified(VerifiedUploadRecord {
            local_filename: "Pioneer_DJM-V10_2026-12-27_23-00-00_pt01.flac".to_string(),
            remote_path: "gdrive:DJM/pt01_mastered.mp3".to_string(),
            upload_mode: "mastered_mp3".to_string(),
            local_size_bytes: 1024,
            checksum: Some("abc".to_string()),
            verified: true,
            verified_at_rfc3339: "2026-12-27T23:30:00Z".to_string(),
            is_raw_lossless: false,
            is_mastered_mp3: true,
        });

        let mut cloud_cfg = CloudConfig::default();
        cloud_cfg.upload_mode = "mastered_mp3".to_string();
        cloud_cfg.delete_after_upload = "verified_uploaded".to_string();
        let storage_cfg = StorageConfig::default();

        // 1. verified_uploaded in mastered_mp3 mode MUST preserve raw FLAC, delete only cached MP3
        let plan = plan_pruning(&tmp, &ledger, &cloud_cfg, &storage_cfg, 5.0, None);
        assert!(plan.files_to_delete.contains(&cached_mp3));
        assert!(!plan.files_to_delete.contains(&raw_flac));
        assert!(!plan.files_to_delete.contains(&unuploaded));
        assert!(!plan.warnings.is_empty());

        // 2. replace_raw_with_mp3 explicitly allows deleting raw_flac, NEVER unuploaded
        cloud_cfg.delete_after_upload = "replace_raw_with_mp3".to_string();
        let plan2 = plan_pruning(&tmp, &ledger, &cloud_cfg, &storage_cfg, 5.0, None);
        assert!(plan2.files_to_delete.contains(&raw_flac));
        assert!(!plan2.files_to_delete.contains(&unuploaded));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_redact_secrets() {
        let msg = "rclone failed: Access_Token=ya29.supersecretvalue while uploading (retry later)";
        let clean = redact_secrets(msg);
        assert!(!clean.contains("ya29"));
        assert!(clean.contains("[REDACTED]"));
        assert!(clean.contains("while uploading (retry later)"));

        let json_msg = r#"{"refresh_token":"1//abc999","error":"expired"}"#;
        let clean_json = redact_secrets(json_msg);
        assert!(!clean_json.contains("abc999"));
        assert!(clean_json.contains("[REDACTED]"));
        assert!(clean_json.contains("expired"));
    }
}
