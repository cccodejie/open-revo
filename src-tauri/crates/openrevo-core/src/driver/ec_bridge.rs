use parking_lot::Mutex;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use crate::driver::wmi_ec;
use crate::system::power::battery::{self, ChargeThresholds};
use crate::system::process;

#[derive(Clone, Debug)]
pub struct HardwareStateCache {
    pub power_mode: u8,
    pub fan_boost: bool,
    pub battery_limit: u8,
    /// Level (%) at which the EC resumes charging for `battery_limit`.
    pub battery_charge_start: u8,
    /// The active window is a user-saved one, so the poller reads it back verbatim.
    pub battery_window_custom: bool,
    pub cpu_fan_rpm: u16,
    pub gpu_fan_rpm: u16,
    pub cpu_temp: i32,
    // Cooldown protection to prevent background poller from oscillating user state
    pub fan_boost_cooldown_until: Instant,
    pub power_mode_cooldown_until: Instant,
    pub battery_limit_cooldown_until: Instant,
}

impl Default for HardwareStateCache {
    fn default() -> Self {
        Self {
            power_mode: 2, // Default UI mode: 2 (Gaming / Balance)
            fan_boost: false,
            battery_limit: 80,
            battery_charge_start: battery::stock_start(80),
            battery_window_custom: false,
            cpu_fan_rpm: 0,
            gpu_fan_rpm: 0,
            cpu_temp: 45,
            fan_boost_cooldown_until: Instant::now(),
            power_mode_cooldown_until: Instant::now(),
            battery_limit_cooldown_until: Instant::now(),
        }
    }
}

/// Whether this machine exposes the EC charge-window registers directly.
///
/// Anywhere else a charge window degrades to the nearest health preset through
/// the HAL, so the UI must not promise a custom resume level.
pub fn exposes_charge_window() -> bool {
    has_ec_byte_transport()
        || crate::hal::platform_probe::is_tongfang_family()
        || crate::hal::declarative::load_matched_manifest()
            .map(|m| m.channels.values().any(|c| matches!(c, crate::hal::declarative::model_manifest::ChannelDef::AcpiIoctl { .. })))
            .unwrap_or(false)
}

/// Whether a real byte-level EC transport (kernel driver or Mulong WMI mailbox) is ready.
pub fn has_ec_byte_transport() -> bool {
    wmi_ec::is_acpi_driver_available() || crate::driver::wmi_mulong::is_mulong_available()
}

/// Whether the matched model uses the ITE IT5571 PMC2 dual-threshold charge controller
/// (Xingyao 14 P916F, reached via the embedded Ring0 Bldring port driver).
pub fn is_ite_pmc2_platform() -> bool {
    crate::hal::declarative::load_matched_manifest()
        .map(|m| m.capabilities.battery_limit_mode.as_deref() == Some("ite_pmc2"))
        .unwrap_or(false)
}

/// Whether custom (user-defined start/stop) charge thresholds can be written on this machine.
pub fn supports_custom_charge_window() -> bool {
    has_ec_byte_transport() || is_ite_pmc2_platform()
}

/// Fold the polled charge-limit registers into the window the hardware enforces.
///
/// Bit 7 of the upper register flags "limit reached"; the remaining bits are the
/// stop level. Factory windows keep the legacy mode-code-first mapping, while a
/// window the user saved through `set_battery_charge_thresholds` is read back
/// verbatim so a custom stop level is never snapped onto the nearest preset.
/// Returns `(stop, start)`; `start` is `None` when the lower register says
/// nothing usable, and the whole result is `None` when neither register does.
fn read_battery_window(mode_byte: u8, raw_stop: u8, raw_start: u8, custom: bool) -> Option<(u8, Option<u8>)> {
    let stop = raw_stop & 0x7F;
    if custom {
        if !(1..=100).contains(&stop) {
            return None;
        }
        let start = ((1..=stop).contains(&raw_start)).then_some(raw_start);
        return Some((stop, start));
    }

    let clean_mode = mode_byte & !wmi_ec::TOUCHPAD_BITMASK; // Mask out touchpad enable bit (0x08)
    let stop = if clean_mode == 0x21 || (clean_mode & 0xF0) == 0x20 || (stop <= 65 && stop > 0) {
        60
    } else if clean_mode == 0x11 || (clean_mode & 0xF0) == 0x10 || (stop <= 85 && stop > 65) {
        80
    } else if clean_mode == 0x01 || stop >= 95 || (clean_mode == 0 && stop == 0) {
        100
    } else if stop > 0 && stop <= 100 {
        stop
    } else {
        return None;
    };
    Some((stop, Some(battery::stock_start(stop))))
}

