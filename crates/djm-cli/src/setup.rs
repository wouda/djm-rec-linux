use anyhow::Result;
use djm_common::config::AppConfig;
use std::fs;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

pub struct ApplianceSetup;

impl ApplianceSetup {
    pub const PACKAGES: &'static [&'static str] = &[
        "alsa-lib",
        "alsa-utils",
        "flac",
        "pipewire",
        "networkmanager",
        "avahi",
        "ffmpeg",
    ];

    pub fn run_setup(dry_run: bool) -> Result<()> {
        info!("Running djm-box CachyOS / Arch Linux appliance setup...");

        // 1. Check system packages
        Self::check_packages();

        // 2. Check audio analysis & rendering tooling (ffmpeg / ffprobe)
        Self::check_audio_tooling();

        // 2. Initialize configuration file with random auth token
        Self::setup_config(dry_run)?;

        // 3. Install user systemd services
        Self::install_systemd_user_services(dry_run)?;

        // 4. Install binaries to ~/.cargo/bin so systemd can run them
        Self::install_binaries(dry_run)?;

        // 5. Install WirePlumber pro-audio rules
        Self::install_wireplumber_rules(dry_run)?;

        // 6. Check and configure laptop lid-switch & power management
        Self::check_and_configure_power_and_lid(dry_run)?;

        info!("Appliance setup completed successfully!");
        Ok(())
    }

    fn check_packages() {
        info!("Checking required system dependencies: {:?}", Self::PACKAGES);
        let mut missing = Vec::new();

        for pkg in Self::PACKAGES {
            let status = std::process::Command::new("pacman")
                .args(["-Q", pkg])
                .output();

            match status {
                Ok(output) if output.status.success() => {
                    info!("  ✓ {} is installed", pkg);
                }
                _ => {
                    warn!("  ✗ {} is missing", pkg);
                    missing.push(*pkg);
                }
            }
        }

        if !missing.is_empty() {
            warn!(
                "Some dependencies are not installed. You can install them with:\n  yay -S --needed {}",
                missing.join(" ")
            );
        }
    }

    pub fn check_audio_tooling() {
        let ffmpeg_status = std::process::Command::new("ffmpeg")
            .arg("-version")
            .output();
        let ffprobe_status = std::process::Command::new("ffprobe")
            .arg("-version")
            .output();

        match (ffmpeg_status, ffprobe_status) {
            (Ok(f), Ok(p)) if f.status.success() && p.status.success() => {
                info!("  ✓ ffmpeg and ffprobe are available for studio analysis and rendering");
            }
            _ => {
                warn!("  ✗ ffmpeg or ffprobe is missing or not executable! Audio quality analysis and studio rendering will be unavailable until installed. Install with: sudo pacman -S ffmpeg");
            }
        }
    }

    pub fn setup_config(dry_run: bool) -> Result<PathBuf> {
        let config_path = AppConfig::default_config_path();
        if config_path.exists() {
            info!("Existing configuration found at {}", config_path.display());
            if let Ok(existing) = AppConfig::load_or_create(&config_path) {
                if existing.audio.ambient_mic.enabled {
                    info!("  ℹ Note: Your existing config has [audio.ambient_mic].enabled = true (new installs default to false to save ~35% disk space). Edit {} to disable if unused.", config_path.display());
                }
            }
            return Ok(config_path);
        }

        info!("Creating initial configuration file at {}", config_path.display());
        if !dry_run {
            let _ = AppConfig::load_or_create(&config_path)?;
            // Set 0600 permissions
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let perms = fs::Permissions::from_mode(0o600);
                let _ = fs::set_permissions(&config_path, perms);
            }
        }
        Ok(config_path)
    }

    pub fn generate_daemon_service() -> &'static str {
        r#"[Unit]
Description=djm-box Core DJ Mixer Audio Recording Daemon
After=sound.target
BindsTo=sound.target

[Service]
Type=simple
ExecStart=%h/.cargo/bin/djm-daemon
Restart=always
RestartSec=1
CPUSchedulingPolicy=fifo
CPUSchedulingPriority=80
LimitRTPRIO=95
LimitMEMLOCK=infinity
Environment="RUST_LOG=info"

