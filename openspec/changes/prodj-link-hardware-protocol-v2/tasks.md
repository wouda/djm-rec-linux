# Tasks

## 1. Hardware Packet Capture & Replay First (`crates/djm-prodj`, `crates/djm-cli`)

- [x] 1.1 Implement rootless `djm-box prodj capture` (UDP `50000`/`50001`/`50002` -> `.prodjcap`) and `djm-box prodj replay` CLI commands first
- [ ] 1.2 Capture real Pro DJ Link traffic from physical hardware (`DJM-V10` / `DJM-A9` / `CDJ-3000`) and verify every offset in `design.md` and `PROTOCOL_NOTES.md` against the capture

## 2. Config & Common Models (`crates/djm-common`)

- [x] 2.1 Add `[prodj]` config (`ProDjConfig`: `mode = "auto" | "passive_only" | "disabled"`, `interface = "auto" | "<ifname>"`) to `crates/djm-common/src/config.rs` with defaults and roundtrip tests
- [x] 2.2 Extend `ProDjDeckStatus` (`effective_bpm`) and `ProDjLogEntry` (`recording_offset_secs` on `TrackPlayed`, new `UsbHandover` variant) in `crates/djm-common/src/prodj.rs`

## 3. Real *dysentery* Wire Protocol & Virtual Player TX (`crates/djm-prodj`)

- [x] 3.1 Rewrite `crates/djm-prodj/src/protocol.rs` to verified Deep Symmetry `beat-link` / `.prodjcap` byte offsets (`0x0A` packet type, CDJ `0x28`/`0x29`/`0x2A` source/slot/type, `0x8D..0x8F` 24-bit pitch, `0x9F` master handoff, UDP `50001` beat `0x28` + mixer On-Air `0x03`, UDP `50002` mixer status `0x29` + media query/response `0x05`/`0x06`) and update `PROTOCOL_NOTES.md`
- [x] 3.2 Implement Ethernet interface auto-detection (IPv4, broadcast addr, MAC, excluding Wi-Fi/hotspot) and real UDP `50000`/`50001`/`50002` TX/RX in `daemon.rs` with 3-stage claim handshake and 0-packet silent release verification tests
- [x] 3.3 Support dual On-Air resolution in `tracker.rs` (mixer `0x03` primary + CDJ `0x89` bit `0x08` fallback, logging sustained >2s disagreement)

## 4. Dual-Path Metadata Resolution (`crates/djm-prodj`)

- [x] 4.1 Implement Pioneer `dbserver` TCP client (`crates/djm-prodj/src/dbserver.rs`: `TCP 12523` port-mapper -> dynamic query port typically `1051` + `0x2002`/`0x3000` metadata parser) and UDP `50002` media-info query (`0x05`/`0x06`) with mock TCP server unit tests
- [x] 4.2 Update `crates/djm-prodj/src/metadata.rs` with `Keys` table lookup, `dbserver` cache, and remove the hardcoded `/home/bram/.cargo/registry/...` test path (note: `rekordcrate 0.3.0` keeps `Artist`/`Key`/`Track` fields private)
- [x] 4.3 Implement Sun RPC / NFS fallback client (`crates/djm-prodj/src/nfs.rs`) for `export.pdb` and `DEVSETTING.DAT` when running in `passive_only` mode or when `dbserver` is unavailable

## 5. Complete Live Telemetry & `djm-daemon` Recording Sync (`crates/djm-prodj`, `crates/djm-common`)

- [x] 5.1 Wire `MetadataResolver` (`dbserver` + NFS cache), real wall-clock per-deck elapsed deltas, and all live deck fields (`title`, `artist`, `bpm`, `effective_bpm`, `pitch_percent`, `key`, `is_master`, `usb_slot`, `usb_media_name`, `duration_secs`, `active_media`) into `daemon.rs` and `tracker.rs`
- [x] 5.2 Subscribe `djm-prodj` to `djm-daemon`'s Unix socket to automatically open/rotate `<active_recording_stem>_prodj.jsonl`, attach `recording_offset_secs`, and emit `UsbHandover` events consumed by `djm-common::studio` boundary snapping
- [ ] 5.3 Replay the real hardware `.prodjcap` capture in automated regression tests and run `cargo test --workspace`
