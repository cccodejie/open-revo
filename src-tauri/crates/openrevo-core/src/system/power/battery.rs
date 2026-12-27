// OpenRevo - Battery charge thresholds
//
// The EC keeps the battery inside a charge window: charging resumes once the
// level drops to `start` and is cut off at `stop`. The three OEM health modes
// (long_life / balance / station) are fixed factory windows; on top of them the
// user can define one custom window ("custom" mode) written to the same registers.

use serde::{Deserialize, Serialize};

use crate::system::config::AppConfig;

/// Charge window in percent: resume charging at `start`, cut off at `stop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChargeThresholds {
    pub start: u8,
    pub stop: u8,
}

pub const PRESET_MODES: [&str; 3] = ["long_life", "balance", "station"];
pub const CUSTOM_MODE: &str = "custom";

pub const PRESET_LONG_LIFE: ChargeThresholds = ChargeThresholds { start: 95, stop: 100 };
pub const PRESET_BALANCE: ChargeThresholds = ChargeThresholds { start: 75, stop: 80 };
pub const PRESET_STATION: ChargeThresholds = ChargeThresholds { start: 55, stop: 60 };
pub const DEFAULT_CUSTOM_WINDOW: ChargeThresholds = ChargeThresholds { start: 40, stop: 70 };

/// Serde default for `AppConfig.battery_custom_window`.
pub fn default_custom_window() -> ChargeThresholds {
    DEFAULT_CUSTOM_WINDOW
}

pub fn is_preset_mode(mode: &str) -> bool {
    PRESET_MODES.contains(&mode)
}

pub fn is_mode(mode: &str) -> bool {
    is_preset_mode(mode) || mode == CUSTOM_MODE
}

/// Factory window of a health mode. Unknown names fall back to the balanced
/// preset, mirroring the `_ => 80` arm the mode commands have always used.
pub fn preset(mode: &str) -> ChargeThresholds {
    match mode {
        "long_life" => PRESET_LONG_LIFE,
        "station" => PRESET_STATION,
        _ => PRESET_BALANCE,
    }
}

/// Canonical preset mode name for a bare stop limit (legacy mapping).
pub fn mode_for_stop(stop: u8) -> &'static str {
    if stop >= 95 {
        "long_life"
    } else if stop <= 65 {
        "station"
    } else {
        "balance"
    }
}

/// Lower threshold the stock limiter pairs with a stop limit.
pub fn stock_start(stop: u8) -> u8 {
    if stop > 5 { stop - 5 } else { stop }
}

/// Whether a window is one of the three factory preset windows.
pub fn is_factory_window(window: ChargeThresholds) -> bool {
    window == PRESET_LONG_LIFE || window == PRESET_BALANCE || window == PRESET_STATION
}

/// Validate a user-entered custom window: whole percentages from 1 to 100 and
/// the battery has to gain charge between them.
pub fn validate(start: u8, stop: u8) -> Result<ChargeThresholds, String> {
    if !(1..=100).contains(&start) || !(1..=100).contains(&stop) {
        return Err("充电百分比必须在 1 ~ 100 之间".to_string());
    }
    if start >= stop {
        return Err("开始充电的电量必须低于停止充电的电量".to_string());
    }
    Ok(ChargeThresholds { start, stop })
}

/// Window the hardware is expected to enforce for this configuration.
pub fn active(cfg: &AppConfig) -> ChargeThresholds {
    if cfg.battery_mode == CUSTOM_MODE {
        return cfg.battery_custom_window;
    }
    ChargeThresholds {
        start: cfg.battery_charge_start.unwrap_or_else(|| stock_start(cfg.battery_limit)),
        stop: cfg.battery_limit,
    }
}

/// Select a battery health mode (`long_life` / `balance` / `station` / `custom`).
/// Preset modes always apply their factory window; `custom` applies the saved custom window.
pub fn select_mode(cfg: &mut AppConfig, mode: &str) -> ChargeThresholds {
    let window = if mode == CUSTOM_MODE {
        cfg.battery_custom_window
    } else {
        preset(mode)
    };
    cfg.battery_mode = if is_mode(mode) { mode.to_string() } else { "balance".to_string() };
    cfg.battery_limit = window.stop;
    cfg.battery_charge_start = (cfg.battery_mode == CUSTOM_MODE).then_some(window.start);
    window
}

