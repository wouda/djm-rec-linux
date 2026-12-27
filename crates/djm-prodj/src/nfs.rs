use anyhow::{anyhow, Result};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;

pub const PORTMAP_PORT: u16 = 111;
pub const MOUNT_PROGRAM: u32 = 100005;
pub const NFS_PROGRAM: u32 = 100003;

/// Encodes an XDR string (4-byte BE length + bytes + 0..3 zero-padding bytes)
pub fn encode_xdr_string(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let pad = (4 - (bytes.len() % 4)) % 4;
    let mut out = Vec::with_capacity(4 + bytes.len() + pad);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
    out.resize(out.len() + pad, 0);
    out
}

/// Builds a Sun RPC v2 CALL header for UDP/TCP RPC requests
pub fn build_rpc_call(xid: u32, program: u32, version: u32, proc_num: u32, payload: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(40 + payload.len());
    pkt.extend_from_slice(&xid.to_be_bytes());
    pkt.extend_from_slice(&0u32.to_be_bytes()); // CALL
    pkt.extend_from_slice(&2u32.to_be_bytes()); // RPC version 2
    pkt.extend_from_slice(&program.to_be_bytes());
    pkt.extend_from_slice(&version.to_be_bytes());
    pkt.extend_from_slice(&proc_num.to_be_bytes());
    // AUTH_NULL credentials + verifier
    pkt.extend_from_slice(&[0u8; 16]);
    pkt.extend_from_slice(payload);
    pkt
}

/// Queries Sun RPC portmapper (UDP 111) for the UDP port of a program (MOUNT or NFS)
pub async fn portmap_getport(
    ip: Ipv4Addr,
    program: u32,
    version: u32,
    timeout: Duration,
) -> Result<u16> {
    portmap_getport_at(SocketAddr::from((ip, PORTMAP_PORT)), program, version, timeout).await
}

pub async fn portmap_getport_at(
    addr: SocketAddr,
    program: u32,
    version: u32,
    timeout: Duration,
) -> Result<u16> {
    let sock = UdpSocket::bind("0.0.0.0:0").await?;
    let mut payload = Vec::with_capacity(16);
    payload.extend_from_slice(&program.to_be_bytes());
    payload.extend_from_slice(&version.to_be_bytes());
    payload.extend_from_slice(&17u32.to_be_bytes()); // IPPROTO_UDP
    payload.extend_from_slice(&0u32.to_be_bytes());

    let call = build_rpc_call(0x1234_5678, 100000, 2, 3, &payload);
    sock.send_to(&call, addr).await?;

    let mut buf = [0u8; 256];
    let (n, _) = tokio::time::timeout(timeout, sock.recv_from(&mut buf)).await??;
    if n < 28 {
        return Err(anyhow!("Portmap reply too short ({} bytes)", n));
    }
    let port = u32::from_be_bytes([buf[24], buf[25], buf[26], buf[27]]) as u16;
    if port == 0 {
        return Err(anyhow!("Portmap returned port 0 for program {}", program));
    }
    Ok(port)
}

/// Parses a Pioneer `DEVSETTING.DAT` binary buffer to extract a stable volume/device identifier
pub fn parse_devsetting_volume_name(data: &[u8]) -> Option<String> {
    // DEVSETTING.DAT contains ASCII/UTF-8 header markers and volume/player settings
    let text = String::from_utf8_lossy(data);
    for token in text.split('\0') {
        let trimmed = token.trim();
        if trimmed.len() >= 3
            && trimmed.len() <= 64
            && trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ' ' | '.'))
            && !trimmed.eq_ignore_ascii_case("PIONEER")
            && !trimmed.eq_ignore_ascii_case("DJSETTING")
        {
            return Some(trimmed.to_string());
        }
    }
    None
}

/// Checks if a CDJ exposes an NFS server (passive fallback capability check)
pub async fn probe_cdj_nfs_ports(ip: Ipv4Addr, timeout: Duration) -> Result<(u16, u16)> {
    let mount_port = portmap_getport(ip, MOUNT_PROGRAM, 1, timeout).await?;
    let nfs_port = portmap_getport(ip, NFS_PROGRAM, 2, timeout).await?;
    Ok((mount_port, nfs_port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_xdr_string_padding() {
        assert_eq!(encode_xdr_string("USB").len(), 8); // 4 + 3 + 1 pad
        assert_eq!(encode_xdr_string("PION").len(), 8); // 4 + 4 + 0 pad
    }

    #[tokio::test]
    async fn test_portmap_getport_mock_udp() {
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server_sock.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let (n, peer) = server_sock.recv_from(&mut buf).await.unwrap();
            assert!(n >= 40);
            let mut reply = vec![0u8; 28];
            reply[0..4].copy_from_slice(&buf[0..4]); // echo XID
            reply[4..8].copy_from_slice(&1u32.to_be_bytes()); // REPLY
            reply[24..28].copy_from_slice(&2049u32.to_be_bytes()); // NFS port 2049
            server_sock.send_to(&reply, peer).await.unwrap();
        });

        let port = portmap_getport_at(addr, NFS_PROGRAM, 2, Duration::from_secs(2))
            .await
            .expect("getport");
        assert_eq!(port, 2049);
        server.await.unwrap();
    }

    #[test]
    fn test_parse_devsetting_volume_name() {
        let raw = b"PIONEER\0DJSETTING\0CRATER_DNB_USB\0";
        assert_eq!(
            parse_devsetting_volume_name(raw).as_deref(),
            Some("CRATER_DNB_USB")
        );
    }
}
