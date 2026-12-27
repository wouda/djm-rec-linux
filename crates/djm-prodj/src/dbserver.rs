use crate::metadata::ResolvedTrackMetadata;
use crate::protocol::TrackSourceSlot;
use anyhow::{anyhow, Result};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Pioneer Pro DJ Link DBServer port-mapper port (returns dynamic query port, typically 1051)
pub const DBSERVER_PORT_MAPPER: u16 = 12523;

const DBSERVER_MAGIC: [u8; 5] = [0x11, 0x87, 0x23, 0x49, 0xAE];

/// Queries TCP port 12523 on a CDJ with `"RemoteDBServer\0"` to discover the active DB query port (typically 1051).
pub async fn query_dbserver_port(ip: Ipv4Addr, timeout: Duration) -> Result<u16> {
    query_dbserver_port_at(SocketAddr::from((ip, DBSERVER_PORT_MAPPER)), timeout).await
}

pub async fn query_dbserver_port_at(addr: SocketAddr, timeout: Duration) -> Result<u16> {
    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(addr)).await??;
    // Length-prefixed ASCII query: 4-byte length (0x0f) + "RemoteDBServer\0"
    let mut query = Vec::with_capacity(19);
    query.extend_from_slice(&15u32.to_be_bytes());
    query.extend_from_slice(b"RemoteDBServer\0");

    tokio::time::timeout(timeout, stream.write_all(&query)).await??;

    let mut resp = [0u8; 2];
    tokio::time::timeout(timeout, stream.read_exact(&mut resp)).await??;
    let port = u16::from_be_bytes(resp);
    if port == 0 {
        return Err(anyhow!("CDJ RemoteDBServer returned port 0"));
    }
    Ok(port)
}

fn encode_u32_field(val: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(5);
    v.push(0x11); // 4-byte integer tag
    v.extend_from_slice(&val.to_be_bytes());
    v
}

/// Builds a minimal Pioneer dbserver message frame
fn build_dbserver_message(tx_id: u32, msg_type: u16, args: &[u32]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&DBSERVER_MAGIC);
    out.extend_from_slice(&encode_u32_field(tx_id));
    // Message type (0x10 = 2-byte int)
    out.push(0x10);
    out.extend_from_slice(&msg_type.to_be_bytes());
    // Arg count (0x0F = 1-byte int)
    out.push(0x0F);
    out.push(args.len() as u8);
    // Arg type tag list (0x14 = binary blob of length 12, padded with 0x06 for u32 args)
    out.push(0x14);
    out.extend_from_slice(&12u32.to_be_bytes());
    let mut tag_blob = [0u8; 12];
    for (i, _) in args.iter().enumerate().take(12) {
        tag_blob[i] = 0x06;
    }
    out.extend_from_slice(&tag_blob);
    for &arg in args {
        out.extend_from_slice(&encode_u32_field(arg));
    }
    out
}

/// Parses UTF-16BE string items from a dbserver render response (0x4101 item frames)
pub fn parse_dbserver_metadata_items(
    rekordbox_id: u32,
    items: &[(u32, String, u32)],
) -> Option<ResolvedTrackMetadata> {
    let mut title = None;
    let mut artist = None;
    let mut key = None;
    let mut bpm = None;
    let mut duration_secs = None;

    for (item_type, text, num_val) in items {
        match *item_type {
            0x0004 => {
                if !text.is_empty() {
                    title = Some(text.clone());
                }
            }
            0x0007 => {
                if !text.is_empty() {
                    artist = Some(text.clone());
                }
            }
            0x000F => {
                if !text.is_empty() {
                    key = Some(text.clone());
                }
            }
            0x000D => {
                if *num_val > 0 {
                    bpm = Some(*num_val as f32 / 100.0);
                }
            }
            0x000B => {
                if *num_val > 0 {
                    duration_secs = Some(*num_val);
                }
            }
            _ => {}
        }
    }

    title.map(|t| ResolvedTrackMetadata {
        rekordbox_id,
        title: t,
        artist: artist.unwrap_or_else(|| "Unknown Artist".to_string()),
        bpm,
        key,
        duration_secs,
    })
}