[Install]
WantedBy=default.target
"#
    }

    pub fn generate_remote_service() -> &'static str {
        r#"[Unit]
Description=djm-box Web Remote Bridge & Hotspot Service
After=djm-box-daemon.service NetworkManager.service
Wants=djm-box-daemon.service

[Service]
Type=simple
ExecStart=%h/.cargo/bin/djm-remote
Restart=always
RestartSec=3
Environment="RUST_LOG=info"

[Install]
WantedBy=default.target
"#
    }

    pub fn generate_prodj_service() -> &'static str {
        r#"[Unit]
Description=djm-box Pioneer Pro DJ Link Telemetry Daemon
After=network.target
Wants=network.target

[Service]
Type=simple
ExecStart=%h/.cargo/bin/djm-prodj
Restart=always
RestartSec=3
Environment="RUST_LOG=info"

[Install]
WantedBy=default.target
"#
    }

    pub fn generate_sync_service() -> &'static str {
        r#"[Unit]
Description=djm-box Fault-Isolated Cloud Auto-Upload & Disk Retention Service
After=network-online.target djm-box-daemon.service
Wants=network-online.target

[Service]
Type=simple
ExecStart=%h/.cargo/bin/djm-box cloud daemon
Restart=always
RestartSec=10
Nice=19
IOSchedulingClass=idle
CPUQuota=25%
Environment="RUST_LOG=info"

[Install]
WantedBy=default.target
"#
    }

    pub fn install_systemd_user_services(dry_run: bool) -> Result<()> {
        let user_systemd_dir = if let Some(home) = std::env::var_os("HOME") {
            PathBuf::from(home).join(".config/systemd/user")
        } else {
            PathBuf::from("/etc/systemd/user")
        };

        let daemon_path = user_systemd_dir.join("djm-box-daemon.service");
        let remote_path = user_systemd_dir.join("djm-box-remote.service");
        let prodj_path = user_systemd_dir.join("djm-box-prodj.service");
        let sync_path = user_systemd_dir.join("djm-box-sync.service");

        info!("Installing systemd user service: {}", daemon_path.display());
        info!("Installing systemd user service: {}", remote_path.display());
        info!("Installing systemd user service: {}", prodj_path.display());
        info!("Installing systemd user service: {}", sync_path.display());

        if !dry_run {
            fs::create_dir_all(&user_systemd_dir)?;
            fs::write(&daemon_path, Self::generate_daemon_service())?;
            fs::write(&remote_path, Self::generate_remote_service())?;
            fs::write(&prodj_path, Self::generate_prodj_service())?;
            fs::write(&sync_path, Self::generate_sync_service())?;
        }

        Ok(())
    }

    pub fn install_binaries(dry_run: bool) -> Result<()> {
        let cargo_bin_dir = if let Some(home) = std::env::var_os("HOME") {
            PathBuf::from(home).join(".cargo/bin")
        } else {
            PathBuf::from("/usr/local/bin")
        };

        let current_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));

        let bins = ["djm-daemon", "djm-remote", "djm-box", "djm-tui", "djm-prodj"];
        info!("Installing binaries to {}", cargo_bin_dir.display());

        if !dry_run {
            fs::create_dir_all(&cargo_bin_dir)?;
            for bin_name in &bins {
                let mut src = current_dir.join(bin_name);
                if !src.exists() {
                    if let Ok(canon) = current_dir.canonicalize() {
                        let rel = canon.join("../release").join(bin_name);
                        let dbg = canon.join("../debug").join(bin_name);
                        if rel.exists() {
                            src = rel;
                        } else if dbg.exists() {
                            src = dbg;
                        }
                    }
                }

                if src.exists() {
                    let dest = cargo_bin_dir.join(bin_name);
                    let same_file = src == dest
                        || (dest.exists()
                            && src.canonicalize().ok() == dest.canonicalize().ok()
                            && src.canonicalize().is_ok());

                    if same_file {
                        info!("  ✓ {} is already up-to-date at {}", bin_name, dest.display());
                        continue;
                    }

                    let tmp_dest = cargo_bin_dir.join(format!(".{}.tmp", bin_name));
                    let _ = fs::remove_file(&tmp_dest);
                    fs::copy(&src, &tmp_dest)?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&tmp_dest, fs::Permissions::from_mode(0o755));
                    }
                    fs::rename(&tmp_dest, &dest)?;
                    info!("  ✓ Installed {} -> {}", src.display(), dest.display());
                }
            }

            // Reload user systemd daemon
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .status();
        }

        Ok(())
    }

    pub fn generate_wireplumber_rule() -> &'static str {
        r#"monitor.alsa.rules = [
  {
    matches = [
      { device.vendor.id = "0x08e4" },
      { device.vendor.id = "0x2b73" }
    ]
    actions = {
      update-props = {
        device.disabled = true
      }
    }
  }
]
"#
    }

    pub fn install_wireplumber_rules(dry_run: bool) -> Result<()> {
        let rule = Self::generate_wireplumber_rule();

        if let Some(home) = std::env::var_os("HOME") {
            let wp_dir = PathBuf::from(home).join(".config/wireplumber/wireplumber.conf.d");
            let wp_file = wp_dir.join("51-djm-pro-audio.conf");
            info!("Installing WirePlumber rules: {}", wp_file.display());
            if !dry_run {
                fs::create_dir_all(&wp_dir)?;
                fs::write(&wp_file, rule)?;
                let _ = std::process::Command::new("systemctl")
                    .args(["--user", "restart", "wireplumber"])
                    .status();
            }
        }

        let is_root = unsafe {
            extern "C" {
                fn geteuid() -> u32;
            }
            geteuid() == 0
        };

        if is_root {
            let sys_wp_dir = PathBuf::from("/etc/wireplumber/wireplumber.conf.d");
            let sys_wp_file = sys_wp_dir.join("51-djm-pro-audio.conf");
            info!("Installing system WirePlumber rules: {}", sys_wp_file.display());
            if !dry_run {
                fs::create_dir_all(&sys_wp_dir)?;
                fs::write(&sys_wp_file, rule)?;
            }
        }

        Ok(())
    }

    pub fn generate_udev_rules() -> &'static str {
        r#"# Pioneer Corporation DJ Mixers (Vendor 08e4)