/// Save a custom window and make it the active battery mode.
pub fn apply_custom(cfg: &mut AppConfig, start: u8, stop: u8) -> Result<ChargeThresholds, String> {
    let window = validate(start, stop)?;
    cfg.battery_custom_window = window;
    cfg.battery_mode = CUSTOM_MODE.to_string();
    cfg.battery_limit = window.stop;
    cfg.battery_charge_start = Some(window.start);
    Ok(window)
}

/// Point the active window at a bare stop limit with the stock hysteresis,
/// leaving the saved custom window untouched.
pub fn set_active_stop(cfg: &mut AppConfig, stop: u8) {
    cfg.battery_limit = stop;
    cfg.battery_charge_start = None;
    cfg.battery_mode = mode_for_stop(stop).to_string();
}

/// Drop values a hand-edited config file may carry so startup never writes an
/// impossible window to the EC.
pub fn sanitize(cfg: &mut AppConfig) {
    if validate(cfg.battery_custom_window.start, cfg.battery_custom_window.stop).is_err() {
        cfg.battery_custom_window = default_custom_window();
    }
    if !is_mode(&cfg.battery_mode) {
        cfg.battery_mode = mode_for_stop(cfg.battery_limit).to_string();
    }
    if cfg.battery_charge_start.is_some_and(|start| validate(start, cfg.battery_limit).is_err()) {
        cfg.battery_charge_start = None;
    }
    if cfg.battery_mode == CUSTOM_MODE {
        cfg.battery_limit = cfg.battery_custom_window.stop;
        cfg.battery_charge_start = Some(cfg.battery_custom_window.start);
    }
}

/// Window to display to the user for live status reads. On ITE PMC2 machines the
/// background byte-EC poller does not read charge limits, so query PMC2 directly.
pub fn live_window(cached: ChargeThresholds, cfg: &AppConfig) -> ChargeThresholds {
    if crate::driver::ec_bridge::is_ite_pmc2_platform() {
        if let Some(s) = crate::hal::get_hardware_driver().get_battery_limit_status() {
            if !s.enabled {
                return ChargeThresholds { start: stock_start(100), stop: 100 };
            }
            let start = s.t1_system();
            let stop = s.effective_limit_system();
            if (1..=100).contains(&start) && (1..=100).contains(&stop) && start < stop {
                return ChargeThresholds { start, stop };
            }
        }
    }
    if cached.stop > 0 { cached } else { active(cfg) }
}