/// Reads a single dbserver response frame and extracts (item_type, text, numeric_value) tuples if present.
fn extract_items_from_stream_bytes(buf: &[u8]) -> Vec<(u32, String, u32)> {
    let mut items = Vec::new();
    let mut idx = 0;
    while idx + 5 <= buf.len() {
        if buf[idx..idx + 5] == DBSERVER_MAGIC {
            // Simple TLV scan within this frame for 0x4101 menu items:
            // [magic 5][tx 5][type 3 (0x10 0x41 0x01)]...
            if idx + 13 <= buf.len()
                && buf[idx + 10] == 0x10
                && buf[idx + 11] == 0x41
                && buf[idx + 12] == 0x01
            {
                // Scan forward for 0x26 UTF-16BE string and 0x11 u32 fields
                let next_magic = buf[idx + 5..]
                    .windows(5)
                    .position(|w| w == DBSERVER_MAGIC)
                    .map(|p| idx + 5 + p)
                    .unwrap_or(buf.len());
                let frame = &buf[idx + 13..next_magic];
                let mut u32_vals = Vec::new();
                let mut str_val = String::new();
                let mut j = 0;
                while j < frame.len() {
                    match frame[j] {
                        0x11 if j + 5 <= frame.len() => {
                            let v = u32::from_be_bytes([
                                frame[j + 1],
                                frame[j + 2],
                                frame[j + 3],
                                frame[j + 4],
                            ]);
                            u32_vals.push(v);
                            j += 5;
                        }
                        0x26 if j + 5 <= frame.len() => {
                            let char_count = u32::from_be_bytes([
                                frame[j + 1],
                                frame[j + 2],
                                frame[j + 3],
                                frame[j + 4],
                            ]) as usize;
                            let byte_len = char_count.saturating_mul(2);
                            if j + 5 + byte_len <= frame.len() {
                                let mut u16s = Vec::with_capacity(char_count);
                                for ch in frame[j + 5..j + 5 + byte_len].chunks_exact(2) {
                                    let code = u16::from_be_bytes([ch[0], ch[1]]);
                                    if code == 0 {
                                        break;
                                    }
                                    u16s.push(code);
                                }
                                if str_val.is_empty() {
                                    str_val = String::from_utf16_lossy(&u16s).trim().to_string();
                                }
                                j += 5 + byte_len;
                            } else {
                                break;
                            }
                        }
                        _ => j += 1,
                    }
                }
                if let Some(&item_type) = u32_vals.get(6).or_else(|| u32_vals.first()) {
                    let num_val = u32_vals.get(1).copied().unwrap_or(0);
                    items.push((item_type, str_val, num_val));
                }
                idx = next_magic;
                continue;
            }
        }
        idx += 1;
    }
    items
}

/// Fetches track metadata from a CDJ's Pioneer dbserver (port-mapper 12523 -> dynamic port, typically 1051).
pub async fn fetch_track_metadata_from_dbserver(
    ip: Ipv4Addr,
    our_player_number: u8,
    slot: TrackSourceSlot,
    track_type: u8,
    rekordbox_id: u32,
    timeout: Duration,
) -> Result<ResolvedTrackMetadata> {
    let db_port = query_dbserver_port(ip, timeout).await?;
    fetch_track_metadata_at(
        SocketAddr::from((ip, db_port)),
        our_player_number,
        slot,
        track_type,
        rekordbox_id,
        timeout,
    )
    .await
}

