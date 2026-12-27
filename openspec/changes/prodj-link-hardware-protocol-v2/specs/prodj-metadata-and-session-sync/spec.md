# Pro DJ Link Metadata & Recording Session Sync Specification

## Requirements

### Requirement: Pioneer `dbserver` Primary Metadata Resolution with NFS Fallback
`djm-prodj` MUST resolve loaded track metadata (title, artist, key, BPM, duration) and USB media identity (media ID and volume name) using Pioneer `dbserver` (`TCP 12523` port-mapper returning the dynamic query port, typically `1051`) and UDP `50002` media-info queries (`0x05`/`0x06`) when active, with Sun RPC / NFS `export.pdb` + `DEVSETTING.DAT` reading via typed `rekordcrate` struct fields as passive/fallback.

#### Scenario: CDJ-3000 with Device Library Plus USB stick
- **WHEN** a CDJ-3000 loads a track from a USB stick (Device Library or Device Library Plus) while `djm-prodj` holds a virtual player slot
- **THEN** `djm-prodj` queries media info (`0x05`/`0x06`) and `dbserver` (`0x2002`), caches the resolved metadata and USB volume name, and publishes non-degraded deck telemetry

#### Scenario: Passive-only mode or `dbserver` unavailable
- **WHEN** `dbserver` cannot be queried (e.g. `passive_only` mode on a full 4-player NXS2 booth)
- **THEN** `djm-prodj` attempts NFS download of `export.pdb` / `DEVSETTING.DAT` using typed `rekordcrate` parsing, or falls back cleanly to degraded mode (`degraded = true`) without disrupting On-Air logging

### Requirement: Complete Live Deck Telemetry and Real Elapsed Timing
`djm-prodj` MUST populate all live `ProDjDeckStatus` fields (`track_title`, `track_artist`, `bpm`, `effective_bpm`, `pitch_percent`, `track_key`, `is_master`, `is_on_air`, `usb_slot`, `usb_media_id`, `usb_media_name`, `duration_secs`, `playhead_secs`) and `active_media`, computing On-Air and playhead durations from real wall-clock elapsed time per deck.

#### Scenario: Track playing at +4.0% pitch on Master deck
- **WHEN** a 170.0 BPM track plays on Deck 1 with `+4.0%` pitch and Master flag set
- **THEN** broadcast `ProDjTelemetry` reports `bpm = Some(170.0)`, `pitch_percent = Some(4.0)`, `effective_bpm = Some(176.8)`, `is_master = true`, and accurate title/artist/key/USB name

### Requirement: Automatic `djm-daemon` Recording Sync and Sub-Second Offset Logging
`djm-prodj` MUST subscribe to `djm-daemon`'s Unix socket, automatically open and rotate `<active_recording_stem>_prodj.jsonl` for every recording segment and rollover, and record `recording_offset_secs` on `TrackPlayed` and `UsbHandover` entries.

#### Scenario: Recording starts and rolls over to `pt02`
- **WHEN** `djm-daemon` starts recording `Pioneer_DJM-V10_2026-12-27_23-00-00_pt01.flac` and later rolls over to `..._pt02.flac`
- **THEN** `djm-prodj` automatically writes `..._pt01_prodj.jsonl`, rotates to `..._pt02_prodj.jsonl` on rollover, and tags every played track and USB handover with its `recording_offset_secs` within the active segment
