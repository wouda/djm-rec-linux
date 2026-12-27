# Design: Pro DJ Link Real-Hardware Protocol v2

## 1. Exact Pro DJ Link Wire Offsets (Deep Symmetry *dysentery* / `beat-link` Reference)

> **Hardware verification gate**: Offsets below are cross-checked against Deep Symmetry's `beat-link` source (`DeviceAnnouncement.java`, `CdjStatus.java`, `MixerStatus.java`), and **MUST be verified against a real `.prodjcap` capture from physical hardware (DJM-V10 / DJM-A9 / CDJ-3000) captured in Task 1 before finalizing parsers.**

All Pro DJ Link UDP packets begin with the 10-byte magic header `Qspt1WmJOL` (`0x51 0x73 0x70 0x74 0x31 0x57 0x6d 0x4a 0x4f 0x4c`, offsets `0x00..0x09`), followed immediately by the **packet type byte at `0x0A`**:

### UDP Port 50000 — Discovery, Keep-Alive & Virtual Player Claim
- **Keep-Alive (`0x0A == 0x06`, length `0x36` / 54 bytes)**:
  - `0x0B`: `0x00`
  - `0x0C..0x1F` (20 bytes): Null-padded ASCII device name (`"CDJ-3000"`, `"DJM-V10"`, `"DJM-A9"`, `"DJM-900NXS2"`)
  - `0x21`: Device category/version flag (`0x01` = CDJ/XDJ, `0x02` = DJM mixer, `0x03` = rekordbox)
  - `0x24`: Player / device number (`1..=6` for CDJs, `0x21` / `33` for mixers)
  - `0x26..0x2B` (6 bytes): Source MAC address
  - `0x2C..0x2F` (4 bytes): Source IPv4 address
  - `0x30`: Peer count
- **3-Stage Initial Claim Handshake** (only sent when `mode == "auto"` and state machine approves claiming a free slot):
  - Stage 1 (`0x0A == 0x00`, 3× @ 300 ms): Initial announcement with device name + MAC.
  - Stage 2 (`0x0A == 0x02`, 3× @ 300 ms): Proposes player number + IP + MAC.
  - Stage 3 (`0x0A == 0x04`, 3× @ 300 ms): Finalizes player number claim.
  - Steady state (`0x0A == 0x06`, every 1500 ms): Standard keep-alive announcement.
  - **Zero-Contest Invariant**: Receiving ANY `0x00`/`0x02`/`0x04` claim packet from another MAC or ANY unknown device packet immediately cancels all pending TX timers and drops back to `Passive` with **0 further packets transmitted**.

### UDP Port 50001 — Beat & Mixer On-Air Tally
- **Mixer Channels On-Air (`0x0A == 0x03`, length `>= 0x2D`)**:
  - `0x24..0x27`: Channels 1–4 On-Air (`0x01` = On-Air, `0x00` = Off-Air)
  - `0x2D..0x2E` (6-channel mixers like DJM-V10 when length `>= 0x35`): Channels 5–6 On-Air
- **CDJ Beat Packet (`0x0A == 0x28`, length `0x60`)**:
  - `0x21`: Player number
  - `0x54..0x57`: Pitch (`0x00100000` = 0.00%)
  - `0x5A..0x5B`: Track BPM × 100 (big-endian `u16`)
  - `0x5C`: Beat within bar (`1..=4`)

### UDP Port 50002 — CDJ Status, Mixer Status & Media Slot Query
- **CDJ Status (`0x0A == 0x0A`, length `>= 0xCC` / 204+ bytes; CDJ-3000 up to `0x1D0`+)**:
  - `0x21`: Player number (`1..=6`)
  - `0x22..0x23`: Payload length (`reported_size = payload_length + 0x24`)
  - `0x28`: Track source player number (`1..=6` — which deck holds the loaded USB/SD)
  - `0x29`: Track source slot (`0x00`=none, `0x01`=CD, `0x02`=SD, `0x03`=USB, `0x04`=rekordbox)
  - `0x2A`: Track type (`0x01`=rekordbox analyzed, `0x02`=unanalyzed, `0x05`=CD)
  - `0x2C..0x2F`: Rekordbox Track ID (`u32` big-endian)
  - `0x7B`: Play state (`0x03`=Playing, `0x04`=Looping, `0x05`=Paused, `0x06`=Cued, `0x09`=Seeking)
  - `0x89`: Status flags bitmask (`0x08`=On-Air, `0x10`=Sync, `0x20`=Master, `0x40`=Play)
  - `0x8D..0x8F`: Pitch (`u24` big-endian; `0x100000` = 0.00%, `((raw / 1048576.0) - 1.0) * 100.0`)
  - `0x92..0x93`: Track BPM × 100 (`u16` big-endian; `0xFFFF` = unknown); `effective_bpm = bpm * (1.0 + pitch_percent / 100.0)`
  - `0x9F`: Master handoff / state (`0xFF` = none)
  - `0xA0..0xA3`: Beat number (for approximate playhead calculation alongside beat grid/BPM)
- **Dual On-Air Resolution**:
  - Both mixer `UDP 50001` On-Air packets (`0x03`) and CDJ status flags (`0x89` bit `0x08`) report channel On-Air state.
  - `DeckTracker` accepts both sources: prefers mixer `0x03` when recently received, falls back to CDJ `0x89` bit `0x08` when mixer packets are absent, and logs a diagnostic warning if the two sources disagree for > 2 seconds.
- **DJM Mixer Status (`0x0A == 0x29`, length `>= 0x38`)**:
  - `0x21`: Mixer device number (`0x21` = 33)
  - `0x27`: Mixer status flags (master/BPM sync)
  - `0x28..0x2B`: Pitch; `0x2E..0x2F`: Master BPM × 100