pub struct EcBridge {
    cache: Arc<Mutex<HardwareStateCache>>,
    pub is_mock: bool,
    pub oem_conflict_detected: bool,
}

static GLOBAL_EC: std::sync::OnceLock<SharedEcBridge> = std::sync::OnceLock::new();

pub fn get_global_ec() -> SharedEcBridge {
    GLOBAL_EC.get_or_init(|| Arc::new(Mutex::new(EcBridge::auto_load()))).clone()
}

impl EcBridge {
    pub fn new(conflict: bool) -> Self {
        let initial_cfg = crate::system::config::load_config();
        let initial_mode = if initial_cfg.power_mode >= 1 && initial_cfg.power_mode <= 4 {
            initial_cfg.power_mode
        } else {
            2
        };
        let mut initial_cache = HardwareStateCache::default();
        initial_cache.power_mode = initial_mode;
        initial_cache.fan_boost = if initial_cfg.fan_boost
            && (wmi_ec::is_acpi_driver_available() || crate::hal::platform_probe::is_tongfang_family())
        {
            wmi_ec::is_fan_boost_active()
        } else {
            false
        };
        let window = battery::active(&initial_cfg);
        initial_cache.battery_limit = window.stop;
        initial_cache.battery_charge_start = window.start;
        initial_cache.battery_window_custom = !battery::is_factory_window(window);
        // 5 second cooldown on boot so poller never overrides initial configuration during bootup
        initial_cache.power_mode_cooldown_until = Instant::now() + Duration::from_secs(5);
        initial_cache.fan_boost_cooldown_until = Instant::now() + Duration::from_secs(5);
        initial_cache.battery_limit_cooldown_until = Instant::now() + Duration::from_secs(5);

        let cache = Arc::new(Mutex::new(initial_cache));
        let cache_for_poller = Arc::clone(&cache);

        // Dedicated background poller thread
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(500));

            // On non-Tongfang Ultrabooks, background polling is completely disabled!
            // Fan RPM is only fetched on-demand by Telemetry when the window is in the foreground.
            if crate::hal::platform_probe::is_ultrabook() && !crate::hal::platform_probe::is_tongfang_family() {
                crate::log_info!("EC_BRIDGE", "Non-Tongfang Ultrabook detected: background EC/WMI fan poller permanently bypassed.");
                return;
            }

            // Keep the original 0..=7 order untouched; appended registers go at the end.
            let register_list = [
                wmi_ec::ADDR_SUPER_PERFORMANCE,       // 0: Fan Boost Hardware Clamp (Bit 6: 0x40)
                wmi_ec::ADDR_MODE_INDEX,              // 1: Operating Mode (1: Office, 0: Balance, 2: Turbo)
                wmi_ec::ADDR_BATTERY_PROTECTION_MODE, // 2: Battery Mode | Touchpad mask
                wmi_ec::ADDR_BATTERY_LIMIT_UP,        // 3: Battery Limit Upper
                wmi_ec::ADDR_MAIN_FAN_RPM_B1,         // 4: CPU Fan RPM High
                wmi_ec::ADDR_MAIN_FAN_RPM_B2,         // 5: CPU Fan RPM Low
                wmi_ec::ADDR_SECOND_FAN_RPM_B1,       // 6: GPU Fan RPM High
                wmi_ec::ADDR_SECOND_FAN_RPM_B2,       // 7: GPU Fan RPM Low
                wmi_ec::ADDR_BATTERY_LIMIT_DOWN,      // 8: Battery Limit Lower (charge resume level)
            ];