/// Health mode matching the window the hardware enforces right now.
///
/// A window the app just wrote is matched against `active(cfg)` so a custom
/// window that happens to equal a factory pair keeps reporting the mode the user
/// picked. Otherwise factory windows map to their preset mode and any other
/// window is reported as `custom`.
pub fn resolve_active_mode(cfg: &AppConfig, hardware: ChargeThresholds) -> &'static str {
    if hardware == active(cfg) && is_mode(&cfg.battery_mode) {
        if cfg.battery_mode == CUSTOM_MODE {
            return CUSTOM_MODE;
        }
        if is_factory_window(hardware) {
            return match cfg.battery_mode.as_str() {
                "long_life" => "long_life",
                "station" => "station",
                _ => "balance",
            };
        }
    }
    if is_factory_window(hardware) {
        mode_for_stop(hardware.stop)
    } else {
        CUSTOM_MODE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_windows_and_modes() {
        assert_eq!(preset("long_life"), ChargeThresholds { start: 95, stop: 100 });
        assert_eq!(preset("balance"), ChargeThresholds { start: 75, stop: 80 });
        assert_eq!(preset("station"), ChargeThresholds { start: 55, stop: 60 });
        assert_eq!(preset("unknown"), preset("balance"));
        assert!(is_preset_mode("long_life") && !is_preset_mode("custom"));
        assert!(is_mode("custom") && !is_mode("other"));
        for (stop, mode) in [(100, "long_life"), (95, "long_life"), (94, "balance"), (80, "balance"), (66, "balance"), (65, "station"), (60, "station"), (1, "station")] {
            assert_eq!(mode_for_stop(stop), mode);
            assert_eq!(stock_start(stop), if stop > 5 { stop - 5 } else { stop });
        }
        assert!(is_factory_window(preset("balance")) && !is_factory_window(DEFAULT_CUSTOM_WINDOW));
        assert!(is_factory_window(active(&AppConfig::default())));
    }

    #[test]
    fn validate_rejects_windows_the_battery_cannot_charge_in() {
        assert_eq!(validate(40, 70).unwrap(), ChargeThresholds { start: 40, stop: 70 });
        assert_eq!(validate(1, 100).unwrap(), ChargeThresholds { start: 1, stop: 100 });
        assert_eq!(validate(99, 100).unwrap(), ChargeThresholds { start: 99, stop: 100 });
        for (start, stop) in [(80, 80), (80, 75), (0, 80), (55, 0), (55, 101), (101, 100)] {
            assert!(validate(start, stop).is_err(), "{start}-{stop} must be rejected");
        }
    }

    #[test]
    fn selecting_presets_applies_factory_windows_and_restores_custom_window() {
        let mut cfg = AppConfig::default();
        let custom = apply_custom(&mut cfg, 40, 70).unwrap();
        assert_eq!(active(&cfg), custom);
        assert_eq!((cfg.battery_mode.as_str(), cfg.battery_limit, cfg.battery_charge_start), ("custom", 70, Some(40)));

        let balance = select_mode(&mut cfg, "balance");
        assert_eq!(balance, PRESET_BALANCE);
        assert_eq!(active(&cfg), PRESET_BALANCE);
        assert_eq!(cfg.battery_charge_start, None);
        // Switching to a preset keeps the custom window saved for later.
        assert_eq!(cfg.battery_custom_window, custom);

        let back = select_mode(&mut cfg, "custom");
        assert_eq!(back, custom);
        assert_eq!(active(&cfg), custom);
        assert_eq!(cfg.battery_mode, "custom");

        // Unknown mode names fall back to balance like the legacy command did.
        let unknown = select_mode(&mut cfg, "bogus");
        assert_eq!(unknown, PRESET_BALANCE);
        assert_eq!(cfg.battery_mode, "balance");
    }

    #[test]
    fn bare_limit_resets_to_stock_hysteresis_without_erasing_custom_window() {
        let mut cfg = AppConfig::default();
        apply_custom(&mut cfg, 40, 70).unwrap();
        set_active_stop(&mut cfg, 60);
        assert_eq!(active(&cfg), PRESET_STATION);
        assert_eq!(cfg.battery_mode, "station");
        assert_eq!(cfg.battery_charge_start, None);
        assert_eq!(cfg.battery_custom_window, ChargeThresholds { start: 40, stop: 70 });
    }

    #[test]
    fn sanitize_repairs_hand_edited_values() {
        let mut cfg = AppConfig::default();
        cfg.battery_custom_window = ChargeThresholds { start: 90, stop: 70 };
        cfg.battery_mode = "custom".into();
        sanitize(&mut cfg);
        assert_eq!(cfg.battery_custom_window, DEFAULT_CUSTOM_WINDOW);
        assert_eq!(active(&cfg), DEFAULT_CUSTOM_WINDOW);

        let mut cfg = AppConfig::default();
        cfg.battery_mode = "weird".into();
        cfg.battery_limit = 90;
        cfg.battery_charge_start = Some(95); // above stop
        sanitize(&mut cfg);
        assert_eq!(cfg.battery_mode, "balance");
        assert_eq!(cfg.battery_charge_start, None);
        assert_eq!(active(&cfg), ChargeThresholds { start: 85, stop: 90 });
    }

    #[test]
    fn resolve_active_mode_tracks_hardware_window() {
        let mut cfg = AppConfig::default();
        assert_eq!(resolve_active_mode(&cfg, PRESET_BALANCE), "balance");
        assert_eq!(resolve_active_mode(&cfg, PRESET_LONG_LIFE), "long_life");
        assert_eq!(resolve_active_mode(&cfg, PRESET_STATION), "station");

        apply_custom(&mut cfg, 40, 70).unwrap();
        assert_eq!(resolve_active_mode(&cfg, ChargeThresholds { start: 40, stop: 70 }), "custom");

        // Hardware moved by OEM console / EC reset.
        assert_eq!(resolve_active_mode(&cfg, PRESET_STATION), "station");
        assert_eq!(resolve_active_mode(&cfg, ChargeThresholds { start: 50, stop: 65 }), "custom");

        // A legacy bare non-factory limit also surfaces as the custom mode.
        let mut legacy = AppConfig::default();
        set_active_stop(&mut legacy, 90);
        assert_eq!(resolve_active_mode(&legacy, ChargeThresholds { start: 85, stop: 90 }), "custom");
    }
}