pub async fn fetch_track_metadata_at(
    addr: SocketAddr,
    our_player_number: u8,
    slot: TrackSourceSlot,
    track_type: u8,
    rekordbox_id: u32,
    timeout: Duration,
) -> Result<ResolvedTrackMetadata> {
    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(addr)).await??;

    // 1. Greeting (0x11 0x00 0x00 0x00 0x01) + setup context (0x0000 with player number)
    let greeting = encode_u32_field(1);
    tokio::time::timeout(timeout, stream.write_all(&greeting)).await??;
    let mut ack = [0u8; 5];
    let _ = tokio::time::timeout(timeout, stream.read_exact(&mut ack)).await;

    let setup = build_dbserver_message(0xFFFF_FFFE, 0x0000, &[our_player_number as u32]);
    tokio::time::timeout(timeout, stream.write_all(&setup)).await??;
    let mut scratch = vec![0u8; 256];
    let _ = tokio::time::timeout(Duration::from_millis(200), stream.read(&mut scratch)).await;

    // 2. Request metadata (0x2002) for (our_player << 24 | 0x01 << 16 | slot << 8 | track_type) + rekordbox_id
    let dmst = ((our_player_number as u32) << 24)
        | (0x01u32 << 16)
        | ((slot as u32) << 8)
        | (track_type as u32);
    let req = build_dbserver_message(1, 0x2002, &[dmst, rekordbox_id]);
    tokio::time::timeout(timeout, stream.write_all(&req)).await??;
    let _ = tokio::time::timeout(Duration::from_millis(250), stream.read(&mut scratch)).await;

    // 3. Render items (0x3000)
    let render = build_dbserver_message(2, 0x3000, &[dmst, 0, 16, 0, 16, 0]);
    tokio::time::timeout(timeout, stream.write_all(&render)).await??;

    let mut resp_buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining.min(Duration::from_millis(200)), stream.read(&mut chunk)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => resp_buf.extend_from_slice(&chunk[..n]),
            _ => break,
        }
    }

    let items = extract_items_from_stream_bytes(&resp_buf);
    parse_dbserver_metadata_items(rekordbox_id, &items)
        .ok_or_else(|| anyhow!("dbserver returned no parseable metadata for track {}", rekordbox_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn build_mock_item_frame(item_type: u32, text: &str, num_val: u32) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(&DBSERVER_MAGIC);
        f.extend_from_slice(&encode_u32_field(2));
        f.extend_from_slice(&[0x10, 0x41, 0x01]); // Item frame
        f.extend_from_slice(&encode_u32_field(item_type));
        f.extend_from_slice(&encode_u32_field(num_val));
        let u16s: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        f.push(0x26);
        f.extend_from_slice(&(u16s.len() as u32).to_be_bytes());
        for c in u16s {
            f.extend_from_slice(&c.to_be_bytes());
        }
        f
    }

    #[tokio::test]
    async fn test_dbserver_port_mapper_12523_returns_1051() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 19];
            sock.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf[4..], b"RemoteDBServer\0");
            sock.write_all(&1051u16.to_be_bytes()).await.unwrap();
        });

        let port = query_dbserver_port_at(addr, Duration::from_secs(2))
            .await
            .expect("query port");
        assert_eq!(port, 1051);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn test_dbserver_fetch_track_metadata_mock_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            // Read greeting
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(&encode_u32_field(1)).await.unwrap();
            // Read setup
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(&build_dbserver_message(0xFFFF_FFFE, 0x4000, &[]))
                .await
                .unwrap();
            // Read 0x2002 query
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(&build_dbserver_message(1, 0x4000, &[4]))
                .await
                .unwrap();
            // Read 0x3000 render
            let _ = sock.read(&mut buf).await.unwrap();
            let mut resp = Vec::new();
            resp.extend_from_slice(&build_mock_item_frame(0x0004, "Solaris", 0));
            resp.extend_from_slice(&build_mock_item_frame(0x0007, "Black Sun Empire", 0));
            resp.extend_from_slice(&build_mock_item_frame(0x000F, "8A", 0));
            resp.extend_from_slice(&build_mock_item_frame(0x000D, "", 17400));
            resp.extend_from_slice(&build_mock_item_frame(0x000B, "", 312));
            sock.write_all(&resp).await.unwrap();
        });

        let meta = fetch_track_metadata_at(
            addr,
            6,
            TrackSourceSlot::Usb,
            0x01,
            1001,
            Duration::from_secs(2),
        )
        .await
        .expect("fetch metadata");

        assert_eq!(meta.title, "Solaris");
        assert_eq!(meta.artist, "Black Sun Empire");
        assert_eq!(meta.key.as_deref(), Some("8A"));
        assert_eq!(meta.bpm, Some(174.0));
        assert_eq!(meta.duration_secs, Some(312));
        server.await.unwrap();
    }
}
