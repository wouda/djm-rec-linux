use crate::protocol::{
    has_valid_magic, parse_announce_packet, parse_cdj_status_packet, parse_media_response_packet,
    parse_mixer_on_air_packet, parse_mixer_status_packet, DEFAULT_ANNOUNCE_PORT, DEFAULT_BEAT_PORT,
    DEFAULT_STATUS_PORT,
};
use crate::state_machine::{ParticipationConfig, ParticipationStateMachine};
use crate::tracker::DeckTracker;
use anyhow::Result;
use chrono::{DateTime, FixedOffset, Utc};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturedFrame {
    pub ts_ms: u64,
    pub port: u16,
    pub src_ip: String,
    pub hex: String,
}

#[derive(Debug, Clone, Default)]
pub struct ReplaySummary {
    pub total_frames: usize,
    pub valid_magic_frames: usize,
    pub devices_discovered: Vec<String>,
    pub cdj_status_frames: usize,
    pub mixer_on_air_frames: usize,
    pub mixer_status_frames: usize,
    pub media_response_frames: usize,
    pub tracks_logged: Vec<String>,
    pub final_virtual_slot: Option<u8>,
}

pub fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{:02x}", b);
    }
    s
}

pub fn hex_to_bytes(hex: &str) -> Result<Vec<u8>> {
    let clean: String = hex.chars().filter(|c| !c.is_whitespace()).collect();
    if clean.len() % 2 != 0 {
        anyhow::bail!("Odd-length hex string");
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    for i in (0..clean.len()).step_by(2) {
        let byte = u8::from_str_radix(&clean[i..i + 2], 16)?;
        out.push(byte);
    }
    Ok(out)
}

/// Captures raw Pro DJ Link UDP frames on ports 50000, 50001, and 50002 without root/tcpdump.
pub async fn capture_prodj_packets(
    out_path: &Path,
    duration_secs: u64,
    bind_address: &str,
) -> Result<usize> {
    let sock_50000 = UdpSocket::bind(format!("{}:{}", bind_address, DEFAULT_ANNOUNCE_PORT)).await.ok();
    let sock_50001 = UdpSocket::bind(format!("{}:{}", bind_address, DEFAULT_BEAT_PORT)).await.ok();
    let sock_50002 = UdpSocket::bind(format!("{}:{}", bind_address, DEFAULT_STATUS_PORT)).await.ok();

    if sock_50000.is_none() && sock_50001.is_none() && sock_50002.is_none() {
        anyhow::bail!("Could not bind any Pro DJ Link UDP ports (50000/50001/50002)");
    }

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let file = File::create(out_path)?;
    let mut writer = BufWriter::new(file);
    let start = Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(duration_secs);
    let mut b0 = vec![0u8; 2048];
    let mut b1 = vec![0u8; 2048];
    let mut b2 = vec![0u8; 2048];
    let mut count = 0usize;

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let sleep = tokio::time::sleep_until(deadline);

        tokio::select! {
            _ = sleep => break,
            res = async {
                match &sock_50000 {
                    Some(s) => s.recv_from(&mut b0).await,
                    None => std::future::pending().await,
                }
            } => {
                if let Ok((n, src)) = res {
                    let frame = CapturedFrame {
                        ts_ms: start.elapsed().as_millis() as u64,
                        port: DEFAULT_ANNOUNCE_PORT,
                        src_ip: src.ip().to_string(),
                        hex: bytes_to_hex(&b0[..n]),
                    };
                    writeln!(writer, "{}", serde_json::to_string(&frame)?)?;
                    count += 1;
                }
            }
            res = async {
                match &sock_50001 {
                    Some(s) => s.recv_from(&mut b1).await,
                    None => std::future::pending().await,
                }
            } => {
                if let Ok((n, src)) = res {
                    let frame = CapturedFrame {
                        ts_ms: start.elapsed().as_millis() as u64,
                        port: DEFAULT_BEAT_PORT,
                        src_ip: src.ip().to_string(),
                        hex: bytes_to_hex(&b1[..n]),
                    };
                    writeln!(writer, "{}", serde_json::to_string(&frame)?)?;
                    count += 1;
                }
            }
            res = async {
                match &sock_50002 {
                    Some(s) => s.recv_from(&mut b2).await,
                    None => std::future::pending().await,
                }
            } => {
                if let Ok((n, src)) = res {
                    let frame = CapturedFrame {
                        ts_ms: start.elapsed().as_millis() as u64,
                        port: DEFAULT_STATUS_PORT,
                        src_ip: src.ip().to_string(),
                        hex: bytes_to_hex(&b2[..n]),
                    };
                    writeln!(writer, "{}", serde_json::to_string(&frame)?)?;
                    count += 1;
                }
            }
        }
    }

    writer.flush()?;
    Ok(count)
}

