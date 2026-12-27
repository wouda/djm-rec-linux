# Proposal

## Why

A code audit of `crates/djm-prodj` on `testing` revealed that while the state machine, B2B clusterer, Unix socket broadcaster, and Web/TUI/Flutter UI plumbing are in place, **`djm-prodj` cannot communicate with real Pioneer / AlphaTheta hardware yet**:
- `protocol.rs` uses synthetic packet offsets (`0x1E` for packet subtype, `0x04` for mixer status, `0x28..0x2B` for track ID) that do not match the real Pro DJ Link wire format documented in Deep Symmetry's *dysentery* specification — real DJM-V10, DJM-A9, DJM-900NXS2, CDJ-3000, and CDJ-2000NXS2 packets are silently dropped.
- Virtual player slot claim and keep-alive UDP transmissions are stubbed out (`daemon.rs`), and UDP port `50001` is never bound, so physical CDJs never send status packets (`UDP 50002`) to `djm-prodj`.
- Network metadata resolution is not implemented (`MetadataResolver` is instantiated immutably and never populated), leaving `djm-prodj` permanently in degraded mode, and `parse_export_pdb` parses `Debug` string output rather than `rekordcrate` struct fields.
- Live deck telemetry in `daemon.rs` hardcodes `title`, `artist`, `bpm`, `pitch_percent`, `key`, `is_master`, `usb_slot`, `duration_secs`, and `active_media` to `None`/`false`/empty.
- `djm-box-prodj.service` never subscribes to `djm-daemon`'s socket, so `<session>_prodj.jsonl` is never automatically opened or rotated in production.
- Elapsed play time uses a hardcoded `0.25s` delta per packet rather than real wall-clock deltas, and UDP sockets bind `0.0.0.0` without Ethernet interface / IP / MAC selection.

## What Changes

- **Real Deep Symmetry *dysentery* Wire Protocol (`crates/djm-prodj/src/protocol.rs`, `daemon.rs`)**:
  - Rewrite packet parsers and builders to exact Pro DJ Link byte layouts across `UDP 50000` (keep-alive `0x06`, 3-stage virtual CDJ claim `0x00`/`0x02`/`0x04`), `UDP 50001` (beat packets + DJM On-Air `0x03`), and `UDP 50002` (CDJ status `0x0A`, DJM mixer status `0x29`, media slot query/response `0x05`/`0x06`).
  - Implement actual UDP TX for virtual player claim & keep-alive packets bound to the detected Pro DJ Link Ethernet interface's real IPv4 address and MAC address, preserving the strict zero-contest / 0-packet silent release guarantee.
  - Add `[prodj]` configuration in `config.toml` (`mode = "auto" | "passive_only" | "disabled"`, `interface = "auto" | "<ifname>"`).
  - Add `djm-box prodj capture` and `djm-box prodj replay` CLI tools to capture raw timestamped Pro DJ Link UDP packets from real hardware without root/`tcpdump` and replay them deterministically in tests.
- **Real Network Metadata & USB Media Resolution (`crates/djm-prodj/src/dbserver.rs`, `nfs.rs`, `metadata.rs`)**:
  - Primary: Implement Pioneer `dbserver` client (`TCP 12523` port-mapper returning the dynamic query port, typically `1051`) + `UDP 50002` media-info query (`0x05`/`0x06`) to fetch Track Title, Artist, Album, Key, BPM, Duration, and USB media volume name/ID directly from CDJ-3000 (including Device Library Plus), CDJ-2000NXS2, and XDJ-1000MK2 in milliseconds.
  - Passive/fallback: Implement Sun RPC / NFSv2/v3 reader for `export.pdb` and `DEVSETTING.DAT` with clean `rekordcrate` struct-field parsing (replacing fragile `Debug` string scraping and removing hardcoded user registry paths in tests).
- **Live Telemetry Completeness & `djm-daemon` Recording Sync (`crates/djm-prodj`, `crates/djm-common`)**:
  - Populate all live `ProDjDeckStatus` fields (`track_title`, `track_artist`, `bpm`, `effective_bpm`, `pitch_percent`, `track_key`, `is_master`, `is_on_air`, `usb_slot`, `usb_media_id`, `usb_media_name`, `duration_secs`, `playhead_secs`) and `active_media`, using real wall-clock elapsed deltas per deck.
  - Auto-subscribe `djm-prodj` to `djm-daemon`'s Unix socket (`/run/user/<uid>/djm-box.sock`) to automatically open and rotate `<active_recording_stem>_prodj.jsonl` on every recording start and rollover, enriching each `TrackPlayed` and `UsbHandover` entry with `recording_offset_secs` for sub-second Post-Event Studio CUE/split alignment.

## Capabilities

### Modified Capabilities
- `prodj-link-telemetry` (replaces synthetic offsets and stubbed TX/metadata from archived `post-event-studio-and-prodj-link` baseline)

### New Capabilities
- `prodj-wire-protocol`: Exact Deep Symmetry *dysentery* Pro DJ Link UDP `50000`/`50001`/`50002` parsing and virtual-player TX, Ethernet interface auto-binding, `[prodj]` config, and `djm-box prodj capture`/`replay` hardware verification tooling.
- `prodj-metadata-and-session-sync`: Pioneer `dbserver` + UDP media-info primary metadata resolution with NFS `export.pdb` fallback, complete live deck telemetry, and automatic `djm-daemon` recording-file sync with `recording_offset_secs` + `UsbHandover` logging.

## Impact

- **Crates & config**: `crates/djm-prodj` (wire protocol rewrite, real TX, `dbserver` client, NFS fallback, clean `rekordcrate` parsing, `djm-daemon` socket subscriber, capture/replay), `crates/djm-common` (`[prodj]` config section, `effective_bpm`, `recording_offset_secs`, `UsbHandover` log variant), `crates/djm-cli` (`djm-box prodj capture | replay | status | devices`), `README.md` + `crates/djm-prodj/PROTOCOL_NOTES.md` (corrected byte offsets).
- **Hardware compatibility**: Tested and verifiable directly against physical DJM-V10, DJM-A9, DJM-900NXS2, CDJ-3000 (Device Library & Device Library Plus), and CDJ-2000NXS2.
