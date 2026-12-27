use anyhow::Result;
use chrono::Utc;
use djm_common::config::AppConfig;
use djm_common::prodj::{
    default_prodj_socket_path, ProDjDeckStatus, ProDjLogEntry, ProDjTelemetry, ProDjUsbMedia,
};
use djm_common::protocol::{default_socket_path, RecordingState, Telemetry};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{UdpSocket, UnixStream};
use tokio::sync::{mpsc, RwLock};
use tracing::{debug, error, info, warn};

use crate::broadcaster::ProDjBroadcaster;
use crate::dbserver::fetch_track_metadata_from_dbserver;
use crate::metadata::{MetadataResolver, ResolvedTrackMetadata};
use crate::net::{list_ipv4_interfaces, select_prodj_interface, ProDjInterface};
use crate::nfs::probe_cdj_nfs_ports;
use crate::protocol::{
    build_claim_stage_packet, build_keepalive_packet, build_media_query_packet, has_valid_magic,
    parse_announce_packet, parse_cdj_status_packet, parse_media_response_packet,
    parse_mixer_on_air_packet, parse_mixer_status_packet, TrackSourceSlot, DEFAULT_ANNOUNCE_PORT,
    DEFAULT_BEAT_PORT, DEFAULT_STATUS_PORT,
};
use crate::session_logger::SessionJsonlLogger;
use crate::state_machine::{ParticipationConfig, ParticipationStateMachine, StateMachineAction};
use crate::tracker::{B2BClusterer, DeckTracker};

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub session_log: Option<PathBuf>,
    pub mock: bool,
    pub bind_address: String,
    pub mode: String,
    pub interface: String,
    pub recordings_dir: PathBuf,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        let app_cfg = AppConfig::load_or_create(&AppConfig::default_config_path()).unwrap_or_default();
        Self {
            socket_path: default_prodj_socket_path(),
            session_log: None,
            mock: false,
            bind_address: "0.0.0.0".to_string(),
            mode: app_cfg.prodj.mode,
            interface: app_cfg.prodj.interface,
            recordings_dir: app_cfg.storage.resolved_output_dir(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ActiveRecordingSync {
    is_recording: bool,
    active_filename: Option<String>,
    recording_offset_secs: Option<f64>,
    updated_at: Option<Instant>,
}

impl ActiveRecordingSync {
    fn current_offset(&self) -> Option<f64> {
        let base = self.recording_offset_secs?;
        if !self.is_recording {
            return Some(base);
        }
        let extra = self
            .updated_at
            .map(|t| t.elapsed().as_secs_f64().min(2.0))
            .unwrap_or(0.0);
        Some(((base + extra) * 100.0).round() / 100.0)
    }
}

pub struct ProDjDaemon {
    config: DaemonConfig,
    running: Arc<AtomicBool>,
}

impl ProDjDaemon {
    pub fn new(config: DaemonConfig, running: Arc<AtomicBool>) -> Self {
        Self { config, running }
    }

    pub async fn run(self) -> Result<()> {
        if self.config.mode == "disabled" {
            info!("Pro DJ Link Daemon disabled via [prodj].mode = \"disabled\". Exiting cleanly.");
            return Ok(());
        }

        info!(
            "Starting Pro DJ Link Daemon (djm-prodj, mode={}, interface={})...",
            self.config.mode, self.config.interface
        );

        // 1. Broadcaster setup
        let (broadcaster, tx, latest_telem) =
            ProDjBroadcaster::new(self.config.socket_path.clone(), self.running.clone());

        let b_handle = tokio::spawn(async move {
            if let Err(e) = broadcaster.run().await {
                error!("Broadcaster error: {}", e);
            }
        });

        // 2. Subscribe to djm-daemon Unix socket for automatic <stem>_prodj.jsonl rotation & recording_offset_secs
        let rec_sync = Arc::new(RwLock::new(ActiveRecordingSync::default()));
        if !self.config.mock && self.config.session_log.is_none() {
            let sync_clone = rec_sync.clone();
            let running_clone = self.running.clone();
            tokio::spawn(async move {
                let daemon_sock = default_socket_path();
                while running_clone.load(Ordering::Relaxed) {
                    match UnixStream::connect(&daemon_sock).await {
                        Ok(stream) => {
                            let mut lines = BufReader::new(stream).lines();
                            while running_clone.load(Ordering::Relaxed) {
                                match lines.next_line().await {
                                    Ok(Some(line)) => {
                                        if let Ok(t) = serde_json::from_str::<Telemetry>(&line) {
                                            let mut guard = sync_clone.write().await;
                                            guard.is_recording = t.state == RecordingState::Recording;
                                            guard.active_filename = t.active_filename;
                                            guard.recording_offset_secs = if guard.is_recording {
                                                Some(t.active_file_duration_secs as f64)
                                            } else {
                                                None
                                            };
                                            guard.updated_at = Some(Instant::now());
                                        }
                                    }
                                    _ => break,
                                }
                            }
                        }
                        Err(_) => {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                        }
                    }
                }
            });
        }

        // 3. Session Logger setup
        let mut logger = SessionJsonlLogger::new();
        let mut active_log_stem: Option<String> = None;
        if let Some(ref log_path) = self.config.session_log {
            if let Err(e) = logger.open(log_path) {
                warn!("Failed to open session log at {}: {}", log_path.display(), e);
            }
        }

        // 4. Components
        let mut sm = ParticipationStateMachine::new(ParticipationConfig::default());
        let mut tracker = DeckTracker::new();
        let mut resolver = MetadataResolver::new();
        let mut selected_iface: Option<ProDjInterface> = None;
        let mut in_flight_queries: HashSet<(u8, u32)> = HashSet::new();
        let mut failed_query_cooldown: HashMap<(u8, u32), Instant> = HashMap::new();
        let mut probed_nfs_peers: HashSet<Ipv4Addr> = HashSet::new();
        let mut queried_media_slots: HashSet<(u8, u8)> = HashSet::new();
        let mut active_media_map: HashMap<String, ProDjUsbMedia> = HashMap::new();
        let (meta_tx, mut meta_rx) = mpsc::channel::<(u8, u32, Option<ResolvedTrackMetadata>)>(64);

        // 5. UDP sockets (ports 50000 announce/claim, 50001 beat/on-air, 50002 status/media)
        let announce_sock = if !self.config.mock {
            match UdpSocket::bind(format!("{}:{}", self.config.bind_address, DEFAULT_ANNOUNCE_PORT)).await {
                Ok(s) => {
                    let _ = s.set_broadcast(true);
                    info!("Listening for Pro DJ Link announcements on UDP {}", DEFAULT_ANNOUNCE_PORT);
                    Some(s)
                }
                Err(e) => {
                    warn!("Could not bind UDP announce port {}: {}", DEFAULT_ANNOUNCE_PORT, e);
                    None
                }
            }
        } else {
            None
        };

        let beat_sock = if !self.config.mock {
            match UdpSocket::bind(format!("{}:{}", self.config.bind_address, DEFAULT_BEAT_PORT)).await {
                Ok(s) => {
                    info!("Listening for Pro DJ Link beat/On-Air on UDP {}", DEFAULT_BEAT_PORT);
                    Some(s)
                }
                Err(e) => {
                    warn!("Could not bind UDP beat/On-Air port {}: {}", DEFAULT_BEAT_PORT, e);
                    None
                }
            }
        } else {
            None
        };

        let status_sock = if !self.config.mock {
            match UdpSocket::bind(format!("{}:{}", self.config.bind_address, DEFAULT_STATUS_PORT)).await {
                Ok(s) => {
                    let _ = s.set_broadcast(true);
                    info!("Listening for Pro DJ Link status on UDP {}", DEFAULT_STATUS_PORT);
                    Some(s)
                }
                Err(e) => {
                    warn!("Could not bind UDP status port {}: {}", DEFAULT_STATUS_PORT, e);
                    None
                }
            }
        } else {
            None
        };

        let mut announce_buf = vec![0u8; 2048];
        let mut beat_buf = vec![0u8; 2048];
        let mut status_buf = vec![0u8; 2048];
        let mut tick_interval = tokio::time::interval(Duration::from_millis(250));
        let start_time = Instant::now();
        let allow_virtual_tx = self.config.mode == "auto";

        info!("Pro DJ Link Daemon initialized and active.");

        while self.running.load(Ordering::Relaxed) {
            tokio::select! {
                Some((src_player, tid, maybe_meta)) = meta_rx.recv() => {
                    in_flight_queries.remove(&(src_player, tid));
                    if let Some(meta) = maybe_meta {
                        failed_query_cooldown.remove(&(src_player, tid));
                        resolver.cache_dbserver_track(src_player, meta);
                    } else {
                        // Allow retry after 10s cooldown instead of permanently leaking in_flight_queries
                        failed_query_cooldown.insert((src_player, tid), Instant::now());
                    }
                }

                _ = tick_interval.tick() => {
                    let now_ms = start_time.elapsed().as_millis() as u64;
                    let now_dt: chrono::DateTime<chrono::FixedOffset> = Utc::now().into();

                    // Auto-rotate <stem>_prodj.jsonl when djm-daemon starts/rotates recording
                    if self.config.session_log.is_none() {
                        let rec_fname = { rec_sync.read().await.active_filename.clone() };
                        if let Some(fname) = rec_fname {
                            let stem = fname
                                .strip_suffix(".flac.part")
                                .or_else(|| fname.strip_suffix(".flac"))
                                .unwrap_or(&fname)
                                .to_string();
                            if active_log_stem.as_deref() != Some(stem.as_str()) {
                                let prodj_log = self.config.recordings_dir.join(format!("{}_prodj.jsonl", stem));
                                if let Err(e) = logger.open(&prodj_log) {
                                    warn!("Failed to open auto-synced ProDJ log {}: {}", prodj_log.display(), e);
                                } else {
                                    info!("Pro DJ Link: Synced session log -> {}", prodj_log.display());
                                    active_log_stem = Some(stem);
                                }
                            }
                        }
                    }

                    // Run state machine tick (only transmit virtual-player UDP when mode == "auto")
                    if allow_virtual_tx {
                        let sm_action = sm.tick(now_ms);
                        match sm_action {
                            StateMachineAction::ClaimSlot(slot) => {
                                info!("Pro DJ Link: Claimed virtual player slot {}", slot);
                                if let (Some(sock), Some(iface)) = (&announce_sock, &selected_iface) {
                                    let dest = SocketAddrV4::new(iface.broadcast, DEFAULT_ANNOUNCE_PORT);
                                    for stage in [0x00u8, 0x02, 0x04] {
                                        let pkt = build_claim_stage_packet(stage, "DJM-BOX", slot, iface.ip, iface.mac);
                                        let _ = sock.send_to(&pkt, dest).await;
                                    }
                                    let ka = build_keepalive_packet("DJM-BOX", slot, iface.ip, iface.mac);
                                    let _ = sock.send_to(&ka, dest).await;
                                }
                                let entry = ProDjLogEntry::StateChange {
                                    timestamp_rfc3339: now_dt.to_rfc3339(),
                                    state_event: "slot_claimed".to_string(),
                                    details: format!("Claimed virtual player slot {}", slot),
                                };
                                let _ = logger.log_entry(&entry);
                            }
                            StateMachineAction::ReleasedVirtualSlot { player_number, reason } => {
                                info!("Pro DJ Link: Released virtual player slot {}: {}", player_number, reason);
                                let entry = ProDjLogEntry::StateChange {
                                    timestamp_rfc3339: now_dt.to_rfc3339(),
                                    state_event: "slot_released".to_string(),
                                    details: format!("Released slot {}: {}", player_number, reason),
                                };
                                let _ = logger.log_entry(&entry);
                            }
                            StateMachineAction::BroadcastKeepalive { player_number } => {
                                if let (Some(sock), Some(iface)) = (&announce_sock, &selected_iface) {
                                    let dest = SocketAddrV4::new(iface.broadcast, DEFAULT_ANNOUNCE_PORT);
                                    let ka = build_keepalive_packet("DJM-BOX", player_number, iface.ip, iface.mac);
                                    let _ = sock.send_to(&ka, dest).await;
                                }
                            }
                            StateMachineAction::None => {}
                        }
                    }

                    // Build complete telemetry snapshot with ALL live deck fields populated
                    let devices = sm.inventory.get_devices();
                    let mut decks = Vec::new();
                    for (&p_num, deck) in &tracker.decks {
                        let resolved = deck
                            .current_track_id
                            .and_then(|id| resolver.resolve_track(deck.track_source_player, id));
                        let title = resolved.as_ref().map(|r| r.title.clone()).or_else(|| deck.track_title.clone());
                        let artist = resolved.as_ref().map(|r| r.artist.clone()).or_else(|| deck.track_artist.clone());
                        let key = resolved.as_ref().and_then(|r| r.key.clone()).or_else(|| deck.track_key.clone());
                        let duration = resolved
                            .as_ref()
                            .and_then(|r| r.duration_secs.map(|d| d as f32))
                            .or(deck.duration_secs);
                        let usb_media_id = deck
                            .current_media_id
                            .clone()
                            .or_else(|| resolver.get_media_id(deck.track_source_player));
                        let usb_media_name = deck
                            .current_media_name
                            .clone()
                            .or_else(|| resolver.get_media_name(deck.track_source_player));

                        decks.push(ProDjDeckStatus {
                            player_number: p_num,
                            is_on_air: deck.is_on_air,
                            is_playing: deck.is_playing,
                            is_master: deck.is_master,
                            bpm: deck.bpm,
                            effective_bpm: deck.effective_bpm,
                            pitch_percent: deck.pitch_percent,
                            rekordbox_id: deck.current_track_id,
                            track_title: title,
                            track_artist: artist,
                            track_key: key,
                            usb_media_id,
                            usb_media_name,
                            usb_slot: Some(deck.track_source_slot.as_str().to_string()),
                            playhead_secs: Some(deck.cumulative_playhead_secs),
                            duration_secs: duration,
                            cumulative_on_air_secs: deck.cumulative_on_air_secs,
                            degraded: resolver.is_degraded(deck.track_source_player),
                        });
                    }

                    let clusters = B2BClusterer::cluster_played_tracks(&tracker.played_tracks, 1800.0);
                    let is_overall_degraded = (resolver.databases.is_empty() && resolver.dbserver_cache.is_empty())
                        || decks.iter().any(|d| d.degraded);

                    let telem = ProDjTelemetry {
                        devices: devices.clone(),
                        decks,
                        active_clusters: clusters,
                        virtual_player_number: sm.claimed_player_number(),
                        is_settling: sm.is_settling(),
                        is_degraded: is_overall_degraded,
                        active_media: active_media_map.values().cloned().collect(),
                        network_device_count: devices.len(),
                    };

                    {
                        let mut w = latest_telem.write().await;
                        *w = telem.clone();
                    }
                    let _ = tx.send(telem);
                }

                res = async {
                    match &announce_sock {
                        Some(sock) => sock.recv_from(&mut announce_buf).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Ok((len, src)) = res {
                        let packet = &announce_buf[..len];
                        let now_ms = start_time.elapsed().as_millis() as u64;
                        let now_dt: chrono::DateTime<chrono::FixedOffset> = Utc::now().into();
                        let ipv4 = match src.ip() {
                            IpAddr::V4(v4) => v4,
                            IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
                        };

                        if has_valid_magic(packet) {
                            if let Some(dev) = parse_announce_packet(packet, ipv4) {
                                // Ignore our own reflected broadcasts
                                if selected_iface.as_ref().map(|i| i.ip) == Some(dev.ip_address) {
                                    continue;
                                }
                                if selected_iface.is_none() {
                                    let ifaces = list_ipv4_interfaces();
                                    selected_iface = select_prodj_interface(&ifaces, &self.config.interface, Some(dev.ip_address));
                                    if let Some(ref iface) = selected_iface {
                                        info!("Pro DJ Link: Bound TX to Ethernet interface {} ({})", iface.name, iface.ip);
                                    }
                                }
                                let newly_discovered = sm.inventory.update_device(dev.clone(), now_ms);
                                if newly_discovered {
                                    info!("Pro DJ Link: Discovered {} (Player {}) at {}", dev.device_name, dev.player_number, dev.ip_address);
                                    let entry = ProDjLogEntry::DeviceDiscovered {
                                        timestamp_rfc3339: now_dt.to_rfc3339(),
                                        device: dev.into(),
                                    };
                                    let _ = logger.log_entry(&entry);
                                }
                                let action = sm.on_packet_received(packet, ipv4, now_ms);
                                if let StateMachineAction::ReleasedVirtualSlot { player_number, reason } = action {
                                    info!("Pro DJ Link: Immediately released slot {}: {}", player_number, reason);
                                }
                            }
                        }
                    }
                }

                res = async {
                    match &beat_sock {
                        Some(sock) => sock.recv_from(&mut beat_buf).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Ok((len, src)) = res {
                        let packet = &beat_buf[..len];
                        let now_ms = start_time.elapsed().as_millis() as u64;
                        let ipv4 = match src.ip() {
                            IpAddr::V4(v4) => v4,
                            IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
                        };
                        if has_valid_magic(packet) {
                            sm.on_packet_received(packet, ipv4, now_ms);
                            if let Some(on_air) = parse_mixer_on_air_packet(packet) {
                                tracker.update_mixer_status(&on_air);
                            }
                        }
                    }
                }

                res = async {
                    match &status_sock {
                        Some(sock) => sock.recv_from(&mut status_buf).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Ok((len, src)) = res {
                        let packet = &status_buf[..len];
                        let now_ms = start_time.elapsed().as_millis() as u64;
                        let now_dt: chrono::DateTime<chrono::FixedOffset> = Utc::now().into();
                        let ipv4 = match src.ip() {
                            IpAddr::V4(v4) => v4,
                            IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
                        };

                        if has_valid_magic(packet) {
                            sm.on_packet_received(packet, ipv4, now_ms);

                            // Media response (0x06 on UDP 50002)
                            if let Some(media_info) = parse_media_response_packet(packet) {
                                let media_id = format!(
                                    "{}_{}_{}",
                                    media_info.name, media_info.creation_date, media_info.total_bytes
                                );
                                resolver.register_usb_media_with_slot(
                                    media_info.player_number,
                                    media_info.slot.as_str(),
                                    &media_id,
                                    &media_info.name,
                                    true,
                                );
                                let media_entry = ProDjUsbMedia {
                                    media_id: media_id.clone(),
                                    media_name: media_info.name.clone(),
                                    player_number: media_info.player_number,
                                    slot: media_info.slot.as_str().to_string(),
                                    tracks_played: 0,
                                    first_seen_rfc3339: now_dt.to_rfc3339(),
                                    last_seen_rfc3339: now_dt.to_rfc3339(),
                                };
                                if !active_media_map.contains_key(&media_id) {
                                    let _ = logger.log_entry(&ProDjLogEntry::MediaDiscovered {
                                        timestamp_rfc3339: now_dt.to_rfc3339(),
                                        media: media_entry.clone(),
                                    });
                                }
                                active_media_map.insert(media_id, media_entry);
                            }

                            // Mixer status (0x29 or 0x03)
                            if let Some(mixer_stat) = parse_mixer_status_packet(packet) {
                                if mixer_stat.on_air_mask > 0 {
                                    tracker.update_mixer_status(&mixer_stat);
                                }
                            }

                            // CDJ status (0x0A)
                            if let Some(cdj_stat) = parse_cdj_status_packet(packet) {
                                let src_player = if cdj_stat.track_source_player > 0 {
                                    cdj_stat.track_source_player
                                } else {
                                    cdj_stat.player_number
                                };

                                // Request USB/SD media volume name once per (source_player, slot)
                                if allow_virtual_tx
                                    && matches!(cdj_stat.track_source_slot, TrackSourceSlot::Usb | TrackSourceSlot::Sd)
                                    && queried_media_slots.insert((src_player, cdj_stat.track_source_slot as u8))
                                {
                                    if let (Some(sock), Some(our_p), Some(iface)) =
                                        (&status_sock, sm.claimed_player_number(), &selected_iface)
                                    {
                                        if let Some(target_dev) = sm.inventory.devices.get(&src_player) {
                                            let mq = build_media_query_packet(
                                                our_p,
                                                iface.ip,
                                                src_player,
                                                cdj_stat.track_source_slot,
                                            );
                                            let dest = SocketAddrV4::new(target_dev.ip_address, DEFAULT_STATUS_PORT);
                                            let _ = sock.send_to(&mq, dest).await;
                                        }
                                    }
                                }

                                // Async Pioneer dbserver track metadata query (TCP 12523 -> dynamic port)
                                let cooldown_ok = failed_query_cooldown
                                    .get(&(src_player, cdj_stat.rekordbox_track_id))
                                    .map(|t| t.elapsed() >= Duration::from_secs(10))
                                    .unwrap_or(true);

                                if cdj_stat.rekordbox_track_id > 0
                                    && cooldown_ok
                                    && resolver.resolve_track(src_player, cdj_stat.rekordbox_track_id).is_none()
                                    && in_flight_queries.insert((src_player, cdj_stat.rekordbox_track_id))
                                {
                                    let target_ip = sm
                                        .inventory
                                        .devices
                                        .get(&src_player)
                                        .map(|d| d.ip_address)
                                        .unwrap_or(ipv4);

                                    if let Some(our_p) = sm.claimed_player_number() {
                                        let tx_m = meta_tx.clone();
                                        let slot = cdj_stat.track_source_slot;
                                        let ttype = cdj_stat.track_type;
                                        let tid = cdj_stat.rekordbox_track_id;
                                        let probe_nfs = probed_nfs_peers.insert(target_ip);
                                        tokio::spawn(async move {
                                            match fetch_track_metadata_from_dbserver(
                                                target_ip,
                                                our_p,
                                                slot,
                                                ttype,
                                                tid,
                                                Duration::from_secs(3),
                                            )
                                            .await
                                            {
                                                Ok(meta) => {
                                                    let _ = tx_m.send((src_player, tid, Some(meta))).await;
                                                }
                                                Err(e) => {
                                                    debug!("dbserver query failed for P{} track {}: {}", src_player, tid, e);
                                                    if probe_nfs {
                                                        if let Ok((mp, np)) = probe_cdj_nfs_ports(target_ip, Duration::from_secs(2)).await {
                                                            info!("Pro DJ Link: CDJ {} exposes NFS fallback (mount={}, nfs={})", target_ip, mp, np);
                                                        }
                                                    }
                                                    let _ = tx_m.send((src_player, tid, None)).await;
                                                }
                                            }
                                        });
                                    } else {
                                        // Passive-only mode: probe NFS availability once per peer
                                        in_flight_queries.remove(&(src_player, cdj_stat.rekordbox_track_id));
                                        if probed_nfs_peers.insert(target_ip) {
                                            tokio::spawn(async move {
                                                if let Ok((mp, np)) = probe_cdj_nfs_ports(target_ip, Duration::from_secs(2)).await {
                                                    info!("Pro DJ Link (passive): CDJ {} exposes NFS fallback (mount={}, nfs={})", target_ip, mp, np);
                                                }
                                            });
                                        }
                                    }
                                }

                                let metadata = if cdj_stat.rekordbox_track_id > 0 {
                                    resolver.resolve_track(src_player, cdj_stat.rekordbox_track_id)
                                } else {
                                    None
                                };
                                let (title, artist, bpm, key, duration) = match metadata {
                                    Some(meta) => (
                                        Some(meta.title),
                                        Some(meta.artist),
                                        meta.bpm.or(cdj_stat.bpm),
                                        meta.key,
                                        meta.duration_secs,
                                    ),
                                    None => (None, None, cdj_stat.bpm, None, None),
                                };

                                let delta_secs = tracker.compute_real_delta(cdj_stat.player_number);
                                let rec_offset = { rec_sync.read().await.current_offset() };

                                let played = tracker.update_deck_status(
                                    &cdj_stat,
                                    resolver.get_media_id(src_player),
                                    resolver.get_media_name(src_player),
                                    title,
                                    artist,
                                    bpm,
                                    key,
                                    duration,
                                    now_dt,
                                    delta_secs,
                                    rec_offset,
                                );

                                if let Some(track) = played {
                                    info!("Pro DJ Link: Track Played: {} - {} on Player {}", track.artist, track.title, track.player_number);
                                    let entry = ProDjLogEntry::TrackPlayed {
                                        timestamp_rfc3339: now_dt.to_rfc3339(),
                                        track,
                                    };
                                    let _ = logger.log_entry(&entry);
                                }

                                if let Some(handover) = tracker.check_usb_handover(
                                    cdj_stat.player_number,
                                    now_dt,
                                    delta_secs,
                                    rec_offset,
                                ) {
                                    info!("Pro DJ Link: USB Handover detected on Player {}", cdj_stat.player_number);
                                    let _ = logger.log_entry(&handover);
                                }
                            }
                        }
                    }
                }
            }
        }

        info!("Shutting down Pro DJ Link Daemon...");
        logger.close();
        let _ = b_handle.await;
        Ok(())
    }
}
