use crate::protocol::{DeckStatusUpdate, MixerStatus, TrackSourceSlot};
use chrono::{DateTime, FixedOffset};
use djm_common::prodj::{ProDjCluster, ProDjLogEntry, ProDjPlayedTrack};
use std::collections::HashMap;
use std::time::Instant;
use tracing::warn;

#[derive(Debug, Clone)]
pub struct ActiveDeckState {
    pub player_number: u8,
    pub track_source_player: u8,
    pub track_source_slot: TrackSourceSlot,
    pub current_track_id: Option<u32>,
    pub track_title: Option<String>,
    pub track_artist: Option<String>,
    pub track_key: Option<String>,
    pub bpm: Option<f32>,
    pub effective_bpm: Option<f32>,
    pub pitch_percent: Option<f32>,
    pub duration_secs: Option<f32>,
    pub is_playing: bool,
    pub is_cued: bool,
    pub is_on_air: bool,
    pub is_master: bool,
    pub cumulative_on_air_secs: f32,
    pub cumulative_playhead_secs: f32,
    pub has_logged_as_played: bool,
    pub first_on_air_time: Option<DateTime<FixedOffset>>,
    pub first_on_air_recording_offset: Option<f64>,
    pub current_media_id: Option<String>,
    pub current_media_name: Option<String>,
    pub last_update_instant: Option<Instant>,
    pub on_air_disagreement_secs: f32,
}

impl ActiveDeckState {
    pub fn new(player_number: u8) -> Self {
        Self {
            player_number,
            track_source_player: player_number,
            track_source_slot: TrackSourceSlot::None,
            current_track_id: None,
            track_title: None,
            track_artist: None,
            track_key: None,
            bpm: None,
            effective_bpm: None,
            pitch_percent: None,
            duration_secs: None,
            is_playing: false,
            is_cued: false,
            is_on_air: false,
            is_master: false,
            cumulative_on_air_secs: 0.0,
            cumulative_playhead_secs: 0.0,
            has_logged_as_played: false,
            first_on_air_time: None,
            first_on_air_recording_offset: None,
            current_media_id: None,
            current_media_name: None,
            last_update_instant: None,
            on_air_disagreement_secs: 0.0,
        }
    }
}

pub struct DeckTracker {
    pub decks: HashMap<u8, ActiveDeckState>,
    pub mixer_on_air_mask: u8,
    pub has_seen_mixer_status: bool,
    pub played_tracks: Vec<ProDjPlayedTrack>,
    pub active_on_air_media_id: Option<String>,
    pub active_on_air_media_name: Option<String>,
    pub pending_handover_media: Option<(String, String, u8, f32)>,
}

impl Default for DeckTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl DeckTracker {
    pub fn new() -> Self {
        Self {
            decks: HashMap::new(),
            mixer_on_air_mask: 0,
            has_seen_mixer_status: false,
            played_tracks: Vec::new(),
            active_on_air_media_id: None,
            active_on_air_media_name: None,
            pending_handover_media: None,
        }
    }

    /// Updates mixer On-Air bitmask (from UDP 50001 `0x03` packet)
    pub fn update_mixer_status(&mut self, status: &MixerStatus) {
        self.mixer_on_air_mask = status.on_air_mask;
        self.has_seen_mixer_status = true;

        for (&num, deck) in self.decks.iter_mut() {
            if (1..=8).contains(&num) {
                deck.is_on_air = (self.mixer_on_air_mask & (1 << (num - 1))) != 0;
            }
        }
    }

    /// Computes real wall-clock delta since the last update on this deck (clamped to 0.0..=2.0s)
    pub fn compute_real_delta(&mut self, player_number: u8) -> f32 {
        let now = Instant::now();
        let deck = self
            .decks
            .entry(player_number)
            .or_insert_with(|| ActiveDeckState::new(player_number));
        let delta = match deck.last_update_instant {
            Some(prev) => now.duration_since(prev).as_secs_f32().clamp(0.0, 2.0),
            None => 0.0,
        };
        deck.last_update_instant = Some(now);
        delta
    }