ACTION=="add", SUBSYSTEM=="sound", ATTRS{idVendor}=="08e4", TAG+="systemd", ENV{SYSTEMD_USER_WANTS}="djm-box-daemon.service"

# AlphaTheta / Pioneer DJ Corporation Mixers (Vendor 2b73)
ACTION=="add", SUBSYSTEM=="sound", ATTRS{idVendor}=="2b73", TAG+="systemd", ENV{SYSTEMD_USER_WANTS}="djm-box-daemon.service"
"#
    }

    pub fn generate_logind_config() -> &'static str {
        r#"[Login]
# Keep audio recording alive when closing the laptop lid in the DJ booth
HandleLidSwitch=ignore
HandleLidSwitchExternalPower=ignore
HandleLidSwitchDocked=ignore
"#
    }

    pub fn check_and_configure_power_and_lid(dry_run: bool) -> Result<()> {
        let udev_path = Path::new("/etc/udev/rules.d/99-djm-box.rules");
        let logind_dir = Path::new("/etc/systemd/logind.conf.d");
        let logind_path = logind_dir.join("djm-appliance.conf");

        let local_dir = if let Some(home) = std::env::var_os("HOME") {
            PathBuf::from(home).join(".config/djm-box/system")
        } else {
            PathBuf::from("/tmp/djm-box-system")
        };

        if !dry_run {
            fs::create_dir_all(&local_dir)?;
            fs::write(local_dir.join("99-djm-box.rules"), Self::generate_udev_rules())?;
            fs::write(local_dir.join("djm-appliance.conf"), Self::generate_logind_config())?;

            let is_root = unsafe {
                extern "C" { fn geteuid() -> u32; }
                geteuid() == 0
            };

            let logind_installed = logind_path.exists() && fs::read_to_string(&logind_path)
                .map(|c| c.contains("HandleLidSwitch=ignore"))
                .unwrap_or(false);
            let udev_installed = udev_path.exists();

            if is_root {
                if !udev_installed {
                    if let Some(p) = udev_path.parent() { fs::create_dir_all(p)?; }
                    fs::write(udev_path, Self::generate_udev_rules())?;
                    let _ = std::process::Command::new("udevadm").args(["control", "--reload-rules"]).status();
                }
                if !logind_installed {
                    fs::create_dir_all(logind_dir)?;
                    fs::write(&logind_path, Self::generate_logind_config())?;
                    // Note: We do NOT restart systemd-logind here, as restarting logind kills active Wayland/X11 sessions.
                }
                info!("  ✓ Root access: Installed /etc/udev and /etc/systemd/logind configurations directly.");
            } else if !logind_installed || !udev_installed {
                // Try passwordless sudo or notify
                let sudo_available = std::process::Command::new("sudo")
                    .args(["-n", "true"])
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);

                if sudo_available {
                    info!("Elevated sudo access detected, automatically installing appliance system configurations...");
                    let _ = std::process::Command::new("sudo")
                        .args(["mkdir", "-p", "/etc/systemd/logind.conf.d", "/etc/udev/rules.d"])
                        .status();
                    let _ = std::process::Command::new("sudo")
                        .args(["cp", &local_dir.join("99-djm-box.rules").to_string_lossy(), "/etc/udev/rules.d/99-djm-box.rules"])
                        .status();
                    let _ = std::process::Command::new("sudo")
                        .args(["cp", &local_dir.join("djm-appliance.conf").to_string_lossy(), "/etc/systemd/logind.conf.d/djm-appliance.conf"])
                        .status();
                    let _ = std::process::Command::new("sudo").args(["udevadm", "control", "--reload-rules"]).status();
                    // Do NOT restart systemd-logind here to avoid terminating active graphical desktop sessions
                    info!("  ✓ Installed /etc/systemd/logind.conf.d/djm-appliance.conf (lid protection active after next reboot/login)");
                    info!("  ✓ Installed /etc/udev/rules.d/99-djm-box.rules and reloaded udev rules");
                } else {
                    warn!("  ⚠ System lid-switch or udev rules not yet installed in /etc.");
                    info!("To protect against laptop sleep when closing the lid, run:");
                    info!("  sudo cp {} /etc/udev/rules.d/99-djm-box.rules", local_dir.join("99-djm-box.rules").display());
                    info!("  sudo mkdir -p /etc/systemd/logind.conf.d");
                    info!("  sudo cp {} /etc/systemd/logind.conf.d/djm-appliance.conf", local_dir.join("djm-appliance.conf").display());
                    info!("  sudo udevadm control --reload-rules");
                }
            } else {
                info!("  ✓ Laptop lid-switch inhibitor is active in /etc/systemd/logind.conf.d/djm-appliance.conf");
                info!("  ✓ Pioneer & AlphaTheta udev rules are active in /etc/udev/rules.d/99-djm-box.rules");
            }

            // Check powerprofilesctl
            if let Ok(output) = std::process::Command::new("powerprofilesctl").arg("get").output() {
                if let Ok(profile) = String::from_utf8(output.stdout) {
                    info!("  ✓ System power profile detected: [{}] (automatic performance profile active during recording)", profile.trim());
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rules_content() {
        let udev = ApplianceSetup::generate_udev_rules();
        assert!(udev.contains("08e4"));
        assert!(udev.contains("2b73"));

        let logind = ApplianceSetup::generate_logind_config();
        assert!(logind.contains("HandleLidSwitch=ignore"));

        let daemon_svc = ApplianceSetup::generate_daemon_service();
        assert!(daemon_svc.contains("CPUSchedulingPolicy=fifo"));
        assert!(daemon_svc.contains("CPUSchedulingPriority=80"));

        let wp = ApplianceSetup::generate_wireplumber_rule();
        assert!(wp.contains("device.disabled = true"));

        let remote_svc = ApplianceSetup::generate_remote_service();
        assert!(remote_svc.contains("NetworkManager.service"));
        assert!(!remote_svc.contains("bluetooth.service"));

        let prodj_svc = ApplianceSetup::generate_prodj_service();
        assert!(prodj_svc.contains("djm-prodj"));
        assert!(prodj_svc.contains("network.target"));

        // Verify ffmpeg is in required setup packages
        assert!(ApplianceSetup::PACKAGES.contains(&"ffmpeg"));
    }
}
