# Pro DJ Link Wire Protocol Specification

## Requirements

### Requirement: Deep Symmetry *dysentery*-Compliant Packet Parsing
`djm-prodj` MUST parse real Pioneer/AlphaTheta Pro DJ Link packets using exact *dysentery* byte offsets across UDP ports `50000` (keep-alive `0x06`, claim stages `0x00`/`0x02`/`0x04`), `50001` (beat `0x28`, mixer On-Air `0x03`), and `50002` (CDJ status `0x0A`, mixer status `0x29`, media response `0x06`).

#### Scenario: Parsing a real CDJ-3000 status packet on UDP 50002
- **WHEN** a real CDJ-3000 status packet (`0x0A` at byte `0x0A`, length >= 204 bytes) is received
- **THEN** `parse_cdj_status_packet` extracts player number (`0x21`), track source player (`0x28`), track source slot (`0x29`), track type (`0x2A`), Rekordbox Track ID (`0x2C..0x2F`), play state (`0x7B`), status flags (`0x89`: On-Air, Master, Play, Sync), pitch (`0x8D..0x8F` 24-bit), BPM (`0x92..0x93`), and master handoff (`0x9F`)

#### Scenario: Dual On-Air source resolution (Mixer `0x03` and CDJ `0x89` bit `0x08`)
- **WHEN** a mixer On-Air packet (`0x03` at byte `0x0A`) arrives on UDP `50001` OR a CDJ status packet sets bit `0x08` in `0x89`
- **THEN** `djm-prodj` updates the channel's On-Air state (preferring mixer `0x03` when present, falling back to CDJ `0x89` bit `0x08`, and logging a warning if both sources disagree for > 2 seconds)

### Requirement: Real Virtual Player TX Bound to Ethernet Interface with Zero-Contest Guarantee
When `[prodj].mode = "auto"` and the participation state machine approves claiming a free slot, `djm-prodj` MUST transmit the 3-stage claim handshake and 1500 ms keep-alives on UDP `50000` using the selected Ethernet interface's real IPv4 address and MAC address, and MUST immediately cease all transmissions (0 further packets) upon seeing any new device or conflicting claim.

#### Scenario: Dual-homed laptop (Ethernet booth link + Wi-Fi hotspot)
- **WHEN** `[prodj].interface = "auto"` and Pro DJ Link peers are detected on the Ethernet subnet (`169.254.x.x` or `192.168.x.x`) while Wi-Fi is running `DJM-Box-Booth` (`10.42.0.1`)
- **THEN** `djm-prodj` binds TX broadcasts strictly to the Ethernet interface's IPv4, broadcast address, and MAC address, never transmitting on Wi-Fi

#### Scenario: Passive-only mode configured
- **WHEN** `[prodj].mode = "passive_only"`
- **THEN** `djm-prodj` transmits zero UDP packets on port `50000` and relies on passive listening + NFS fallback

### Requirement: Hardware Packet Capture and Replay Tooling
`djm-box prodj capture` and `djm-box prodj replay` MUST allow recording and replaying raw Pro DJ Link UDP `50000`/`50001`/`50002` frames without root privileges for real-hardware verification and regression testing.

#### Scenario: Replaying a captured DJM-V10 / CDJ-3000 session
- **WHEN** `djm-box prodj replay <file.prodjcap>` runs on a hardware capture
- **THEN** it decodes and prints discovered devices, On-Air transitions, track IDs, BPM/pitch, and state machine transitions without requiring live hardware