    /// Checks whether a sustained (>= 10s On-Air) USB stick handover occurred and returns a `UsbHandover` log entry.
    pub fn check_usb_handover(
        &mut self,
        player_number: u8,
        now: DateTime<FixedOffset>,
        delta_secs: f32,
        recording_offset_secs: Option<f64>,
    ) -> Option<ProDjLogEntry> {
        let deck = self.decks.get(&player_number)?;
        if !deck.is_on_air || !deck.is_playing {
            return None;
        }
        let media_id = deck.current_media_id.clone()?;
        let media_name = deck
            .current_media_name
            .clone()
            .unwrap_or_else(|| media_id.clone());

        if self.active_on_air_media_id.as_deref() == Some(media_id.as_str()) {
            self.pending_handover_media = None;
            return None;
        }

        if let Some((ref mut p_id, ref mut p_name, ref mut p_player, ref mut secs)) =
            self.pending_handover_media
        {
            if p_id == &media_id {
                *secs += delta_secs;
                if *secs >= 10.0 {
                    let from_id = self.active_on_air_media_id.replace(p_id.clone());
                    let from_name = self.active_on_air_media_name.replace(p_name.clone());
                    let to_id = p_id.clone();
                    let to_name = p_name.clone();
                    let p_num = *p_player;
                    self.pending_handover_media = None;
                    return Some(ProDjLogEntry::UsbHandover {
                        timestamp_rfc3339: now.to_rfc3339(),
                        recording_offset_secs,
                        from_media_id: from_id,
                        from_media_name: from_name,
                        to_media_id: to_id,
                        to_media_name: to_name,
                        player_number: p_num,
                    });
                }
                return None;
            }
        }

        self.pending_handover_media = Some((media_id, media_name, player_number, delta_secs));
        None
    }

