use std::net::Ipv4Addr;

pub const PRO_DJ_LINK_MAGIC: [u8; 10] = [
    0x51, 0x73, 0x70, 0x74, 0x31, 0x57, 0x6d, 0x4a, 0x4f, 0x4c,
]; // "Qspt1WmJOL" (verified against Deep Symmetry beat-link VirtualCdj.java)

pub const DEFAULT_ANNOUNCE_PORT: u16 = 50000;
pub const DEFAULT_BEAT_PORT: u16 = 50001;
pub const DEFAULT_CLAIM_PORT: u16 = 50000;
pub const DEFAULT_STATUS_PORT: u16 = 50002;

/// CDJ status flags byte (0x89)
pub const STATUS_FLAG_ON_AIR: u8 = 0x08;
pub const STATUS_FLAG_SYNC: u8 = 0x10;
pub const STATUS_FLAG_MASTER: u8 = 0x20;
pub const STATUS_FLAG_PLAY: u8 = 0x40;

#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredDevice {
    pub device_name: String,
    pub player_number: u8,
    pub ip_address: Ipv4Addr,
    pub mac_address: [u8; 6],
    pub is_mixer: bool,
    pub packet_type: u8,
}

impl From<DiscoveredDevice> for djm_common::prodj::ProDjDevice {
    fn from(disc: DiscoveredDevice) -> Self {
        let model = disc.device_name.clone();
        Self {
            player_number: disc.player_number,
            device_name: disc.device_name,
            ip_address: disc.ip_address,
            mac_address: disc.mac_address,
            model,
            firmware: "unknown".to_string(),
            is_mixer: disc.is_mixer,
            last_seen_ms: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MixerStatus {
    pub player_number: u8,
    pub on_air_mask: u8, // bit 0 = ch1, bit 1 = ch2, ..., bit 5 = ch6
    pub bpm: Option<f32>,
    pub pitch_percent: Option<f32>,
    pub master_handoff: Option<u8>,
}

impl MixerStatus {
    pub fn is_channel_on_air(&self, channel_1_based: u8) -> bool {
        if (1..=8).contains(&channel_1_based) {
            (self.on_air_mask & (1 << (channel_1_based - 1))) != 0
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackSourceSlot {
    None = 0x00,
    Cd = 0x01,
    Sd = 0x02,
    Usb = 0x03,
    Rekordbox = 0x04,
}

impl TrackSourceSlot {
    pub fn from_byte(b: u8) -> Self {
        match b {
            0x01 => Self::Cd,
            0x02 => Self::Sd,
            0x03 => Self::Usb,
            0x04 => Self::Rekordbox,
            _ => Self::None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Cd => "cd",
            Self::Sd => "sd",
            Self::Usb => "usb",
            Self::Rekordbox => "rekordbox",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeckStatusUpdate {
    pub player_number: u8,
    pub track_source_player: u8,
    pub track_source_slot: TrackSourceSlot,
    pub track_type: u8,
    pub rekordbox_track_id: u32,
    pub is_playing: bool,
    pub is_cued: bool,
    pub is_on_air: bool,
    pub is_master: bool,
    pub is_synced: bool,
    pub bpm: Option<f32>,
    pub effective_bpm: Option<f32>,
    pub pitch_percent: f32,
    pub beat_number: Option<u32>,
    pub playhead_secs: Option<f32>,
    pub duration_secs: Option<f32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaSlotInfo {
    pub player_number: u8,
    pub slot: TrackSourceSlot,
    pub name: String,
    pub creation_date: String,
    pub track_count: u32,
    pub total_bytes: u64,
}

/// Verifies that a buffer begins with the 10-byte Pro DJ Link magic header
pub fn has_valid_magic(buf: &[u8]) -> bool {
    buf.len() >= 11 && buf[0..10] == PRO_DJ_LINK_MAGIC
}

/// Returns the Pro DJ Link packet type byte at offset 0x0A
pub fn packet_type(buf: &[u8]) -> Option<u8> {
    if has_valid_magic(buf) {
        Some(buf[0x0A])
    } else {
        None
    }
}

fn read_null_terminated_ascii(slice: &[u8]) -> String {
    let len = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..len]).trim().to_string()
}

fn read_utf16be_string(slice: &[u8]) -> String {
    let mut u16s = Vec::with_capacity(slice.len() / 2);
    for chunk in slice.chunks_exact(2) {
        let code = u16::from_be_bytes([chunk[0], chunk[1]]);
        if code == 0 {
            break;
        }
        u16s.push(code);
    }
    String::from_utf16_lossy(&u16s).trim().to_string()
}

/// Parses a keep-alive (0x06) or claim-stage (0x00/0x02/0x04) packet on UDP port 50000
/// Exact Deep Symmetry `beat-link` (`DeviceAnnouncement.java`) offsets:
/// - 0x0A: packet type (0x06 keep-alive, 0x00/0x02/0x04 claim stages)
/// - 0x0C..0x20: 20-byte null-padded ASCII device name
/// - 0x21: device category (0x01 CDJ/XDJ, 0x02 DJM mixer, 0x03 rekordbox)
/// - 0x24: player/device number
/// - 0x26..0x2C: 6-byte MAC address
/// - 0x2C..0x30: 4-byte IPv4 address
pub fn parse_announce_packet(buf: &[u8], src_ip: Ipv4Addr) -> Option<DiscoveredDevice> {
    if !has_valid_magic(buf) || buf.len() < 0x2C {
        return None;
    }

    let ptype = buf[0x0A];
    if ptype != 0x06 && ptype != 0x00 && ptype != 0x02 && ptype != 0x04 {
        return None;
    }

    let device_name = read_null_terminated_ascii(&buf[0x0C..0x20]);
    let category = buf[0x21];
    let player_number = buf[0x24];
    let is_mixer = category == 0x02
        || player_number == 0x21
        || player_number >= 0x10
        || device_name.to_uppercase().contains("DJM");

    let mut mac = [0u8; 6];
    if buf.len() >= 0x2C {
        mac.copy_from_slice(&buf[0x26..0x2C]);
    }

    let final_ip = if buf.len() >= 0x30 {
        let reported = Ipv4Addr::new(buf[0x2C], buf[0x2D], buf[0x2E], buf[0x2F]);
        if reported.is_unspecified() {
            src_ip
        } else {
            reported
        }
    } else {
        src_ip
    };

    Some(DiscoveredDevice {
        device_name,
        player_number,
        ip_address: final_ip,
        mac_address: mac,
        is_mixer,
        packet_type: ptype,
    })
}

/// Parses a DJM Channels On-Air packet received on UDP port 50001 (type 0x03 at 0x0A)
/// - 0x24..0x28: Channels 1..=4 On-Air (non-zero = On-Air)
/// - 0x2D..0x2F: Channels 5..=6 On-Air (DJM-V10 when len >= 0x35)
pub fn parse_mixer_on_air_packet(buf: &[u8]) -> Option<MixerStatus> {
    if !has_valid_magic(buf) || buf.len() < 0x28 {
        return None;
    }
    if buf[0x0A] != 0x03 {
        return None;
    }

    let player_number = buf[0x21];
    let mut on_air_mask = 0u8;
    for ch in 0..4 {
        if buf[0x24 + ch] != 0 {
            on_air_mask |= 1 << ch;
        }
    }
    if buf.len() >= 0x35 {
        if buf[0x2D] != 0 {
            on_air_mask |= 1 << 4; // Ch 5
        }
        if buf[0x2E] != 0 {
            on_air_mask |= 1 << 5; // Ch 6
        }
    }

    Some(MixerStatus {
        player_number,
        on_air_mask,
        bpm: None,
        pitch_percent: None,
        master_handoff: None,
    })
}

/// Parses a DJM Mixer Status packet received on UDP port 50002 (type 0x29 at 0x0A)
/// Exact `beat-link` (`MixerStatus.java`) offsets:
/// - 0x21: device number (0x21 = 33)
/// - 0x28..0x2C: 32-bit pitch
/// - 0x2E..0x30: 16-bit BPM * 100
/// - 0x36: master handoff (0xFF = none)
pub fn parse_mixer_status_packet(buf: &[u8]) -> Option<MixerStatus> {
    // Also accept 0x03 On-Air packets seamlessly if passed here
    if let Some(on_air) = parse_mixer_on_air_packet(buf) {
        return Some(on_air);
    }

    if !has_valid_magic(buf) || buf.len() < 0x38 {
        return None;
    }
    if buf[0x0A] != 0x29 {
        return None;
    }

    let player_number = buf[0x21];
    let raw_pitch = u32::from_be_bytes([buf[0x28], buf[0x29], buf[0x2A], buf[0x2B]]);
    let pitch_percent = if raw_pitch > 0 {
        Some(((raw_pitch as f32 / 1_048_576.0) - 1.0) * 100.0)
    } else {
        None
    };

    let raw_bpm = u16::from_be_bytes([buf[0x2E], buf[0x2F]]);
    let bpm = if raw_bpm != 0 && raw_bpm != 0xFFFF {
        Some(raw_bpm as f32 / 100.0)
    } else {
        None
    };

    let handoff = buf[0x36];
    let master_handoff = if handoff != 0xFF { Some(handoff) } else { None };

    Some(MixerStatus {
        player_number,
        on_air_mask: 0, // Mixer status 0x29 carries BPM/master, not channel On-Air mask
        bpm,
        pitch_percent,
        master_handoff,
    })
}

/// Parses a CDJ Status packet received on UDP port 50002 (type 0x0A at 0x0A)
/// Exact Deep Symmetry `beat-link` (`CdjStatus.java`) offsets:
/// - 0x21: player number (1..=6)
/// - 0x28: track source player
/// - 0x29: track source slot (0x01 CD, 0x02 SD, 0x03 USB, 0x04 rekordbox)
/// - 0x2A: track type (0x01 rekordbox analyzed, 0x02 unanalyzed)
/// - 0x2C..0x30: Rekordbox Track ID (u32 BE)
/// - 0x7B: play state (0x03 Playing, 0x04 Looping, 0x05 Paused, 0x06 Cued)
/// - 0x89: status flags (0x08 On-Air, 0x10 Sync, 0x20 Master, 0x40 Play)
/// - 0x8D..0x90: 24-bit pitch (0x100000 = 0.00%)
/// - 0x92..0x94: 16-bit BPM * 100 (0xFFFF = unknown)
/// - 0xA0..0xA4: beat number (u32 BE)
pub fn parse_cdj_status_packet(buf: &[u8]) -> Option<DeckStatusUpdate> {
    if !has_valid_magic(buf) || buf.len() < 0xA4 {
        return None;
    }
    if buf[0x0A] != 0x0A {
        return None;
    }

    let player_number = buf[0x21];
    let track_source_player = buf[0x28];
    let track_source_slot = TrackSourceSlot::from_byte(buf[0x29]);
    let track_type = buf[0x2A];
    let track_id = u32::from_be_bytes([buf[0x2C], buf[0x2D], buf[0x2E], buf[0x2F]]);

    let play_state = buf[0x7B];
    let flags = buf[0x89];
    let is_on_air = (flags & STATUS_FLAG_ON_AIR) != 0;
    let is_synced = (flags & STATUS_FLAG_SYNC) != 0;
    let is_master = (flags & STATUS_FLAG_MASTER) != 0;
    let is_playing = (flags & STATUS_FLAG_PLAY) != 0 || play_state == 0x03 || play_state == 0x04;
    let is_cued = play_state == 0x06 || play_state == 0x05;

    // 24-bit pitch at 0x8D..0x90 (0x100000 = 1048576 = 0.00%)
    let raw_pitch = ((buf[0x8D] as u32) << 16) | ((buf[0x8E] as u32) << 8) | (buf[0x8F] as u32);
    let pitch_percent = if raw_pitch > 0 {
        ((raw_pitch as f32 / 1_048_576.0) - 1.0) * 100.0
    } else {
        0.0
    };

    let raw_bpm = u16::from_be_bytes([buf[0x92], buf[0x93]]);
    let bpm = if raw_bpm != 0 && raw_bpm != 0xFFFF {
        Some(raw_bpm as f32 / 100.0)
    } else {
        None
    };
    let effective_bpm = bpm.map(|b| (b * (1.0 + pitch_percent / 100.0) * 100.0).round() / 100.0);

    let raw_beat = u32::from_be_bytes([buf[0xA0], buf[0xA1], buf[0xA2], buf[0xA3]]);
    let beat_number = if raw_beat > 0 && raw_beat != u32::MAX {
        Some(raw_beat)
    } else {
        None
    };

    Some(DeckStatusUpdate {
        player_number,
        track_source_player,
        track_source_slot,
        track_type,
        rekordbox_track_id: track_id,
        is_playing,
        is_cued,
        is_on_air,
        is_master,
        is_synced,
        bpm,
        effective_bpm,
        pitch_percent,
        beat_number,
        playhead_secs: None,
        duration_secs: None,
    })
}

/// Builds a 54-byte (0x36) keep-alive announcement packet (type 0x06) for UDP port 50000
pub fn build_keepalive_packet(
    device_name: &str,
    player_number: u8,
    ip: Ipv4Addr,
    mac: [u8; 6],
) -> Vec<u8> {
    let mut pkt = vec![0u8; 0x36];
    pkt[0x00..0x0A].copy_from_slice(&PRO_DJ_LINK_MAGIC);
    pkt[0x0A] = 0x06; // Keep-alive
    pkt[0x0B] = 0x00;

    let src_bytes = device_name.as_bytes();
    let copy_len = src_bytes.len().min(19);
    pkt[0x0C..0x0C + copy_len].copy_from_slice(&src_bytes[..copy_len]);

    pkt[0x20] = 0x01;
    pkt[0x21] = 0x01; // CDJ/virtual player category
    pkt[0x22] = 0x00;
    pkt[0x23] = 0x36; // Packet length
    pkt[0x24] = player_number;
    pkt[0x25] = 0x01;
    pkt[0x26..0x2C].copy_from_slice(&mac);
    pkt[0x2C..0x30].copy_from_slice(&ip.octets());
    pkt[0x30] = 0x01; // Peer count
    pkt[0x34] = 0x01;
    pkt
}

/// Builds a 3-stage virtual CDJ claim packet matching Deep Symmetry `VirtualCdj.java` layouts:
/// - Stage 1 (`0x00`, 44 bytes / `0x2C`): initial announce with MAC at `0x26..0x2C`
/// - Stage 2 (`0x02`, 50 bytes / `0x32`): IP at `0x24..0x28`, MAC at `0x28..0x2E`, player number at `0x2E`
/// - Stage 3 (`0x04`, 38 bytes / `0x26`): finalized player number at `0x24`
pub fn build_claim_stage_packet(
    stage: u8,
    device_name: &str,
    player_number: u8,
    ip: Ipv4Addr,
    mac: [u8; 6],
) -> Vec<u8> {
    let mut name_bytes = [0u8; 20];
    let src_bytes = device_name.as_bytes();
    let copy_len = src_bytes.len().min(19);
    name_bytes[..copy_len].copy_from_slice(&src_bytes[..copy_len]);

    match stage {
        0x00 => {
            let mut pkt = vec![0u8; 0x2C];
            pkt[0x00..0x0A].copy_from_slice(&PRO_DJ_LINK_MAGIC);
            pkt[0x0A] = 0x00;
            pkt[0x0C..0x20].copy_from_slice(&name_bytes);
            pkt[0x20] = 0x01;
            pkt[0x21] = 0x03;
            pkt[0x23] = 0x2C;
            pkt[0x24] = player_number;
            pkt[0x25] = 0x01;
            pkt[0x26..0x2C].copy_from_slice(&mac);
            pkt
        }
        0x02 => {
            let mut pkt = vec![0u8; 0x32];
            pkt[0x00..0x0A].copy_from_slice(&PRO_DJ_LINK_MAGIC);
            pkt[0x0A] = 0x02;
            pkt[0x0C..0x20].copy_from_slice(&name_bytes);
            pkt[0x20] = 0x01;
            pkt[0x21] = 0x03;
            pkt[0x23] = 0x32;
            pkt[0x24..0x28].copy_from_slice(&ip.octets());
            pkt[0x28..0x2E].copy_from_slice(&mac);
            pkt[0x2E] = player_number;
            pkt[0x30] = 0x01;
            pkt
        }
        0x04 => {
            let mut pkt = vec![0u8; 0x26];
            pkt[0x00..0x0A].copy_from_slice(&PRO_DJ_LINK_MAGIC);
            pkt[0x0A] = 0x04;
            pkt[0x0C..0x20].copy_from_slice(&name_bytes);
            pkt[0x20] = 0x01;
            pkt[0x21] = 0x03;
            pkt[0x23] = 0x26;
            pkt[0x24] = player_number;
            pkt
        }
        _ => build_keepalive_packet(device_name, player_number, ip, mac),
    }
}

/// Convenience helper for Stage 1 claim packet (0x00)
pub fn build_claim_packet(player_number: u8, mac: [u8; 6]) -> Vec<u8> {
    build_claim_stage_packet(0x00, "DJM-BOX", player_number, Ipv4Addr::UNSPECIFIED, mac)
}

/// Builds a Media Query packet (type 0x05) to send on UDP port 50002 to a CDJ
pub fn build_media_query_packet(
    our_player_number: u8,
    our_ip: Ipv4Addr,
    target_player: u8,
    slot: TrackSourceSlot,
) -> Vec<u8> {
    let mut pkt = vec![0u8; 0x34];
    pkt[0x00..0x0A].copy_from_slice(&PRO_DJ_LINK_MAGIC);
    pkt[0x0A] = 0x05; // Media query
    let name = b"DJM-BOX";
    pkt[0x0B..0x0B + name.len()].copy_from_slice(name);
    pkt[0x20] = 0x01;
    pkt[0x21] = our_player_number;
    pkt[0x22] = 0x00;
    pkt[0x23] = 0x10; // Payload len
    pkt[0x24..0x28].copy_from_slice(&our_ip.octets());
    pkt[0x2B] = target_player;
    pkt[0x2F] = slot as u8;
    pkt
}

/// Parses a Media Response packet (type 0x06) received on UDP port 50002
pub fn parse_media_response_packet(buf: &[u8]) -> Option<MediaSlotInfo> {
    if !has_valid_magic(buf) || buf.len() < 0xB8 {
        return None;
    }
    if buf[0x0A] != 0x06 {
        return None;
    }

    let player_number = buf[0x27];
    let slot = TrackSourceSlot::from_byte(buf[0x2B]);
    let name = read_utf16be_string(&buf[0x2C..0x6C]);
    let creation_date = read_utf16be_string(&buf[0x6C..0x84]);
    let track_count = u32::from_be_bytes([buf[0xA6], buf[0xA7], buf[0xA8], buf[0xA9]]);
    let total_bytes = u64::from_be_bytes([
        buf[0xB0], buf[0xB1], buf[0xB2], buf[0xB3], buf[0xB4], buf[0xB5], buf[0xB6], buf[0xB7],
    ]);

    Some(MediaSlotInfo {
        player_number,
        slot,
        name: if name.is_empty() {
            format!("Player{}_{}", player_number, slot.as_str().to_uppercase())
        } else {
            name
        },
        creation_date,
        track_count,
        total_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_real_hardware_djm_a9_announce_packet() {
        // Deep Symmetry beat-link DeviceAnnouncement (0x36 bytes)
        let mut raw = vec![0u8; 0x36];
        raw[0x00..0x0A].copy_from_slice(&PRO_DJ_LINK_MAGIC);
        raw[0x0A] = 0x06; // Keep-alive
        raw[0x0C..0x12].copy_from_slice(b"DJM-A9");
        raw[0x21] = 0x02; // Mixer category
        raw[0x24] = 0x21; // Mixer number 33
        raw[0x26..0x2C].copy_from_slice(&[0x74, 0x5E, 0x1C, 0xAA, 0xBB, 0xCC]);
        raw[0x2C..0x30].copy_from_slice(&[192, 168, 85, 17]);

        let dev = parse_announce_packet(&raw, Ipv4Addr::new(127, 0, 0, 1)).expect("parse announce");
        assert_eq!(dev.device_name, "DJM-A9");
        assert_eq!(dev.player_number, 0x21);
        assert_eq!(dev.ip_address, Ipv4Addr::new(192, 168, 85, 17));
        assert_eq!(dev.mac_address, [0x74, 0x5E, 0x1C, 0xAA, 0xBB, 0xCC]);
        assert!(dev.is_mixer);
    }

    #[test]
    fn test_parse_real_hardware_mixer_on_air_v10_6ch() {
        // UDP 50001 On-Air packet (type 0x03 at 0x0A), DJM-V10 with Ch 2, 3, and 6 On-Air
        let mut raw = vec![0u8; 0x35];
        raw[0x00..0x0A].copy_from_slice(&PRO_DJ_LINK_MAGIC);
        raw[0x0A] = 0x03; // Channels On-Air
        raw[0x21] = 0x21; // Mixer
        raw[0x25] = 0x01; // Ch 2
        raw[0x26] = 0x01; // Ch 3
        raw[0x2E] = 0x01; // Ch 6

        let status = parse_mixer_on_air_packet(&raw).expect("parse mixer on-air");
        assert!(!status.is_channel_on_air(1));
        assert!(status.is_channel_on_air(2));
        assert!(status.is_channel_on_air(3));
        assert!(!status.is_channel_on_air(4));
        assert!(!status.is_channel_on_air(5));
        assert!(status.is_channel_on_air(6));
    }

    #[test]
    fn test_parse_real_hardware_cdj_3000_status() {
        // Exact Deep Symmetry beat-link CdjStatus offsets
        let mut raw = vec![0u8; 0xCC];
        raw[0x00..0x0A].copy_from_slice(&PRO_DJ_LINK_MAGIC);
        raw[0x0A] = 0x0A; // CDJ status
        raw[0x0B..0x13].copy_from_slice(b"CDJ-3000");
        raw[0x21] = 0x02; // Player 2
        raw[0x28] = 0x01; // Track loaded from Player 1
        raw[0x29] = 0x03; // USB slot
        raw[0x2A] = 0x01; // Rekordbox analyzed
        raw[0x2C..0x30].copy_from_slice(&1001u32.to_be_bytes());
        raw[0x7B] = 0x03; // Playing
        raw[0x89] = STATUS_FLAG_ON_AIR | STATUS_FLAG_MASTER | STATUS_FLAG_PLAY;
        // +4.0% pitch: 1.04 * 1048576 = 1090519 = 0x10A3D7
        raw[0x8D..0x90].copy_from_slice(&[0x10, 0xA3, 0xD7]);
        // 170.00 BPM -> 17000
        raw[0x92..0x94].copy_from_slice(&17000u16.to_be_bytes());
        raw[0xA0..0xA4].copy_from_slice(&64u32.to_be_bytes());

        let status = parse_cdj_status_packet(&raw).expect("parse CDJ status");
        assert_eq!(status.player_number, 2);
        assert_eq!(status.track_source_player, 1);
        assert_eq!(status.track_source_slot, TrackSourceSlot::Usb);
        assert_eq!(status.rekordbox_track_id, 1001);
        assert!(status.is_playing);
        assert!(status.is_on_air);
        assert!(status.is_master);
        assert_eq!(status.bpm, Some(170.0));
        assert!((status.pitch_percent - 4.0).abs() < 0.05);
        assert!((status.effective_bpm.unwrap() - 176.8).abs() < 0.1);
        assert_eq!(status.beat_number, Some(64));
    }

    #[test]
    fn test_build_keepalive_packet_roundtrip() {
        let mac = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
        let ip = Ipv4Addr::new(192, 168, 85, 99);
        let pkt = build_keepalive_packet("DJM-BOX", 6, ip, mac);
        assert_eq!(pkt.len(), 0x36);

        let parsed = parse_announce_packet(&pkt, ip).expect("parse self keepalive");
        assert_eq!(parsed.device_name, "DJM-BOX");
        assert_eq!(parsed.player_number, 6);
        assert_eq!(parsed.ip_address, ip);
        assert_eq!(parsed.mac_address, mac);
    }

    #[test]
    fn test_parse_media_response_packet() {
        let mut raw = vec![0u8; 0xC0];
        raw[0x00..0x0A].copy_from_slice(&PRO_DJ_LINK_MAGIC);
        raw[0x0A] = 0x06;
        raw[0x27] = 1; // Player 1
        raw[0x2B] = TrackSourceSlot::Usb as u8;
        // UTF-16BE "CRATER_USB"
        let name: Vec<u8> = "CRATER_USB"
            .encode_utf16()
            .flat_map(|c| c.to_be_bytes())
            .collect();
        raw[0x2C..0x2C + name.len()].copy_from_slice(&name);
        raw[0xA6..0xAA].copy_from_slice(&420u32.to_be_bytes());
        raw[0xB0..0xB8].copy_from_slice(&(64_000_000_000u64).to_be_bytes());

        let info = parse_media_response_packet(&raw).expect("parse media response");
        assert_eq!(info.player_number, 1);
        assert_eq!(info.slot, TrackSourceSlot::Usb);
        assert_eq!(info.name, "CRATER_USB");
        assert_eq!(info.track_count, 420);
        assert_eq!(info.total_bytes, 64_000_000_000);
    }
}
