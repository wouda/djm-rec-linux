use crate::alsa_capture::{AlsaCapture, SyntheticCapture};
use crate::ambient_capture::{detect_host_capture_device, AmbientCaptureLoop, HangoverTimer};
use crate::flac_writer::{scan_and_repair_orphaned_parts, FlacWriter, StreamMetadata};
use crate::headroom_guard::HeadroomGuard;
use crate::ipc_server::IpcServer;
use crate::mixer_controls::{AlsaMixerController, MixerController};
use crate::preroll_buffer::PrerollBuffer;
use crate::session_log::SessionLog;
use crate::silence_gate::{GateAction, SilenceGate};
use anyhow::Result;
use djm_common::config::AppConfig;
use djm_common::profile::{find_profile_by_usb_id, match_mixer_from_card_id, MixerProfile};
use djm_common::protocol::{ControlCommand, RecordingState, Telemetry};
use rtrb::RingBuffer;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

pub struct AudioEngine {
    config: AppConfig,
    running: Arc<AtomicBool>,
}

impl AudioEngine {
    pub fn new(config: AppConfig, running: Arc<AtomicBool>) -> Self {
        Self { config, running }
    }

    pub async fn run(&mut self, mock_mode: bool) -> Result<()> {
        let output_dir = self.config.storage.resolved_output_dir();
        std::fs::create_dir_all(&output_dir)?;

        // Auto-heal any orphaned .flac.part files on startup
        let _ = scan_and_repair_orphaned_parts(&output_dir);

        let (cmd_tx, mut cmd_rx) = mpsc::channel::<ControlCommand>(32);
        let socket_path = IpcServer::default_socket_path();
        let (ipc, telemetry_tx) = IpcServer::new(socket_path, cmd_tx, self.running.clone());

        // Spawn IPC server
        tokio::spawn(async move {
            if let Err(e) = ipc.run().await {
                error!("IPC server error: {}", e);
            }
        });

        info!("Audio Engine started. Awaiting DJ mixer connection...");

        // Setup ring buffer for real-time audio (100ms capacity)
        let mut sample_rate = 96000u32;
        let ring_capacity = (sample_rate / 10) as usize;
        let (producer, mut consumer) = RingBuffer::<(i32, i32)>::new(ring_capacity);

        // Pre-roll buffer (default 2 seconds in RAM)
        let preroll_capacity = (sample_rate as f64 * self.config.splitting.preroll_buffer_secs) as usize;
        let mut preroll = PrerollBuffer::new(preroll_capacity);

        // Silence gate
        let mut silence_gate = SilenceGate::new(
            self.config.splitting.silence_threshold_dbfs,
            self.config.splitting.wake_threshold_dbfs,
            self.config.splitting.pause_split_timeout_secs,
        );

        // Headroom guard
        let mut headroom_guard = HeadroomGuard::new(
            self.config.gain_and_hardware.auto_headroom_guard,
            -19,
        );

        let mut active_writer: Option<FlacWriter> = None;
        let mut active_log: Option<SessionLog> = None;
        let mut file_start_time = Instant::now();
        let mut segment_index = 1;

        let mut clip_counter = 0u64;
        let xrun_counter = Arc::new(AtomicU64::new(0));
        let ring_overrun_counter = Arc::new(AtomicU64::new(0));
        let mut ring_peak_window: VecDeque<(Instant, u8)> = VecDeque::new();
        let mut peak_l_hold = -9600i16;
        let mut peak_r_hold = -9600i16;
        let mut live_peak_l = -9600i16;
        let mut live_peak_r = -9600i16;
        let mut live_rms_l = -9600i16;
        let mut live_rms_r = -9600i16;
        let mut recent_events: VecDeque<String> = VecDeque::with_capacity(12);

        let push_event = |events: &mut VecDeque<String>, msg: String| {
            if events.len() >= 10 {
                events.pop_front();
            }
            events.push_back(msg);
        };

        let session_id = format!(
            "rec_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        );

        let mut active_card_idx: Option<i32> = None;
        let mut active_mixer_profile: Option<MixerProfile> = None;
        let mut capture_thread_alive = Arc::new(AtomicBool::new(false));
        let mut last_mixer_probe = Instant::now() - Duration::from_secs(10);

        if mock_mode {
            let prof = find_profile_by_usb_id(0x2b73, 0x000a).unwrap();
            sample_rate = prof.native_sample_rate;
            active_mixer_profile = Some(prof);
            silence_gate.set_state(RecordingState::ArmedSilent);
            capture_thread_alive.store(true, Ordering::Relaxed);
            push_event(&mut recent_events, "Mock mode: Simulated Pioneer DJM-900NXS2 active".to_string());

            let synth_running = self.running.clone();
            let mock_producer = producer;
            tokio::task::spawn_blocking(move || {
                let synth = SyntheticCapture::new(48000, synth_running.clone());
                synth.run_continuous(mock_producer, 440.0, 0.4);
            });
        } else {
            silence_gate.set_state(RecordingState::Disconnected);
        }

        // Setup ambient capture if enabled
        let mut ambient_cons_opt = None;
        if self.config.audio.ambient_mic.enabled {
            let ambient_rate = self.config.audio.ambient_mic.sample_rate;
            let (ambient_prod, ambient_cons) = RingBuffer::<(i32, i32)>::new((ambient_rate / 10) as usize);
            ambient_cons_opt = Some(ambient_cons);

            if mock_mode {
                let amb_running = self.running.clone();
                tokio::task::spawn_blocking(move || {
                    let synth = SyntheticCapture::new(ambient_rate, amb_running);
                    synth.run_continuous(ambient_prod, 220.0, 0.2);
                });
                info!("Mock ambient capture initialized");
            } else {
                let ambient_dev_opt = if self.config.audio.ambient_mic.device == "auto" {
                    detect_host_capture_device()
                } else {
                    Some(self.config.audio.ambient_mic.device.clone())
                };

                if let Some(dev_name) = ambient_dev_opt {
                    let amb_running = self.running.clone();
                    let loop_dev = dev_name.clone();
                    std::thread::spawn(move || {
                        let capture_loop = AmbientCaptureLoop::new(&loop_dev, ambient_rate, amb_running);
                        if let Err(e) = capture_loop.run(ambient_prod) {
                            warn!("Ambient capture loop exited: {}", e);
                        }
                    });
                    info!("Ambient host capture initialized on device '{}'", dev_name);
                } else {
                    ambient_cons_opt = None;
                }
            }
        }

        let mut ambient_writer: Option<FlacWriter> = None;
        let mut hangover_timer = HangoverTimer::new(self.config.audio.ambient_mic.post_set_hangover_mins);

        let mut last_telemetry_emit = Instant::now();
        let telemetry_period = Duration::from_millis(25); // 40 Hz telemetry emission
        let mut last_status_log_time = Instant::now();
        let mut last_status_log_mb = 0u64;
        let mut unlogged_clips = 0u64;
        let mut last_clip_log_time = Instant::now();
        let mut was_countdown_active = false;

        while self.running.load(Ordering::Relaxed) {
            // Dynamic USB Mixer Hotplug / Capture Thread Supervision (when not in mock_mode)
            if !mock_mode {
                if active_mixer_profile.is_some() && !capture_thread_alive.load(Ordering::Relaxed) {
                    warn!("DJ mixer capture stream ended or USB disconnected.");
                    if active_writer.is_some() || active_log.is_some() {
                        push_event(&mut recent_events, "DJ mixer disconnected. Finalizing active recording...".to_string());
                    } else {
                        push_event(&mut recent_events, "DJ mixer disconnected.".to_string());
                    }

                    // Safely close and finalize active recording so no data is corrupted
                    if let Some(mut log) = active_log.take() {
                        let dur = file_start_time.elapsed().as_secs();
                        let total_mb = if let Some(ref w) = active_writer { w.total_samples() * 6 / (1024 * 1024) } else { 0 };
                        let peak_db = (peak_l_hold.max(peak_r_hold) as f32) / 100.0;
                        let _ = log.log_stop("Mixer Disconnected (USB Unplugged)", dur, total_mb, peak_db, clip_counter);
                    }
                    if let Some(writer) = active_writer.take() {
                        let p = writer.target_path().to_path_buf();
                        let _ = writer.finalize();
                        push_event(
                            &mut recent_events,
                            format!("Saved: {}", p.file_name().unwrap_or_default().to_string_lossy()),
                        );
                    }
                    if let Some(amb_w) = ambient_writer.take() {
                        let _ = amb_w.finalize();
                    }
                    segment_index += 1;
                    preroll.clear();
                    was_countdown_active = false;

                    active_mixer_profile = None;
                    active_card_idx = None;
                    last_mixer_probe = Instant::now();
                    silence_gate.set_state(RecordingState::Disconnected);
                    live_peak_l = -9600;
                    live_peak_r = -9600;
                    live_rms_l = -9600;
                    live_rms_r = -9600;
                }

                if active_mixer_profile.is_none() && last_mixer_probe.elapsed() >= Duration::from_secs(2) {
                    last_mixer_probe = Instant::now();
                    if let Some((card_idx, prof)) = Self::probe_connected_mixer() {
                        sample_rate = prof.native_sample_rate;
                        let new_cap = (sample_rate / 10) as usize;
                        let (new_prod, new_cons) = RingBuffer::<(i32, i32)>::new(new_cap);

                        let hw_card = format!("hw:{}", card_idx);
                        let mut controller = AlsaMixerController::new(&hw_card);
                        let _ = controller.configure_rec_out(&prof, self.config.audio.djm_mic.include_in_master);
                        let _ = controller.set_capture_pad(&prof, headroom_guard.current_pad());

                        let cap_alive = Arc::new(AtomicBool::new(true));
                        let cap_alive_spawn = cap_alive.clone();
                        let engine_running = self.running.clone();
                        let cap_prof = prof.clone();
                        let hw_dev = format!("hw:{},0", card_idx);
                        let hw_dev_spawn = hw_dev.clone();

                        let (ready_tx, ready_rx) = std::sync::mpsc::channel();

                        let xrun_spawn = xrun_counter.clone();
                        let overrun_spawn = ring_overrun_counter.clone();
                        let spawn_res = std::thread::Builder::new()
                            .name("djm-alsa-capture".to_string())
                            .spawn(move || {
                                let cap = AlsaCapture::new(cap_prof.clone(), &hw_dev_spawn, engine_running.clone())
                                    .with_health_counters(xrun_spawn, overrun_spawn);
                                if let Err(e) = cap.run_capture_loop(new_prod, Some(ready_tx)) {
                                    warn!("ALSA capture on {} exited: {}", hw_dev_spawn, e);
                                }
                                cap_alive_spawn.store(false, Ordering::Relaxed);
                            });

                        match spawn_res {
                            Ok(_) => {
                                match ready_rx.recv_timeout(Duration::from_secs(3)) {
                                    Ok(Ok(())) => {
                                        consumer = new_cons;
                                        capture_thread_alive = cap_alive;
                                        silence_gate.set_state(RecordingState::ArmedSilent);
                                        push_event(
                                            &mut recent_events,
                                            format!(
                                                "Connected {} on {} ({} Hz, {}ch REC OUT {:?}, Pad {} dB)",
                                                prof.name, hw_dev, prof.native_sample_rate, prof.total_channels, prof.rec_out_channels, headroom_guard.current_pad()
                                            ),
                                        );
                                        active_card_idx = Some(card_idx);
                                        active_mixer_profile = Some(prof);
                                    }
                                    Ok(Err(err_msg)) => {
                                        warn!("Failed to initialize audio capture on {}: {}", hw_dev, err_msg);
                                        push_event(
                                            &mut recent_events,
                                            format!("Failed to connect {}: {}", prof.name, err_msg),
                                        );
                                    }
                                    Err(_) => {
                                        warn!("Timed out waiting for audio capture on {}", hw_dev);
                                        push_event(
                                            &mut recent_events,
                                            format!("Connection timeout for {} on {}", prof.name, hw_dev),
                                        );
                                    }
                                }
                            }
                            Err(e) => {
                                warn!("Failed to spawn capture thread for {}: {}", hw_dev, e);
                            }
                        }
                    }
                }
            }

            // Check incoming control commands
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    ControlCommand::Auth(_) => {}
                    ControlCommand::DropBookmark(note) => {
                        let note_str = note.unwrap_or_else(|| "Manual Bookmark".to_string());
                        push_event(&mut recent_events, format!("Bookmark dropped: {}", note_str));
                        if let Some(ref mut logger) = active_log {
                            let _ = logger.log_event("BOOKMARK", &note_str);
                        }
                    }
                    ControlCommand::SplitFile => {
                        if active_writer.is_some() {
                            info!("Manual file split triggered");
                            push_event(&mut recent_events, "Manual file split triggered".to_string());
                            Self::split_active_file(
                                &mut active_writer,
                                &mut ambient_writer,
                                &mut active_log,
                                &output_dir,
                                &active_mixer_profile,
                                &mut segment_index,
                                sample_rate,
                                self.config.audio.ambient_mic.sample_rate,
                                self.config.storage.flac_compression_level,
                                self.config.storage.fsync_interval_secs,
                                &session_id,
                                file_start_time,
                                headroom_guard.current_pad(),
                                headroom_guard.is_enabled(),
                                peak_l_hold.max(peak_r_hold),
                                clip_counter,
                                "Manual Split via Remote/CLI/TUI",
                            )?;
                            file_start_time = Instant::now();
                            last_status_log_time = Instant::now();
                            last_status_log_mb = 0;
                        }
                    }
                    ControlCommand::SetHardwarePad(pad) => {
                        info!("Setting hardware capture pad to {} dB", pad);
                        headroom_guard.set_pad_manual(pad);
                        if let (Some(card_idx), Some(ref prof)) = (active_card_idx, &active_mixer_profile) {
                            let mut controller = AlsaMixerController::new(&format!("hw:{}", card_idx));
                            let _ = controller.set_capture_pad(prof, pad);
                        }
                        push_event(&mut recent_events, format!("Hardware capture pad set to {} dB", pad));
                        if let Some(ref mut logger) = active_log {
                            let _ = logger.log_event("PAD_MANUAL", &format!("Pad set to {} dB", pad));
                        }
                    }
                    ControlCommand::ToggleAutoGuard => {
                        let new_val = !headroom_guard.is_enabled();
                        headroom_guard.set_enabled(new_val);
                        info!("Auto-headroom guard toggled to {}", new_val);
                        push_event(&mut recent_events, format!("Auto-Headroom Guard toggled {}", if new_val { "ON" } else { "OFF" }));
                    }
                    ControlCommand::ResetPeaks => {
                        clip_counter = 0;
                        unlogged_clips = 0;
                        peak_l_hold = -9600;
                        peak_r_hold = -9600;
                        live_peak_l = -9600;
                        live_peak_r = -9600;
                        push_event(&mut recent_events, "Reset peak hold & clip counters".to_string());
                        if let Some(ref mut logger) = active_log {
                            let _ = logger.log_event("RESET_PEAKS", "Peak meters and clip counters reset by user.");
                        }
                    }
                    ControlCommand::OpenPairingWindow => {}
                    ControlCommand::ToggleHotspot => {}
                }
            }

            // Drain audio samples from the SPSC ring buffer
            let mut chunk = Vec::with_capacity(512);
            while let Ok(sample) = consumer.pop() {
                chunk.push(sample);
                if chunk.len() >= 1024 {
                    break;
                }
            }

            if !chunk.is_empty() {
                // Check Auto-Headroom Guard
                if let Some(step_event) = headroom_guard.process_frames(&chunk) {
                    warn!(
                        "Auto-Headroom Guard triggered! Stepped pad from {} dB to {} dB",
                        step_event.old_pad_db, step_event.new_pad_db
                    );
                    if let (Some(card_idx), Some(ref prof)) = (active_card_idx, &active_mixer_profile) {
                        let mut controller = AlsaMixerController::new(&format!("hw:{}", card_idx));
                        let _ = controller.set_capture_pad(prof, step_event.new_pad_db);
                    }
                    push_event(
                        &mut recent_events,
                        format!("Auto-Guard stepped pad from {} dB to {} dB", step_event.old_pad_db, step_event.new_pad_db),
                    );
                    if let Some(ref mut logger) = active_log {
                        let _ = logger.log_event(
                            "AUTO_GUARD_STEP",
                            &format!(
                                "Peak sample {} exceeded threshold. Stepped pad from {} dB to {} dB at frame {}",
                                step_event.peak_sample, step_event.old_pad_db, step_event.new_pad_db, step_event.frame_offset
                            ),
                        );
                    }
                }

                // Process DSP Levels
                let (peak_l, peak_r, rms_l, rms_r, clips) = Self::calculate_dsp_metrics(&chunk);
                if peak_l > peak_l_hold { peak_l_hold = peak_l; }
                if peak_r > peak_r_hold { peak_r_hold = peak_r; }
                live_peak_l = if peak_l >= live_peak_l { peak_l } else { (live_peak_l - 30).max(peak_l).max(-9600) };
                live_peak_r = if peak_r >= live_peak_r { peak_r } else { (live_peak_r - 30).max(peak_r).max(-9600) };
                live_rms_l = rms_l.max(-9600);
                live_rms_r = rms_r.max(-9600);

                if clips > 0 {
                    clip_counter = clip_counter.saturating_add(clips);
                    unlogged_clips = unlogged_clips.saturating_add(clips);

                    if last_clip_log_time.elapsed() >= Duration::from_millis(500) {
                        let peak_l_db = peak_l as f32 / 100.0;
                        let peak_r_db = peak_r as f32 / 100.0;
                        if let Some(ref mut logger) = active_log {
                            let _ = logger.log_clip(unlogged_clips, peak_l_db, peak_r_db, clip_counter);
                        }
                        push_event(
                            &mut recent_events,
                            format!(
                                "⚠️ Digital clip! (+{} sample(s), peak L {:.1}/R {:.1} dBFS, total: {})",
                                unlogged_clips, peak_l_db, peak_r_db, clip_counter
                            ),
                        );
                        unlogged_clips = 0;
                        last_clip_log_time = Instant::now();
                    }
                }

                // Process Silence Gate
                let block_duration = Duration::from_secs_f64(chunk.len() as f64 / sample_rate as f64);
                let gate_action = silence_gate.process_block(&chunk, block_duration);
                let is_countdown_now = silence_gate.is_silence_countdown_active();

                if !was_countdown_active && is_countdown_now {
                    let countdown = silence_gate.silence_countdown_remaining().unwrap_or(self.config.splitting.pause_split_timeout_secs as f32);
                    if let Some(ref mut logger) = active_log {
                        let _ = logger.log_event(
                            "GATE_SILENCE",
                            &format!(
                                "Audio level dropped below silence threshold ({:.1} dBFS). Silence auto-split timer started: {:.0}s remaining.",
                                self.config.splitting.silence_threshold_dbfs,
                                countdown
                            ),
                        );
                    }
                    push_event(&mut recent_events, format!("Audio silent (< {:.1} dBFS): auto-split in {:.0}s", self.config.splitting.silence_threshold_dbfs, countdown));
                    was_countdown_active = true;
                } else if was_countdown_active && !is_countdown_now && gate_action != GateAction::SilenceTimeoutSplit {
                    if let Some(ref mut logger) = active_log {
                        let _ = logger.log_event(
                            "GATE_RESUME",
                            "Audio signal resumed above silence threshold. Silence auto-split timer cancelled.",
                        );
                    }
                    push_event(&mut recent_events, "Audio resumed: silence timer cancelled".to_string());
                    was_countdown_active = false;
                }

                match gate_action {
                    GateAction::WakeToRecord => {
                        info!("Silence gate woke! Audio detected. Starting recording...");
                        hangover_timer.cancel();
                        was_countdown_active = false;
                        let mut writer = Self::create_new_flac_segment(
                            &output_dir,
                            &active_mixer_profile,
                            segment_index,
                            sample_rate,
                            self.config.storage.flac_compression_level,
                            self.config.storage.fsync_interval_secs,
                            "",
                        )?;
                        let start_local = local_iso_string();
                        writer.set_metadata(StreamMetadata {
                            stream_type: "MASTER".to_string(),
                            session_id: session_id.clone(),
                            start_time_utc: start_local.clone(),
                            sample_offset: 0,
                            master_segment_file: None,
                        });

                        // Prepend pre-roll buffer
                        let preroll_audio = preroll.drain_chronological();
                        if !preroll_audio.is_empty() {
                            info!("Prepending {} pre-roll samples to recording", preroll_audio.len());
                            writer.write_interleaved(&preroll_audio)?;
                        }

                        // Write current chunk
                        writer.write_interleaved(&chunk)?;
                        file_start_time = Instant::now();
                        last_status_log_time = Instant::now();
                        last_status_log_mb = 0;

                        let mut log = SessionLog::new(writer.target_path())?;
                        let mixer_name = active_mixer_profile.as_ref().map(|p| p.name).unwrap_or("Pioneer DJ Mixer");
                        let free_gb = Self::get_free_disk_space_tenths(&output_dir) as f32 / 10.0;
                        let _ = log.log_start(
                            writer.target_path(),
                            mixer_name,
                            sample_rate,
                            headroom_guard.current_pad(),
                            headroom_guard.is_enabled(),
                            self.config.storage.flac_compression_level,
                            self.config.storage.fsync_interval_secs,
                            free_gb,
                        );

                        let fname = writer
                            .target_path()
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        let _ = log.log_event(
                            "GATE_WAKE",
                            &format!(
                                "Silence gate woke! Audio detected above wake threshold ({:.1} dBFS). Target file: {}. Pre-roll samples: {}.",
                                self.config.splitting.wake_threshold_dbfs,
                                fname,
                                preroll_audio.len()
                            ),
                        );

                        // Start ambient stream if available. Rotate ambient writer whenever a master segment opens.
                        if ambient_cons_opt.is_some() {
                            if let Some(old_amb) = ambient_writer.take() {
                                let _ = old_amb.finalize();
                            }
                            if let Ok(mut amb_w) = Self::create_new_flac_segment(
                                &output_dir,
                                &active_mixer_profile,
                                segment_index,
                                self.config.audio.ambient_mic.sample_rate,
                                self.config.storage.flac_compression_level,
                                self.config.storage.fsync_interval_secs,
                                "ambient",
                            ) {
                                amb_w.set_metadata(StreamMetadata {
                                    stream_type: "AMBIENT".to_string(),
                                    session_id: session_id.clone(),
                                    start_time_utc: start_local.clone(),
                                    sample_offset: 0,
                                    master_segment_file: Some(fname.clone()),
                                });
                                let _ = log.log_stream_opened("AMBIENT", amb_w.target_path(), self.config.audio.ambient_mic.sample_rate, 0);
                                ambient_writer = Some(amb_w);
                            }
                        }

                        push_event(&mut recent_events, format!("Recording started: {}", fname));

                        active_writer = Some(writer);
                        active_log = Some(log);
                        Self::set_system_power_profile_async("performance");
                    }
                    GateAction::SilenceTimeoutSplit => {
                        info!("Silence timeout reached. Closing current recording segment...");
                        was_countdown_active = false;
                        push_event(&mut recent_events, "Silence timeout reached: segment closed & finalized".to_string());
                        Self::set_system_power_profile_async("balanced");
                        if let Some(mut log) = active_log.take() {
                            let dur = file_start_time.elapsed().as_secs();
                            let total_mb = if let Some(ref w) = active_writer { w.total_samples() * 6 / (1024 * 1024) } else { 0 };
                            let peak_db = (peak_l_hold.max(peak_r_hold) as f32) / 100.0;
                            let _ = log.log_stop("Silence Timeout Gate", dur, total_mb, peak_db, clip_counter);
                        }
                        if let Some(writer) = active_writer.take() {
                            let _ = writer.finalize();
                        }
                        if ambient_writer.is_some() {
                            hangover_timer.start();
                        }
                        segment_index += 1;
                    }
                    GateAction::None => {
                        if silence_gate.state() == RecordingState::ArmedSilent {
                            preroll.push_block(&chunk);
                        } else if silence_gate.state() == RecordingState::Recording {
                            if let Some(ref mut writer) = active_writer {
                                writer.write_interleaved(&chunk)?;

                                // Check max segment duration rollover
                                if self.config.splitting.max_segment_duration_mins > 0 {
                                    let max_dur = Duration::from_secs(
                                        self.config.splitting.max_segment_duration_mins as u64 * 60,
                                    );
                                    if file_start_time.elapsed() >= max_dur {
                                        info!("Max segment duration reached. Performing zero-gap rollover...");
                                        push_event(&mut recent_events, "Max duration reached: zero-gap segment rollover".to_string());
                                        Self::split_active_file(
                                            &mut active_writer,
                                            &mut ambient_writer,
                                            &mut active_log,
                                            &output_dir,
                                            &active_mixer_profile,
                                            &mut segment_index,
                                            sample_rate,
                                            self.config.audio.ambient_mic.sample_rate,
                                            self.config.storage.flac_compression_level,
                                            self.config.storage.fsync_interval_secs,
                                            &session_id,
                                            file_start_time,
                                            headroom_guard.current_pad(),
                                            headroom_guard.is_enabled(),
                                            peak_l_hold.max(peak_r_hold),
                                            clip_counter,
                                            "Max Segment Duration Rollover",
                                        )?;
                                        file_start_time = Instant::now();
                                        last_status_log_time = Instant::now();
                                        last_status_log_mb = 0;
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }

            // Drain ambient audio samples
            if let Some(ref mut amb_cons) = ambient_cons_opt {
                let mut amb_chunk = Vec::with_capacity(512);
                while let Ok(sample) = amb_cons.pop() {
                    amb_chunk.push(sample);
                    if amb_chunk.len() >= 1024 {
                        break;
                    }
                }
                if !amb_chunk.is_empty() {
                    if let Some(ref mut amb_w) = ambient_writer {
                        let _ = amb_w.write_interleaved(&amb_chunk);
                    }
                }
            }

            // Check if ambient hangover timer has expired
            if hangover_timer.is_active() && hangover_timer.is_expired() {
                info!(
                    "Ambient hangover duration ({} mins) expired. Closing ambient stream.",
                    self.config.audio.ambient_mic.post_set_hangover_mins
                );
                if let Some(amb_w) = ambient_writer.take() {
                    let total_s = amb_w.total_samples();
                    let p = amb_w.target_path().to_path_buf();
                    let _ = amb_w.finalize();
                    if let Some(ref mut l) = active_log {
                        let _ = l.log_stream_finalized("AMBIENT", &p, total_s);
                    }
                }
            }

            // Emit Telemetry at periodic interval
            if last_telemetry_emit.elapsed() >= telemetry_period {
                let duration_secs = if active_writer.is_some() {
                    file_start_time.elapsed().as_secs() as u32
                } else {
                    0
                };

                let file_size_mb = if let Some(ref writer) = active_writer {
                    (writer.total_samples() * 6 / (1024 * 1024)) as u16
                } else {
                    0
                };

                // Periodic detailed progress updates to session log (every 30s or every 20 MB)
                let free_disk_tenths = Self::get_free_disk_space_tenths(&output_dir);
                if let Some(ref mut logger) = active_log {
                    let now = Instant::now();
                    let current_mb = file_size_mb as u64;
                    if now.duration_since(last_status_log_time) >= Duration::from_secs(30)
                        || (current_mb >= last_status_log_mb + 20 && now.duration_since(last_status_log_time) >= Duration::from_secs(10))
                    {
                        last_status_log_time = now;
                        last_status_log_mb = current_mb;
                        let dur = file_start_time.elapsed().as_secs();
                        let peak_l_db = live_peak_l as f32 / 100.0;
                        let peak_r_db = live_peak_r as f32 / 100.0;
                        let rms_l_db = live_rms_l as f32 / 100.0;
                        let rms_r_db = live_rms_r as f32 / 100.0;
                        let free_gb = free_disk_tenths as f32 / 10.0;
                        let _ = logger.log_progress(
                            current_mb,
                            dur,
                            peak_l_db,
                            peak_r_db,
                            rms_l_db,
                            rms_r_db,
                            clip_counter,
                            headroom_guard.current_pad(),
                            free_gb,
                        );
                    }
                }

                let ring_fill_pct = if ring_capacity > 0 {
                    ((consumer.slots() as f64 / ring_capacity as f64) * 100.0)
                        .round()
                        .clamp(0.0, 100.0) as u8
                } else {
                    0
                };
                let now_inst = Instant::now();
                ring_peak_window.push_back((now_inst, ring_fill_pct));
                while let Some(&(ts, _)) = ring_peak_window.front() {
                    if now_inst.duration_since(ts) > Duration::from_secs(5) {
                        ring_peak_window.pop_front();
                    } else {
                        break;
                    }
                }
                let ring_peak_pct = ring_peak_window
                    .iter()
                    .map(|&(_, pct)| pct)
                    .max()
                    .unwrap_or(ring_fill_pct);

                let telemetry = Telemetry {
                    state: silence_gate.state(),
                    hw_pad_db: headroom_guard.current_pad(),
                    auto_guard_active: headroom_guard.is_enabled(),
                    silence_countdown_active: silence_gate.is_silence_countdown_active(),
                    peak_l_centi_db: live_peak_l.max(-9600),
                    peak_r_centi_db: live_peak_r.max(-9600),
                    rms_l_centi_db: live_rms_l.max(-9600),
                    rms_r_centi_db: live_rms_r.max(-9600),
                    clip_count: clip_counter,
                    active_file_duration_secs: duration_secs,
                    active_file_size_mb: file_size_mb,
                    free_disk_gb_tenths: free_disk_tenths,
                    mixer_model: active_mixer_profile
                        .as_ref()
                        .map(|p| p.name.to_string())
                        .unwrap_or_else(|| "No Mixer".to_string()),
                    sample_rate,
                    active_filename: active_writer.as_ref().map(|w| {
                        w.target_path()
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string()
                    }),
                    pause_countdown_secs: silence_gate.silence_countdown_remaining(),
                    recent_logs: recent_events.iter().cloned().collect(),
                    prodj: None,
                    xrun_count: xrun_counter.load(Ordering::Relaxed),
                    ring_overrun_count: ring_overrun_counter.load(Ordering::Relaxed),
                    ring_buffer_fill_pct: ring_fill_pct,
                    ring_buffer_peak_pct: ring_peak_pct,
                };

                let _ = telemetry_tx.send(telemetry);
                last_telemetry_emit = Instant::now();
            }
        }

        // Clean shutdown: finalize open session log and FLAC file
        if let Some(mut log) = active_log.take() {
            let dur = file_start_time.elapsed().as_secs();
            let total_mb = if let Some(ref w) = active_writer {
                w.total_samples() * 6 / (1024 * 1024)
            } else {
                0
            };
            let peak_db = (peak_l_hold.max(peak_r_hold) as f32) / 100.0;
            let _ = log.log_stop("Daemon Shutdown", dur, total_mb, peak_db, clip_counter);
        }
        if let Some(writer) = active_writer.take() {
            let _ = writer.finalize();
        }
        if let Some(amb_w) = ambient_writer.take() {
            let _ = amb_w.finalize();
        }

        Self::set_system_power_profile_async("balanced");
        info!("Audio Engine shutdown complete.");
        Ok(())
    }

    fn set_system_power_profile_async(profile: &'static str) {
        std::thread::spawn(move || {
            let _ = std::process::Command::new("powerprofilesctl")
                .args(["set", profile])
                .output();
        });
    }

    fn calculate_dsp_metrics(samples: &[(i32, i32)]) -> (i16, i16, i16, i16, u64) {
        let mut max_l = 0i32;
        let mut max_r = 0i32;
        let mut sum_sq_l = 0.0f64;
        let mut sum_sq_r = 0.0f64;
        let mut clips = 0u64;

        const CLIP_THRESHOLD: i32 = 8_388_600; // >= 0 dBFS in 24-bit

        for &(l, r) in samples {
            let abs_l = l.abs();
            let abs_r = r.abs();
            if abs_l > max_l { max_l = abs_l; }
            if abs_r > max_r { max_r = abs_r; }
            if abs_l >= CLIP_THRESHOLD || abs_r >= CLIP_THRESHOLD {
                clips = clips.saturating_add(1);
            }

            let fl = l as f64 / 8_388_607.0;
            let fr = r as f64 / 8_388_607.0;
            sum_sq_l += fl * fl;
            sum_sq_r += fr * fr;
        }

        let peak_l_cdb = Self::amp_to_centi_db(max_l);
        let peak_r_cdb = Self::amp_to_centi_db(max_r);

        let n = samples.len().max(1) as f64;
        let rms_l = (sum_sq_l / n).sqrt().max(1e-9);
        let rms_r = (sum_sq_r / n).sqrt().max(1e-9);
        let rms_l_cdb = (2000.0 * rms_l.log10()) as i16;
        let rms_r_cdb = (2000.0 * rms_r.log10()) as i16;

        (peak_l_cdb, peak_r_cdb, rms_l_cdb, rms_r_cdb, clips)
    }

    fn amp_to_centi_db(amp: i32) -> i16 {
        if amp <= 0 {
            -14400
        } else {
            let ratio = amp as f64 / 8_388_607.0;
            (2000.0 * ratio.max(1e-9).log10()) as i16
        }
    }

    fn probe_connected_mixer() -> Option<(i32, MixerProfile)> {
        // Scans ALSA cards for Pioneer/AlphaTheta DJ mixers
        if let Ok(cards) = alsa::card::Iter::new().collect::<Result<Vec<_>, _>>() {
            for card in cards {
                let idx = card.get_index();
                let name = card.get_name().unwrap_or_default();
                let longname = card.get_longname().unwrap_or_default();
                if let Some(prof) = match_mixer_from_card_id(&name).or_else(|| match_mixer_from_card_id(&longname)) {
                    info!("Detected connected DJ mixer: {} (card {})", prof.name, idx);
                    return Some((idx, prof));
                }
            }
        }
        None
    }

    fn create_new_flac_segment(
        output_dir: &Path,
        profile: &Option<MixerProfile>,
        segment_index: usize,
        sample_rate: u32,
        compression_level: u32,
        sync_interval_secs: u64,
        suffix: &str,
    ) -> Result<FlacWriter> {
        let mixer_name = profile
            .as_ref()
            .map(|p| p.name.replace(' ', "_"))
            .unwrap_or_else(|| "DJM".to_string());

        let timestamp = local_date_time_string();
        let filename = if suffix.is_empty() {
            format!("{}_{}_pt{:02}.flac", mixer_name, timestamp, segment_index)
        } else {
            format!("{}_{}_pt{:02}_{}.flac", mixer_name, timestamp, segment_index, suffix)
        };
        let target_path = output_dir.join(filename);

        FlacWriter::new(&target_path, sample_rate, compression_level, sync_interval_secs)
    }

    #[allow(clippy::too_many_arguments)]
    fn split_active_file(
        writer: &mut Option<FlacWriter>,
        ambient_writer: &mut Option<FlacWriter>,
        log: &mut Option<SessionLog>,
        output_dir: &Path,
        profile: &Option<MixerProfile>,
        segment_index: &mut usize,
        sample_rate: u32,
        ambient_rate: u32,
        compression_level: u32,
        sync_interval_secs: u64,
        session_id: &str,
        file_start_time: Instant,
        current_pad: i8,
        auto_guard: bool,
        peak_hold: i16,
        clips: u64,
        reason: &str,
    ) -> Result<()> {
        let dur = file_start_time.elapsed().as_secs();
        let total_mb = if let Some(ref w) = writer {
            w.total_samples() * 6 / (1024 * 1024)
        } else {
            0
        };
        let peak_db = (peak_hold as f32) / 100.0;

        if let Some(mut old_log) = log.take() {
            let _ = old_log.log_stop(reason, dur, total_mb, peak_db, clips);
        }
        if let Some(old_writer) = writer.take() {
            // Offload old file finalization asynchronously so new file starts on next sample without dropping frames
            tokio::task::spawn_blocking(move || {
                let _ = old_writer.finalize();
            });
        }
        if let Some(old_amb) = ambient_writer.take() {
            tokio::task::spawn_blocking(move || {
                let _ = old_amb.finalize();
            });
        }

        *segment_index += 1;
        let mut new_writer = Self::create_new_flac_segment(
            output_dir,
            profile,
            *segment_index,
            sample_rate,
            compression_level,
            sync_interval_secs,
            "",
        )?;
        let start_local = local_iso_string();
        new_writer.set_metadata(StreamMetadata {
            stream_type: "MASTER".to_string(),
            session_id: session_id.to_string(),
            start_time_utc: start_local.clone(),
            sample_offset: 0,
            master_segment_file: None,
        });

        let mut new_log = SessionLog::new(new_writer.target_path())?;
        let mixer_name = profile.as_ref().map(|p| p.name).unwrap_or("Pioneer DJ Mixer");
        let free_gb = Self::get_free_disk_space_tenths(output_dir) as f32 / 10.0;
        let _ = new_log.log_start(
            new_writer.target_path(),
            mixer_name,
            sample_rate,
            current_pad,
            auto_guard,
            compression_level,
            sync_interval_secs,
            free_gb,
        );
        let _ = new_log.log_event(
            "SEGMENT_SPLIT",
            &format!("Segment pt{:02} opened following split (Reason: {})", segment_index, reason),
        );

        if ambient_rate > 0 {
            if let Ok(mut new_amb) = Self::create_new_flac_segment(
                output_dir,
                profile,
                *segment_index,
                ambient_rate,
                compression_level,
                sync_interval_secs,
                "ambient",
            ) {
                let master_fname = new_writer
                    .target_path()
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                new_amb.set_metadata(StreamMetadata {
                    stream_type: "AMBIENT".to_string(),
                    session_id: session_id.to_string(),
                    start_time_utc: start_local,
                    sample_offset: 0,
                    master_segment_file: Some(master_fname),
                });
                let _ = new_log.log_stream_opened("AMBIENT", new_amb.target_path(), ambient_rate, 0);
                *ambient_writer = Some(new_amb);
            }
        }

        *writer = Some(new_writer);
        *log = Some(new_log);

        Ok(())
    }

    fn get_free_disk_space_tenths(dir: &Path) -> u16 {
        // Simple statvfs wrapper for remaining disk space
        if let Ok(c_path) = std::ffi::CString::new(dir.to_string_lossy().as_bytes()) {
            unsafe {
                let mut stat: nix::libc::statvfs = std::mem::zeroed();
                if nix::libc::statvfs(c_path.as_ptr(), &mut stat) == 0 {
                    let free_bytes = stat.f_bavail as u64 * stat.f_frsize as u64;
                    let free_gb = free_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                    return (free_gb * 10.0).clamp(0.0, 65535.0) as u16;
                }
            }
        }
        1000 // default ~100.0 GB
    }
}

fn local_date_time_string() -> String {
    let now = std::time::SystemTime::now();
    let duration = now.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let time_t = duration.as_secs() as nix::libc::time_t;

    let mut tm: nix::libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        nix::libc::localtime_r(&time_t, &mut tm);
    }

    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

fn local_iso_string() -> String {
    let now = std::time::SystemTime::now();
    let duration = now.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let time_t = duration.as_secs() as nix::libc::time_t;
    let millis = duration.subsec_millis();

    let mut tm: nix::libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        nix::libc::localtime_r(&time_t, &mut tm);
    }

    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        millis
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_calculate_dsp_metrics_large_clip_count() {
        // Create 70,000 samples exceeding CLIP_THRESHOLD (8_388_600)
        let samples = vec![(8_388_607, 8_388_607); 70_000];
        let (peak_l, peak_r, _, _, clips) = AudioEngine::calculate_dsp_metrics(&samples);

        assert_eq!(clips, 70_000u64);
        assert!(clips > u16::MAX as u64);
        assert_eq!(peak_l, 0); // 0 centi-dBFS
        assert_eq!(peak_r, 0);
    }
}
