# Disk Retention Specification

## Requirements

### Requirement: Conservative Default Stream Footprint
New configurations MUST default `audio.ambient_mic.enabled` to `false` (opt-in) while keeping `audio.djm_mic.separate_recording = true`, reducing baseline disk usage and avoiding unintended built-in laptop microphone recordings.

#### Scenario: Fresh config creation vs. existing install
- **WHEN** `AppConfig::default()` or `djm-box setup` creates a new `config.toml`
- **THEN** `audio.ambient_mic.enabled` is `false` and `audio.djm_mic.separate_recording` is `true`
- **AND** when `djm-box setup` detects an existing `config.toml` with `audio.ambient_mic.enabled = true`, it preserves the user's explicit setting and logs a one-line notice explaining how to disable ambient capture to save disk space

### Requirement: Verified Upload Ledger
The sync service MUST persist a verification ledger (`<output_dir>/.cloud_sync_state.json`) recording each file's verified remote path, size/checksum, upload profile, and timestamp before any deletion or pruning can consider that file eligible.

#### Scenario: Upload interrupted before verification
- **WHEN** an `rclone` upload fails or is aborted before remote verification completes
- **THEN** the file is NOT marked verified in `.cloud_sync_state.json` and MUST NOT be deleted by any retention policy

### Requirement: Tiered Post-Upload Deletion Modes
`[cloud].delete_after_upload` MUST support `never` (default), `verified_uploaded`, and `replace_raw_with_mp3`.

#### Scenario: `verified_uploaded` protects raw FLAC in `mastered_mp3` mode
- **WHEN** `upload_mode = "mastered_mp3"` and `delete_after_upload = "verified_uploaded"`
- **THEN** after the mastered MP3 upload is verified, the temporary local MP3 cache is removed, while the local raw 24-bit `.flac` file is preserved

#### Scenario: `replace_raw_with_mp3` frees raw FLAC on explicit opt-in
- **WHEN** `upload_mode = "mastered_mp3"` and `delete_after_upload = "replace_raw_with_mp3"`
- **THEN** only after both the mastered MP3 and session `.log` are verified on the remote, the local raw `.flac` is deleted and the deletion is recorded in the sync log

### Requirement: Low-Disk Auto-Pruning Without Losing Un-Uploaded Audio
When `[storage].auto_prune_below_gb > 0` and free disk drops below that threshold while idle, the sync service MUST prune oldest verified-uploaded recordings first until free disk reaches `target_free_disk_gb`, and MUST NEVER delete un-uploaded recordings.

#### Scenario: Low disk space with mixed uploaded and un-uploaded sessions
- **WHEN** free disk is below `auto_prune_below_gb` and older verified-uploaded sessions exist alongside newer un-uploaded sessions
- **THEN** only eligible verified-uploaded files are deleted oldest-first, and un-uploaded recordings remain untouched

#### Scenario: Low disk space in `mastered_mp3` mode without `replace_raw_with_mp3`
- **WHEN** `upload_mode = "mastered_mp3"`, `delete_after_upload != "replace_raw_with_mp3"`, and free disk drops below `auto_prune_below_gb`
- **THEN** auto-prune cleans only verified `.cloud_cache/` temp files, leaves all local raw `.flac` files untouched, and logs a warning that no raw files are eligible for pruning under the current deletion policy