            loop {
                if !wmi_ec::is_acpi_driver_available() && !crate::hal::platform_probe::is_tongfang_family() {
                    let hal = crate::hal::get_hardware_driver();
                    if hal.kind() != crate::hal::DriverKind::TongfangAcpi && hal.is_hardware_supported() {
                        if let Ok((cpu_rpm, gpu_rpm)) = hal.read_fan_rpm() {
                            let mut c = cache_for_poller.lock();
                            if cpu_rpm > 0 {
                                c.cpu_fan_rpm = cpu_rpm;
                            }
                            if gpu_rpm > 0 {
                                c.gpu_fan_rpm = gpu_rpm;
                            }
                        }
                        // Ultrabooks do not possess autonomous physical rocker switches for power mode.
                        // Performance mode on ultrabooks is managed authoritatively by OpenRevo software.
                        // We must NEVER let periodic background polling blindly overwrite c.power_mode,
                        // which caused the catastrophic 5-second mode revert back to Balance!
                    }
                    thread::sleep(Duration::from_millis(1500));
                    continue;
                }

                if let Some(bytes) = wmi_ec::wmi_batch_read_ec(&register_list) {
                    if bytes.len() == 9 {
                        let raw_fan_clamp = bytes[0];
                        let raw_mode = bytes[1];
                        let bat_mode_byte = bytes[2];
                        let battery_down = bytes[8];
                        let cpu_rpm_high = bytes[4] as u16;
                        let cpu_rpm_low = bytes[5] as u16;
                        let gpu_rpm_high = bytes[6] as u16;
                        let gpu_rpm_low = bytes[7] as u16;

                        let now = Instant::now();
                        let mut c = cache_for_poller.lock();

                        // 1. Fan Boost Hardware Clamp - Direct zero-latency hardware clamp state
                        if now >= c.fan_boost_cooldown_until {
                            let is_ultrabook = crate::hal::platform_probe::is_ultrabook();
                            if !is_ultrabook {
                                let is_bld_manifest = crate::hal::declarative::load_matched_manifest()
                                    .map(|m| m.channels.values().any(|ch| matches!(ch, crate::hal::declarative::model_manifest::ChannelDef::WmiMailbox { .. })))
                                    .unwrap_or(false);
                                if !is_bld_manifest {
                                    let hw_fb = (raw_fan_clamp & wmi_ec::FAN_BOOST_CLAMP_BIT) != 0;
                                    c.fan_boost = hw_fb;
                                }
                            } else {
                                // Ultrabooks do not possess autonomous physical Fn+1 hotkeys or hardware toggle rockers.
                                // Fan Boost on ultrabooks is managed authoritatively by OpenRevo software.
                                // We must NEVER let periodic background polling blindly overwrite c.fan_boost!
                                let cfg_boost = crate::system::config::load_config().fan_boost;
                                c.fan_boost = cfg_boost;
                                // Self-healing: if software Fan Boost is ON but EC clamp bit dropped, re-assert clamp!
                                if cfg_boost && (raw_fan_clamp & wmi_ec::FAN_BOOST_CLAMP_BIT) == 0 {
                                    let _ = wmi_ec::wmi_write_ec(wmi_ec::ADDR_FAN_BOOST_CLAMP, raw_fan_clamp | wmi_ec::FAN_BOOST_CLAMP_BIT);
                                }
                            }
                        }

                        // 2. Power Mode - Respect user action cooldown window!
                        // In Custom Mode (4), raw_mode is purposefully set to base performance (0x00 or 0x10)
                        // by OpenRevo custom profile, NOT an autonomous EC mode switch.
                        // We must NEVER let the poller misinterpret 0 as Balance and revert Custom Mode!
                        if now >= c.power_mode_cooldown_until && c.power_mode != 4 {
                            if crate::hal::platform_probe::is_legacy_pascal_turing_tongfang() {
                                // 10&20-Series: Operating mode is stored in lower 4 bits of ADDR_FAN_BOOST_CLAMP
                                // ECSpec.cs: 0 => Gaming/Balance, 1 => Office, 2 => Turbo
                                let legacy_mode = raw_fan_clamp & 0x0F;
                                match legacy_mode {
                                    0 => c.power_mode = 2, // Balance
                                    1 => c.power_mode = 1, // Office
                                    2 => c.power_mode = 3, // Turbo
                                    _ => {}
                                }
                            } else {
                                let mode_bits = raw_mode & 0x1E;
                                if (mode_bits & 0x10) != 0 {
                                    c.power_mode = 3; // Turbo
                                }
                            }
                        }

                        // 3. Battery charge window - Respect cooldown window!
                        if now >= c.battery_limit_cooldown_until {
                            if let Some((stop, start)) = read_battery_window(bat_mode_byte, bytes[3], battery_down, c.battery_window_custom) {
                                // A lower register that reports nothing usable must not erase the level we wrote.
                                let start = start.unwrap_or_else(|| match c.battery_charge_start {
                                    s if (1..=stop).contains(&s) => s,
                                    _ => battery::stock_start(stop),
                                });
                                // Back on a factory window (OEM console, Fn hotkey, EC reset): leave verbatim mode.
                                c.battery_window_custom &= !battery::is_factory_window(ChargeThresholds { start, stop });
                                c.battery_limit = stop;
                                c.battery_charge_start = start;
                            }
                        }

                        // 4. Fan RPMs (Always update with real RPM readings, including 0 = stopped)
                        // EC reports a fixed baseline (e.g. 145 RPM) when the fan is stopped at duty=0.
                        // Treat any reading below 150 RPM as a real 0 so the panel never shows a stale/spurious RPM.
                        const FAN_STOP_BASELINE: u16 = 150;
                        let cpu_rpm = (cpu_rpm_high << 8) | cpu_rpm_low;
                        if cpu_rpm < FAN_STOP_BASELINE {
                            c.cpu_fan_rpm = 0;
                        } else if cpu_rpm < 8000 {
                            c.cpu_fan_rpm = cpu_rpm;
                        }

                        let gpu_rpm = (gpu_rpm_high << 8) | gpu_rpm_low;
                        if gpu_rpm < FAN_STOP_BASELINE {
                            c.gpu_fan_rpm = 0;
                        } else if gpu_rpm < 8000 {
                            c.gpu_fan_rpm = gpu_rpm;
                        }

                        // 5. Battery Gate Watchdog: Deprecated legacy spoofing loop.
                        // Advanced charge gating is now fully decoupled into the official demonstration plugin
                        // using non-invasive pulse-trigger storage (zero persistent platform tampering, zero keyboard matrix conflict).
                    }
                }

                // Heartbeat: ensure APExist is maintained continuously
                if let Some(val) = wmi_ec::wmi_read_ec(wmi_ec::ADDR_AP_OEM_BYTE) {
                    if (val & 0x01) == 0 {
                        let _ = wmi_ec::wmi_write_ec(wmi_ec::ADDR_AP_OEM_BYTE, val | 0x01);
                    }
                }

                thread::sleep(Duration::from_millis(2000));
            }
        });

        let hal_supported = crate::hal::get_hardware_driver().is_hardware_supported();
        let is_mock = !wmi_ec::is_acpi_driver_available()
            && !crate::driver::wmi_mulong::is_mulong_available()
            && !hal_supported;
        Self {
            cache,
            is_mock,
            oem_conflict_detected: conflict,
        }
    }

    pub fn dummy() -> Self {
        Self {
            cache: Arc::new(Mutex::new(HardwareStateCache::default())),
            is_mock: true,
            oem_conflict_detected: false,
        }
    }

    pub fn auto_load() -> Self {
        #[cfg(windows)]
        {
            let hal = crate::hal::get_hardware_driver();
            if !crate::hal::platform_probe::is_tongfang_family() && !hal.is_hardware_supported() {
                crate::log_info!(
                    "EC_BRIDGE",
                    "Non-Tongfang platform without active HAL detected. Falling back to dummy."
                );
                return Self::dummy();
            }
        }

        let oem_running = process::is_oem_service_running();
        Self::new(oem_running)
    }

    pub fn reload(&mut self) {
        *self = Self::auto_load();
    }

    pub fn get_cpu_temp(&self) -> i32 {
        self.cache.lock().cpu_temp
    }

    pub fn get_gpu_temp(&self) -> i32 {
        42
    }

    pub fn get_power_mode(&self) -> u8 {
        self.cache.lock().power_mode
    }

    pub fn set_power_mode(&self, ui_mode: u8) {
        crate::log_info!("EC_BRIDGE", "User triggered set_power_mode: {}", ui_mode);
        self.mark_power_mode(ui_mode);

        thread::spawn(move || {
            crate::system::power_mode::apply_full_power_mode(ui_mode);
            // Physical Q-key / tray / watcher entry points do not pass through
            // the turbo command, so report the applied sub-mode once here.
            // A failed read must not be broadcast as `silent=false`: the
            // `physical-mode-switched` event already tells UI to re-query.
            if ui_mode == 3 && crate::system::power::turbo_submode::is_supported() {
                match crate::system::power::turbo_submode::current_silent() {
                    Some(silent) => {
                        crate::event::emit_global("turbo-submode-changed", serde_json::json!({
                            "supported": true,
                            "silent": silent,
                        }));
                    }
                    None => crate::log_warn!(
                        "EC_BRIDGE",
                        "turbo-submode-changed skipped: sub-mode register read failed"
                    ),
                }
            }
        });
    }

    /// Update the cached mode and its poller cooldown without touching hardware.
    ///
    /// The lock is released before returning, so callers that need a synchronous
    /// hardware apply can call `apply_full_power_mode` afterwards without
    /// holding the EC bridge lock.
    pub fn mark_power_mode(&self, ui_mode: u8) {
        let mut c = self.cache.lock();
        c.power_mode = ui_mode;
        c.power_mode_cooldown_until = Instant::now() + Duration::from_secs(5);
    }

    pub fn set_power_mode_from_hardware(&self, detected_mode: u8) {
        crate::log_info!("EC_BRIDGE", "Hardware aligned set_power_mode: {}", detected_mode);
        {
            let mut c = self.cache.lock();
            c.power_mode = detected_mode;
            c.power_mode_cooldown_until = Instant::now() + Duration::from_secs(3);
        }

        thread::spawn(move || {
            crate::system::power_mode::apply_windows_power_overlay(detected_mode);
        });
    }

    pub fn is_fan_boost(&self) -> bool {
        self.cache.lock().fan_boost
    }

    pub fn is_in_fan_boost_cooldown(&self) -> bool {
        Instant::now() < self.cache.lock().fan_boost_cooldown_until
    }

    pub fn set_fan_boost(&self, enable: bool) {
        let support_flags = crate::driver::wmi_ec::get_hardware_support_flags();
        if !support_flags.has_fan_boost {
            crate::log_info!("EC_BRIDGE", "Platform does not support fan boost: ignoring request.");
            return;
        }
        {
            let mut c = self.cache.lock();
            c.fan_boost = enable;
            // Cooldown prevents background poller and event echoes from oscillating status
            c.fan_boost_cooldown_until = Instant::now() + Duration::from_secs(3);
        }

        // Proactively align user config and broadcast event
        let mut cfg = crate::system::config::load_config();
        cfg.fan_boost = enable;
        crate::system::config::save_config(&cfg);
        crate::event::emit_global("fan-boost-changed", serde_json::json!(enable));

        // Apply fan boost to hardware driver (Tongfang WMI EC or Declarative HAL)
        thread::spawn(move || {
            wmi_ec::set_fan_boost_hardware(enable);
        });
    }

    pub fn set_fan_boost_from_hardware(&self, enable: bool) {
        crate::log_info!("EC_BRIDGE", "Hardware aligned set_fan_boost: {}", enable);
        {
            let mut c = self.cache.lock();
            c.fan_boost = enable;
            c.fan_boost_cooldown_until = Instant::now() + Duration::from_secs(3);
        }

        // Proactively align user config and broadcast event without re-pulsing hardware EC
        let mut cfg = crate::system::config::load_config();
        cfg.fan_boost = enable;
        crate::system::config::save_config(&cfg);
        crate::event::emit_global("fan-boost-changed", serde_json::json!(enable));
    }

    pub fn get_battery_limit(&self) -> u8 {
        self.cache.lock().battery_limit
    }

    /// Both ends of the charge window in one go, so callers never mix two polls.
    pub fn get_battery_window(&self) -> ChargeThresholds {
        let c = self.cache.lock();
        ChargeThresholds { start: c.battery_charge_start, stop: c.battery_limit }
    }

    pub fn set_battery_limit(&self, limit: u8) {
        let cfg = crate::system::config::load_config();
        self.apply_battery_limit_with_override(limit, cfg.battery_hardware_limit_enabled);
    }

    pub fn set_battery_hardware_limit_override(&self, hardware_override: bool) {
        let cfg = crate::system::config::load_config();
        let window = battery::active(&cfg);
        self.apply_battery_thresholds(window.start, window.stop, hardware_override);
    }

    /// Cut charging off at `limit`, resuming it with the stock 5% hysteresis.
    pub fn apply_battery_limit_with_override(&self, limit: u8, hardware_override: bool) {
        self.apply_battery_thresholds(battery::stock_start(limit), limit, hardware_override);
    }

    /// Write a full charge window: the EC resumes charging at `start` and cuts off at `stop`.
    pub fn apply_battery_thresholds(&self, start: u8, stop: u8, hardware_override: bool) {
        {
            let mut c = self.cache.lock();
            c.battery_limit = stop;
            c.battery_charge_start = start;
            c.battery_window_custom = !battery::is_factory_window(ChargeThresholds { start, stop });
            c.battery_limit_cooldown_until = Instant::now() + Duration::from_secs(5);
        }

        thread::spawn(move || {
            if !exposes_charge_window() {
                // Non-legacy-EC platforms: delegate through the HAL (ITE PMC2 on Xingyao 14 supports
                // arbitrary ceilings and full dual thresholds; others collapse to factory presets).
                let hal = crate::hal::get_hardware_driver();
                let res = if is_ite_pmc2_platform() && !battery::is_factory_window(ChargeThresholds { start, stop }) {
                    hal.set_battery_limit_window(start, stop)
                } else {
                    hal.set_battery_limit_percent(stop)
                };
                if let Err(e) = res {
                    crate::log_warn!("EC_BATTERY", "Failed to apply battery limit {}% via HAL: {}", stop, e);
                }
                return;
            }

            let mode_code = match battery::mode_for_stop(stop) {
                "long_life" => wmi_ec::BATTERY_MODE_LONGLIFE,
                "station" => wmi_ec::BATTERY_MODE_STATION,
                _ => wmi_ec::BATTERY_MODE_BALANCE,
            };

            // 0. Auto-restore platform ID: only restore factory platform ID when limit is fully disabled (>= 95)
            let is_declarative = crate::hal::declarative::load_matched_manifest().is_some();
            if !is_declarative && stop >= 95 {
                let cur_id = wmi_ec::wmi_read_ec(wmi_ec::ADDR_PLATFORM_REAL_ID).unwrap_or(0x07);
                let restore_id = if cur_id == 0x04 || cur_id == 0x05 { 0x07 } else { cur_id };
                wmi_ec::wmi_write_ec(wmi_ec::ADDR_PLATFORM_REAL_ID, restore_id);
                wmi_ec::wmi_write_ec(wmi_ec::ADDR_BATTERY_PLATFORM_OVERRIDE, wmi_ec::BATTERY_OVERRIDE_RESET_VALUE);
            }

            // 1. First write cut-off thresholds (Upper = stop, Lower = resume)
            wmi_ec::wmi_write_ec(wmi_ec::ADDR_BATTERY_LIMIT_UP, stop);
            wmi_ec::wmi_write_ec(wmi_ec::ADDR_BATTERY_LIMIT_DOWN, start);

            // 2. Atomically update battery protection mode while strictly preserving Touchpad state bit
            let final_mode_byte = wmi_ec::wmi_modify_ec(wmi_ec::ADDR_BATTERY_PROTECTION_MODE, |cur_bat_mode| {
                let tp_bit = cur_bat_mode & wmi_ec::TOUCHPAD_BITMASK;
                mode_code | tp_bit
            }).unwrap_or(mode_code);

            // 3. Immediately align Q-Key LED clamp for active Office or Balance mode under platform override (Gaming laptops only)
            let current_power_mode = crate::system::config::load_config().power_mode;
            if !crate::hal::platform_probe::is_ultrabook() && (current_power_mode == 1 || current_power_mode == 2) {
                let fan_boost = crate::system::config::load_config().fan_boost;
                let boost_bit = if fan_boost { wmi_ec::FAN_BOOST_CLAMP_BIT } else { 0 };
                let target_clamp = (if current_power_mode == 1 { 0xA0 } else { 0x00 }) | boost_bit;
                wmi_ec::wmi_write_ec(wmi_ec::ADDR_FAN_BOOST_CLAMP, target_clamp);
            }

            crate::log_info!(
                "EC_BATTERY",
                "Hardware battery charge window applied [Platform4-REAL_ID]: stop={}%, start={}%, hw_override={}, mode_byte=0x{:02X}",
                stop, start, hardware_override, final_mode_byte
            );
        });
    }

    /// Synchronously write a custom charge window to EC registers and verify via read-back.
    ///
    /// Unlike `apply_battery_thresholds` (which fires-and-forgets on a worker thread for preset
    /// switches), this is used by the Custom Save action so the UI only reports success and
    /// activates custom mode when the hardware actually accepted the threshold. Cache and
    /// persistent config are updated by the caller only after this returns `Ok(())`.
    pub fn apply_battery_thresholds_verified(&self, start: u8, stop: u8, hardware_override: bool) -> Result<(), String> {
        if !(1..=100).contains(&start) || !(1..=100).contains(&stop) || start >= stop {
            return Err("电量百分比需为 1~100 的整数，且开始充电百分比必须低于停止充电百分比".to_string());
        }

        // ITE PMC2 (Xingyao 14 P916F): write T1/T2 via Ring0 PMC2 port transactions with read-back.
        if is_ite_pmc2_platform() {
            let mgr = crate::driver::bld_driver_mgr::BldDriverManager::get_or_init()
                .map_err(|e| format!("ITE PMC2 端口驱动初始化失败（请以管理员权限运行）: {}", e))?;
            let status = mgr
                .pmc2_apply_charge_window(start, stop)
                .map_err(|e| format!("PMC2 阈值写入失败: {}", e))?;
            {
                let mut c = self.cache.lock();
                // Cache stores the user-visible percentage basis reported by UI/config.
                c.battery_limit = stop;
                c.battery_charge_start = start;
                c.battery_window_custom = true;
                c.battery_limit_cooldown_until = Instant::now() + Duration::from_secs(5);
            }
            crate::log_info!(
                "EC_BATTERY",
                "ITE PMC2 custom charge window applied: requested start={}% stop={}%, readback enabled={} T1={} T2={}",
                start, stop, status.enabled, status.t1, status.t2
            );
            return Ok(());
        }

        // Require a real EC byte-transport. Tongfang/Mulong EC registers (ADDR_BATTERY_LIMIT_UP/DOWN)
        // are not proven on WMI-mailbox-only models (e.g. Xingyao 14 P916F, where limit uses PMC2 0x68/0x6C).
        if !has_ec_byte_transport() {
            return Err(
                "当前机型暂不支持自定义充电阈值写入：主板未开放标准 EC 读写通道（无 ACPIDriver / Mulong 邮箱），其充电保护走专用控制口，三档预设不受影响。已输入的数值已为你保留。"
                    .to_string(),
            );
        }

        let mode_code = match battery::mode_for_stop(stop) {
            "long_life" => wmi_ec::BATTERY_MODE_LONGLIFE,
            "station" => wmi_ec::BATTERY_MODE_STATION,
            _ => wmi_ec::BATTERY_MODE_BALANCE,
        };

        let is_declarative = crate::hal::declarative::load_matched_manifest().is_some();
        if !is_declarative && stop >= 95 {
            let cur_id = wmi_ec::wmi_read_ec(wmi_ec::ADDR_PLATFORM_REAL_ID).unwrap_or(0x07);
            let restore_id = if cur_id == 0x04 || cur_id == 0x05 { 0x07 } else { cur_id };
            wmi_ec::wmi_write_ec(wmi_ec::ADDR_PLATFORM_REAL_ID, restore_id);
            wmi_ec::wmi_write_ec(wmi_ec::ADDR_BATTERY_PLATFORM_OVERRIDE, wmi_ec::BATTERY_OVERRIDE_RESET_VALUE);
        }

        if !wmi_ec::wmi_write_ec(wmi_ec::ADDR_BATTERY_LIMIT_UP, stop) {
            return Err("写入停充上限寄存器失败（EC 未应答）".to_string());
        }
        if !wmi_ec::wmi_write_ec(wmi_ec::ADDR_BATTERY_LIMIT_DOWN, start) {
            return Err("写入开充下限寄存器失败（EC 未应答）".to_string());
        }
        let mode_ok = wmi_ec::wmi_modify_ec(wmi_ec::ADDR_BATTERY_PROTECTION_MODE, |cur_bat_mode| {
            (cur_bat_mode & wmi_ec::TOUCHPAD_BITMASK) | mode_code
        }).is_some();
        if !mode_ok {
            return Err("更新电池保护模式寄存器失败".to_string());
        }

        // Read-back verification on the stop register before declaring success.
        thread::sleep(Duration::from_millis(30));
        match wmi_ec::wmi_read_ec(wmi_ec::ADDR_BATTERY_LIMIT_UP) {
            Some(v) if (v & 0x7F) == stop => {}
            Some(v) => {
                return Err(format!("EC 回读校验未通过：请求停充 {}%，实际回读 {}%（固件可能拒绝了该阈值）", stop, v & 0x7F));
            }
            None => return Err("写入后回读停充上限失败，无法确认主板已接受设置".to_string()),
        }

        {
            let mut c = self.cache.lock();
            c.battery_limit = stop;
            c.battery_charge_start = start;
            c.battery_window_custom = !battery::is_factory_window(ChargeThresholds { start, stop });
            c.battery_limit_cooldown_until = Instant::now() + Duration::from_secs(5);
        }

        crate::log_info!(
            "EC_BATTERY",
            "Verified custom charge window applied: start={}%, stop={}%, hw_override={}",
            start, stop, hardware_override
        );
        Ok(())
    }

    pub fn get_cpu_fan_rpm(&self) -> u16 {
        self.cache.lock().cpu_fan_rpm
    }

    pub fn get_gpu_fan_rpm(&self) -> u16 {
        self.cache.lock().gpu_fan_rpm
    }

    pub fn update_fan_rpm(&self, cpu: u16, gpu: u16) {
        let mut c = self.cache.lock();
        if cpu > 0 { c.cpu_fan_rpm = cpu; }
        if gpu > 0 { c.gpu_fan_rpm = gpu; }
    }
}