- **Media Query (`0x0A == 0x05` request / `0x0A == 0x06` response on UDP 50002)**:
  - Queries a player's USB (`0x03`) or SD (`0x02`) slot to retrieve the **USB volume name**, creation date, track count, and byte size — giving stable `usb_media_id` and human-readable `usb_media_name` even before querying individual tracks!

## 2. Ethernet Interface Selection & `[prodj]` Configuration

```toml
[prodj]
mode = "auto"          # "auto" | "passive_only" | "disabled"
interface = "auto"     # "auto" (selects Ethernet interface seeing Pro DJ Link peers) | "enp3s0"
```

- When `interface = "auto"`:
  1. Listens passively on `0.0.0.0:50000/50001/50002` to discover the first Pro DJ Link peer IP (e.g. `169.254.x.x` or `192.168.85.x`).
  2. Matches that peer subnet against local non-loopback, non-hotspot, wired Ethernet interfaces (via `getifaddrs` / `/sys/class/net/<if>/address`) to extract the exact local IPv4, subnet broadcast address, and 6-byte hardware MAC address.
  3. Sends virtual-player claim/keep-alive broadcasts and media queries ONLY out that interface/broadcast address — never leaking packets onto venue Wi-Fi or the `DJM-Box-Booth` hotspot.

## 3. Dual-Path Metadata Resolution (`dbserver` Primary + NFS Fallback)

1. **Primary — Pioneer `dbserver` client (`crates/djm-prodj/src/dbserver.rs`)**:
   - Connects to source player's **TCP port `12523`** (port-mapper), sends the `0x0f "RemoteDBServer\0"` query, and reads the 2-byte big-endian dynamic DB query port (typically **`1051`**).
   - Connects to that returned DB query port, sends setup greeting (`0x0000` with our virtual player number), and executes:
     - `0x2002` (Metadata query for `source_slot` + `rekordbox_track_id`) -> `0x3000` render items -> parses Title (`0x0004`), Artist (`0x0007`), Album (`0x0002`), Key (`0x000F`), BPM (`0x000D`), Duration (`0x000B`), Artwork ID.
   - Caches resolved tracks in an in-memory map keyed by `(source_player, source_slot, media_id, rekordbox_track_id)` so each loaded track is queried only once.
   - Works seamlessly on CDJ-3000 (including Rekordbox 6/7 **Device Library Plus** sticks where `export.pdb` may be absent!), CDJ-2000NXS2, and XDJ-1000MK2.
2. **Fallback — Sun RPC / NFS `export.pdb` + `DEVSETTING.DAT` (`crates/djm-prodj/src/nfs.rs`)**:
   - Used when running in `passive_only` mode (no virtual player number) or if `dbserver` refuses/times out.
   - Uses minimal pure-Rust Sun RPC / MOUNT / NFSv2-v3 calls over UDP/TCP (`111` / `2049`) to read `/PIONEER/rekordbox/export.pdb` and `/PIONEER/DEVSETTING.DAT`.
   - Parses `export.pdb` using `rekordcrate::pdb` typed struct fields directly (`Artist.name.into_string()`, `Track.title.into_string()`, `Track.artist_id`, `Track.key_id` -> `Keys` table lookup, `Track.tempo`, `Track.duration`) — eliminating the fragile `Debug` string scraping in `metadata.rs`.
3. **Graceful Degraded Mode**:
   - If both `dbserver` and NFS are unavailable, marks deck `degraded: true` while still logging On-Air durations, BPM, pitch, track ID, and USB slot/media changes.

## 4. `djm-daemon` Session Sync & Real Elapsed Timing

- `djm-prodj` maintains a resilient background reader connected to `djm-daemon`'s Unix socket (`/run/user/<uid>/djm-box.sock`), reconnecting automatically if `djm-daemon` restarts.
- Whenever `djm-daemon` telemetry reports `state == Recording` with `active_filename = Some(fname)`:
  - Computes `<output_dir>/<stem>_prodj.jsonl` (matching the exact segment filename, e.g. `AlphaTheta_DJM-A9_2026-10-30_23-00-02_pt06_prodj.jsonl`).
  - Automatically rotates the JSONL log whenever `active_filename` changes on a 3-hour rollover or manual split.
  - Captures `recording_offset_secs = telemetry.active_file_duration_secs` (interpolated with sub-second local monotonic offset) and attaches it to every `TrackPlayed` and `UsbHandover` log entry.
- `DeckTracker` stores `last_update_instant: Option<Instant>` per deck and computes true elapsed `delta_secs` (clamped to `[0.0, 2.0]` to handle packet gaps cleanly) instead of hardcoded `0.25s`.
- Emits a `UsbHandover` entry whenever the dominant On-Air `usb_media_id` changes from one USB stick to another (and stays On-Air for >= 10 s), giving Post-Event Studio sub-second DJ changeover snapping.

## 5. Hardware Capture & Replay Tooling (`djm-box prodj capture | replay`)

- `djm-box prodj capture --out booth.prodjcap [--duration 60]` binds UDP `50000`, `50001`, `50002` passively and writes newline-delimited JSON frames (`{ ts_ms, port, src_ip, hex }`) — zero root privileges or `tcpdump` required.
- `djm-box prodj replay booth.prodjcap` feeds captured frames through the exact `protocol.rs` + `state_machine.rs` + `tracker.rs` pipeline and prints discovered devices, On-Air transitions, BPM/pitch, and track events — double-serving as both field diagnostics and automated regression tests.