/// Deterministically replays a `.prodjcap` file through the protocol, state machine, and tracker pipeline.
pub fn replay_prodj_capture(path: &Path) -> Result<ReplaySummary> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);

    let mut summary = ReplaySummary::default();
    let mut sm = ParticipationStateMachine::new(ParticipationConfig::default());
    let mut tracker = DeckTracker::new();
    let mut last_ts_ms: Option<u64> = None;
    let base_dt: DateTime<FixedOffset> = Utc::now().into();

    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let frame: CapturedFrame = serde_json::from_str(trimmed)?;
        summary.total_frames += 1;

        let bytes = hex_to_bytes(&frame.hex)?;
        if !has_valid_magic(&bytes) {
            continue;
        }
        summary.valid_magic_frames += 1;

        let src_ip = frame
            .src_ip
            .parse::<IpAddr>()
            .ok()
            .and_then(|ip| match ip {
                IpAddr::V4(v4) => Some(v4),
                IpAddr::V6(_) => None,
            })
            .unwrap_or(Ipv4Addr::UNSPECIFIED);

        let delta_secs = match last_ts_ms {
            Some(prev) => ((frame.ts_ms.saturating_sub(prev)) as f32 / 1000.0).clamp(0.0, 2.0),
            None => 0.0,
        };
        last_ts_ms = Some(frame.ts_ms);
        let now_dt = base_dt + chrono::Duration::milliseconds(frame.ts_ms as i64);

        sm.on_packet_received(&bytes, src_ip, frame.ts_ms);
        let _ = sm.tick(frame.ts_ms);

        match frame.port {
            DEFAULT_ANNOUNCE_PORT => {
                if let Some(dev) = parse_announce_packet(&bytes, src_ip) {
                    let label = format!("{} (Player {} @ {})", dev.device_name, dev.player_number, dev.ip_address);
                    if !summary.devices_discovered.contains(&label) {
                        summary.devices_discovered.push(label);
                    }
                }
            }
            DEFAULT_BEAT_PORT => {
                if let Some(on_air) = parse_mixer_on_air_packet(&bytes) {
                    summary.mixer_on_air_frames += 1;
                    tracker.update_mixer_status(&on_air);
                }
            }
            DEFAULT_STATUS_PORT => {
                if let Some(mstat) = parse_mixer_status_packet(&bytes) {
                    summary.mixer_status_frames += 1;
                    if mstat.on_air_mask > 0 {
                        tracker.update_mixer_status(&mstat);
                    }
                }
                if let Some(cdj) = parse_cdj_status_packet(&bytes) {
                    summary.cdj_status_frames += 1;
                    if let Some(played) = tracker.update_deck_status(
                        &cdj,
                        None,
                        None,
                        None,
                        None,
                        cdj.bpm,
                        None,
                        None,
                        now_dt,
                        delta_secs.max(0.05),
                        Some(frame.ts_ms as f64 / 1000.0),
                    ) {
                        summary
                            .tracks_logged
                            .push(format!("P{}: {} - {}", played.player_number, played.artist, played.title));
                    }
                }
                if parse_media_response_packet(&bytes).is_some() {
                    summary.media_response_frames += 1;
                }
            }
            _ => {}
        }
    }

    summary.final_virtual_slot = sm.claimed_player_number();
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{build_keepalive_packet, PRO_DJ_LINK_MAGIC, STATUS_FLAG_ON_AIR, STATUS_FLAG_PLAY};

    #[test]
    fn test_replay_prodj_capture_end_to_end() {
        let tmp = std::env::temp_dir().join(format!("test_prodj_replay_{}.prodjcap", std::process::id()));
        let mut f = File::create(&tmp).unwrap();

        // 1. DJM-V10 announce
        let v10 = build_keepalive_packet("DJM-V10", 0x21, Ipv4Addr::new(169, 254, 1, 10), [0xAA; 6]);
        writeln!(
            f,
            "{}",
            serde_json::to_string(&CapturedFrame {
                ts_ms: 0,
                port: DEFAULT_ANNOUNCE_PORT,
                src_ip: "169.254.1.10".to_string(),
                hex: bytes_to_hex(&v10),
            })
            .unwrap()
        )
        .unwrap();

        // 2. Mixer On-Air Ch 1
        let mut on_air = vec![0u8; 0x35];
        on_air[0..10].copy_from_slice(&PRO_DJ_LINK_MAGIC);
        on_air[0x0A] = 0x03;
        on_air[0x21] = 0x21;
        on_air[0x24] = 0x01;
        writeln!(
            f,
            "{}",
            serde_json::to_string(&CapturedFrame {
                ts_ms: 100,
                port: DEFAULT_BEAT_PORT,
                src_ip: "169.254.1.10".to_string(),
                hex: bytes_to_hex(&on_air),
            })
            .unwrap()
        )
        .unwrap();

        // 3. CDJ-3000 playing track 42 for 22 seconds
        let mut cdj = vec![0u8; 0xCC];
        cdj[0..10].copy_from_slice(&PRO_DJ_LINK_MAGIC);
        cdj[0x0A] = 0x0A;
        cdj[0x21] = 1;
        cdj[0x28] = 1;
        cdj[0x29] = 3;
        cdj[0x2C..0x30].copy_from_slice(&42u32.to_be_bytes());
        cdj[0x7B] = 0x03;
        cdj[0x89] = STATUS_FLAG_ON_AIR | STATUS_FLAG_PLAY;
        cdj[0x92..0x94].copy_from_slice(&17400u16.to_be_bytes());

        for step in 1..=25 {
            writeln!(
                f,
                "{}",
                serde_json::to_string(&CapturedFrame {
                    ts_ms: step * 1000,
                    port: DEFAULT_STATUS_PORT,
                    src_ip: "169.254.1.11".to_string(),
                    hex: bytes_to_hex(&cdj),
                })
                .unwrap()
            )
            .unwrap();
        }
        drop(f);

        let summary = replay_prodj_capture(&tmp).expect("replay capture");
        assert_eq!(summary.devices_discovered.len(), 1);
        assert_eq!(summary.mixer_on_air_frames, 1);
        assert_eq!(summary.cdj_status_frames, 25);
        assert_eq!(summary.tracks_logged.len(), 1);
        let _ = std::fs::remove_file(&tmp);
    }
}