pub type SharedEcBridge = Arc<Mutex<EcBridge>>;

#[cfg(test)]
mod battery_window_tests {
    use super::*;

    const BALANCE: u8 = 0x11;

    #[test]
    fn factory_windows_keep_the_legacy_mode_code_first_mapping() {
        // Plain preset pairs.
        assert_eq!(read_battery_window(0x01, 100, 95, false), Some((100, Some(95))));
        assert_eq!(read_battery_window(BALANCE, 80, 75, false), Some((80, Some(75))));
        assert_eq!(read_battery_window(0x21, 60, 55, false), Some((60, Some(55))));
        // The touchpad bit shares the register and must not change the verdict.
        assert_eq!(read_battery_window(BALANCE | wmi_ec::TOUCHPAD_BITMASK, 80, 75, false), Some((80, Some(75))));
        // Bit 7 flags "limit reached" and is not part of the level.
        assert_eq!(read_battery_window(BALANCE, 0x80 | 80, 75, false), Some((80, Some(75))));
        // The mode code wins over the level, the legacy way.
        assert_eq!(read_battery_window(0x21, 70, 65, false), Some((60, Some(55))));
        // Level ranges decide when the mode code says nothing.
        assert_eq!(read_battery_window(0x00, 70, 65, false), Some((80, Some(75))));
        assert_eq!(read_battery_window(0x00, 90, 85, false), Some((90, Some(85))));
        assert_eq!(read_battery_window(0x00, 0, 0, false), Some((100, Some(95))));
        // Nothing usable is reported.
        assert_eq!(read_battery_window(0x31, 0, 0, false), None);
    }

    #[test]
    fn custom_windows_are_read_back_verbatim() {
        // 70% would be snapped to the 80% preset by the legacy mapping.
        assert_eq!(read_battery_window(BALANCE, 70, 40, true), Some((70, Some(40))));
        assert_eq!(read_battery_window(0x21, 0x80 | 50, 20, true), Some((50, Some(20))));
        // A lower register with nothing usable leaves the start to the caller.
        assert_eq!(read_battery_window(BALANCE, 70, 0, true), Some((70, None)));
        assert_eq!(read_battery_window(BALANCE, 70, 75, true), Some((70, None)));
        // Neither register usable: the cached window stands.
        assert_eq!(read_battery_window(BALANCE, 0, 40, true), None);
        assert_eq!(read_battery_window(BALANCE, 0x7F, 40, true), None);
    }
}