    /// Updates status of a CDJ deck.
    /// Supports dual On-Air resolution (mixer `0x03` primary + CDJ `0x89` bit `0x08` fallback, logging >2s disagreement).
    #[allow(clippy::too_many_arguments)]
    pub fn update_deck_status(
        &mut self,
        status: &DeckStatusUpdate,
        media_id: Option<String>,
        media_name: Option<String>,
        track_title: Option<String>,
        track_artist: Option<String>,
        track_bpm: Option<f32>,
        track_key: Option<String>,
        track_duration: Option<u32>,
        now: DateTime<FixedOffset>,
        delta_secs: f32,
        recording_offset_secs: Option<f64>,
    ) -> Option<ProDjPlayedTrack> {
        let deck = self
            .decks
            .entry(status.player_number)
            .or_insert_with(|| ActiveDeckState::new(status.player_number));

        // Dual On-Air resolution: prefer mixer 0x03 when seen, fall back to CDJ status 0x89 bit 0x08
        if self.has_seen_mixer_status && (1..=8).contains(&status.player_number) {
            let mixer_on_air = (self.mixer_on_air_mask & (1 << (status.player_number - 1))) != 0;
            if mixer_on_air != status.is_on_air {
                deck.on_air_disagreement_secs += delta_secs;
                if deck.on_air_disagreement_secs >= 2.0 {
                    warn!(
                        "Pro DJ Link On-Air disagreement on Player {}: mixer={} vs cdj={}",
                        status.player_number, mixer_on_air, status.is_on_air
                    );
                    deck.on_air_disagreement_secs = 0.0;
                }
            } else {
                deck.on_air_disagreement_secs = 0.0;
            }
            deck.is_on_air = mixer_on_air;
        } else {
            deck.is_on_air = status.is_on_air;
        }

        deck.track_source_player = status.track_source_player;
        deck.track_source_slot = status.track_source_slot;
        deck.is_playing = status.is_playing;
        deck.is_cued = status.is_cued;
        deck.is_master = status.is_master;
        deck.pitch_percent = Some(status.pitch_percent);
        if let Some(bpm) = status.bpm.or(track_bpm) {
            deck.bpm = Some(bpm);
            deck.effective_bpm = status
                .effective_bpm
                .or_else(|| Some((bpm * (1.0 + status.pitch_percent / 100.0) * 100.0).round() / 100.0));
        }

        if media_id.is_some() {
            deck.current_media_id = media_id;
        }
        if media_name.is_some() {
            deck.current_media_name = media_name;
        }
        if track_title.is_some() {
            deck.track_title = track_title.clone();
        }
        if track_artist.is_some() {
            deck.track_artist = track_artist.clone();
        }
        if track_key.is_some() {
            deck.track_key = track_key.clone();
        }
        if let Some(d) = track_duration {
            deck.duration_secs = Some(d as f32);
        } else if status.duration_secs.is_some() {
            deck.duration_secs = status.duration_secs;
        }

        // Track change detection
        let track_changed = deck.current_track_id != Some(status.rekordbox_track_id);
        if track_changed {
            deck.current_track_id = Some(status.rekordbox_track_id);
            deck.track_title = track_title.clone();
            deck.track_artist = track_artist.clone();
            deck.track_key = track_key.clone();
            deck.cumulative_on_air_secs = 0.0;
            deck.cumulative_playhead_secs = 0.0;
            deck.has_logged_as_played = false;
            deck.first_on_air_time = None;
            deck.first_on_air_recording_offset = None;
        }

        let has_on_air_signal = self.has_seen_mixer_status || status.is_on_air;
        if has_on_air_signal {
            if deck.is_playing && deck.is_on_air {
                deck.cumulative_on_air_secs += delta_secs;
                if deck.first_on_air_time.is_none() {
                    deck.first_on_air_time = Some(now);
                    deck.first_on_air_recording_offset = recording_offset_secs;
                }
            }
        } else if deck.is_playing {
            deck.cumulative_playhead_secs += delta_secs;
            if deck.first_on_air_time.is_none() {
                deck.first_on_air_time = Some(now);
                deck.first_on_air_recording_offset = recording_offset_secs;
            }
        }

        let qualified = if has_on_air_signal {
            deck.cumulative_on_air_secs >= 20.0
        } else {
            deck.cumulative_playhead_secs >= 30.0
        };

        if qualified && !deck.has_logged_as_played && status.rekordbox_track_id > 0 {
            deck.has_logged_as_played = true;

            let log_timestamp = deck.first_on_air_time.unwrap_or(now).to_rfc3339();
            let played = ProDjPlayedTrack {
                timestamp_rfc3339: log_timestamp,
                player_number: status.player_number,
                rekordbox_id: Some(status.rekordbox_track_id),
                title: deck
                    .track_title
                    .clone()
                    .unwrap_or_else(|| format!("Track {}", status.rekordbox_track_id)),
                artist: deck
                    .track_artist
                    .clone()
                    .unwrap_or_else(|| "Unknown Artist".to_string()),
                bpm: deck.bpm,
                key: deck.track_key.clone(),
                duration_secs: deck.duration_secs.map(|d| d as u32),
                usb_media_id: deck.current_media_id.clone(),
                usb_media_name: deck.current_media_name.clone(),
                cumulative_on_air_secs: if has_on_air_signal {
                    deck.cumulative_on_air_secs
                } else {
                    deck.cumulative_playhead_secs
                },
                recording_offset_secs: deck.first_on_air_recording_offset.or(recording_offset_secs),
            };

            self.played_tracks.push(played.clone());
            Some(played)
        } else {
            None
        }
    }
}

/// Clusters played tracks by USB media into sets and B2B pairs
pub struct B2BClusterer;

impl B2BClusterer {
    pub fn cluster_played_tracks(
        tracks: &[ProDjPlayedTrack],
        _window_secs: f64,
    ) -> Vec<ProDjCluster> {
        if tracks.is_empty() {
            return Vec::new();
        }

        let mut clusters: Vec<ProDjCluster> = Vec::new();

        for track in tracks {
            let media_id = track
                .usb_media_id
                .clone()
                .unwrap_or_else(|| "UNKNOWN_MEDIA".to_string());
            let media_name = track
                .usb_media_name
                .clone()
                .unwrap_or_else(|| "Unknown USB".to_string());

            let mut merged = false;
            if let Some(last_cluster) = clusters.last_mut() {
                if last_cluster.media_ids.contains(&media_id) {
                    last_cluster.track_count += 1;
                    last_cluster.last_on_air_time = track.timestamp_rfc3339.clone();
                    merged = true;
                } else if last_cluster.track_count <= 4 || last_cluster.media_ids.len() == 1 {
                    last_cluster.media_ids.push(media_id.clone());
                    if !last_cluster.media_names.contains(&media_name) {
                        last_cluster.media_names.push(media_name.clone());
                    }
                    last_cluster.track_count += 1;
                    last_cluster.last_on_air_time = track.timestamp_rfc3339.clone();
                    last_cluster.proposed_artist = Some(format!(
                        "{} b2b {}",
                        last_cluster.media_names[0], media_name
                    ));
                    merged = true;
                }
            }

            if !merged {
                let new_cluster = ProDjCluster {
                    cluster_id: clusters.len() + 1,
                    media_ids: vec![media_id],
                    media_names: vec![media_name.clone()],
                    proposed_artist: Some(media_name),
                    track_count: 1,
                    first_on_air_time: track.timestamp_rfc3339.clone(),
                    last_on_air_time: track.timestamp_rfc3339.clone(),
                };
                clusters.push(new_cluster);
            }
        }

        clusters
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn mock_deck_status(player: u8, track_id: u32, playing: bool, on_air: bool) -> DeckStatusUpdate {
        DeckStatusUpdate {
            player_number: player,
            track_source_player: player,
            track_source_slot: TrackSourceSlot::Usb,
            track_type: 1,
            rekordbox_track_id: track_id,
            is_playing: playing,
            is_cued: !playing,
            is_on_air: on_air,
            is_master: true,
            is_synced: false,
            bpm: Some(174.0),
            effective_bpm: Some(174.0),
            pitch_percent: 0.0,
            beat_number: None,
            playhead_secs: Some(0.0),
            duration_secs: Some(300.0),
        }
    }

    #[test]
    fn test_headphone_cueing_is_filtered_off_air() {
        let mut tracker = DeckTracker::new();
        tracker.update_mixer_status(&MixerStatus {
            player_number: 0x21,
            on_air_mask: 0x00,
            bpm: None,
            pitch_percent: None,
            master_handoff: None,
        });

        let cdj_status = mock_deck_status(1, 101, true, false);
        let now = Utc::now().into();
        for _ in 0..120 {
            let played = tracker.update_deck_status(
                &cdj_status,
                Some("MEDIA_A".to_string()),
                Some("STICK_A".to_string()),
                Some("Secret Cue Track".to_string()),
                Some("DJ Headphone".to_string()),
                Some(174.0),
                None,
                Some(300),
                now,
                0.5,
                Some(120.0),
            );
            assert_eq!(played, None);
        }

        tracker.update_mixer_status(&MixerStatus {
            player_number: 0x21,
            on_air_mask: 0x01,
            bpm: None,
            pitch_percent: None,
            master_handoff: None,
        });

        for _ in 0..39 {
            assert_eq!(
                tracker.update_deck_status(
                    &cdj_status,
                    Some("MEDIA_A".to_string()),
                    Some("STICK_A".to_string()),
                    Some("Secret Cue Track".to_string()),
                    Some("DJ Headphone".to_string()),
                    Some(174.0),
                    None,
                    Some(300),
                    now,
                    0.5,
                    Some(200.0),
                ),
                None
            );
        }

        let logged = tracker.update_deck_status(
            &cdj_status,
            Some("MEDIA_A".to_string()),
            Some("STICK_A".to_string()),
            Some("Secret Cue Track".to_string()),
            Some("DJ Headphone".to_string()),
            Some(174.0),
            None,
            Some(300),
            now,
            0.5,
            Some(220.0),
        );
        let track = logged.expect("logged at 20s On-Air");
        assert_eq!(track.title, "Secret Cue Track");
        assert_eq!(track.recording_offset_secs, Some(200.0));
    }

    #[test]
    fn test_degraded_mode_playhead_advance_fallback() {
        let mut tracker = DeckTracker::new();
        let cdj_status = mock_deck_status(2, 202, true, false);
        let now = Utc::now().into();

        for _ in 0..58 {
            assert_eq!(
                tracker.update_deck_status(&cdj_status, None, None, None, None, None, None, None, now, 0.5, None),
                None
            );
        }

        let logged = tracker.update_deck_status(&cdj_status, None, None, None, None, None, None, None, now, 1.0, Some(45.0));
        let t = logged.expect("logged at 30s fallback");
        assert_eq!(t.player_number, 2);
        assert_eq!(t.title, "Track 202");
        assert_eq!(t.recording_offset_secs, Some(45.0));
    }

    #[test]
    fn test_dual_on_air_fallback_from_cdj_flag_and_usb_handover() {
        let mut tracker = DeckTracker::new();
        // No mixer On-Air packet seen, but CDJ 0x89 bit 0x08 says On-Air
        let cdj_a = mock_deck_status(1, 301, true, true);
        let now = Utc::now().into();

        for _ in 0..22 {
            let _ = tracker.update_deck_status(
                &cdj_a,
                Some("USB_A".to_string()),
                Some("Alice".to_string()),
                Some("Intro".to_string()),
                Some("Alice".to_string()),
                Some(174.0),
                Some("8A".to_string()),
                Some(240),
                now,
                1.0,
                Some(10.0),
            );
            let _ = tracker.check_usb_handover(1, now, 1.0, Some(10.0));
        }
        assert_eq!(tracker.active_on_air_media_id.as_deref(), Some("USB_A"));

        // Switch to USB_B on Player 2 -> triggers UsbHandover after 10s On-Air
        let cdj_b = mock_deck_status(2, 401, true, true);
        let mut handover = None;
        for _ in 0..12 {
            let _ = tracker.update_deck_status(
                &cdj_b,
                Some("USB_B".to_string()),
                Some("Bob".to_string()),
                Some("Next".to_string()),
                Some("Bob".to_string()),
                Some(174.0),
                Some("9A".to_string()),
                Some(240),
                now,
                1.0,
                Some(3600.0),
            );
            if let Some(h) = tracker.check_usb_handover(2, now, 1.0, Some(3600.0)) {
                handover = Some(h);
            }
        }
        match handover.expect("should emit UsbHandover") {
            ProDjLogEntry::UsbHandover {
                from_media_id,
                to_media_id,
                recording_offset_secs,
                ..
            } => {
                assert_eq!(from_media_id.as_deref(), Some("USB_A"));
                assert_eq!(to_media_id, "USB_B");
                assert_eq!(recording_offset_secs, Some(3600.0));
            }
            other => panic!("Unexpected log entry: {:?}", other),
        }
    }

    #[test]
    fn test_b2b_clustering_alternating_and_handover() {
        let make = |p, id, mid: &str, mname: &str, ts: &str| ProDjPlayedTrack {
            timestamp_rfc3339: ts.to_string(),
            player_number: p,
            rekordbox_id: Some(id),
            title: format!("Track {}", id),
            artist: mname.to_string(),
            bpm: Some(174.0),
            key: None,
            duration_secs: Some(300),
            usb_media_id: Some(mid.to_string()),
            usb_media_name: Some(mname.to_string()),
            cumulative_on_air_secs: 25.0,
            recording_offset_secs: None,
        };
        let tracks = vec![
            make(1, 1, "STICK_A", "DJ_ALICE", "2026-10-30T23:00:00+01:00"),
            make(2, 2, "STICK_B", "DJ_BOB", "2026-10-30T23:05:00+01:00"),
            make(1, 3, "STICK_A", "DJ_ALICE", "2026-10-30T23:10:00+01:00"),
            make(2, 4, "STICK_B", "DJ_BOB", "2026-10-30T23:15:00+01:00"),
        ];
        let clusters = B2BClusterer::cluster_played_tracks(&tracks, 1800.0);
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].track_count, 4);
        assert_eq!(clusters[0].media_ids.len(), 2);
        assert!(clusters[0].proposed_artist.as_ref().unwrap().contains("b2b"));
    }
}
