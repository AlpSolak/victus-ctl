use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::path::Path;

#[derive(Debug)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AppConfig {
    pub system: SystemConfig,
    pub power: PowerConfig,
    pub sensors: SensorsConfig,
    pub fan: FanConfig,
    pub undervolt: UndervoltConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SystemConfig {
    pub expected_board_id: String,
    pub poll_interval_ms: u64,
    pub keepalive_interval_s: u64,
    pub watchdog_interval_s: u64,
    pub critical_temp_c: f64,
    #[serde(default = "default_max_consecutive_wmi_errors")]
    pub max_consecutive_wmi_errors: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PowerConfig {
    pub mode: String,
    pub gpu_power: String,
    pub smart_performance_gain_w: u8,
    pub max_battery_drain_pct: u8,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SensorsConfig {
    pub primary_cpu: String,
    pub fallback_on_error: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DualFanMode {
    Coupled,
    Independent,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FanConfig {
    pub mode: String,
    pub dual_fan_mode: DualFanMode,
    pub gpu_coupled_offset: u8,
    #[serde(default = "default_max_fan_delta")]
    pub max_fan_delta: u8,
    #[serde(default = "default_safe_exit_park_level")]
    pub safe_exit_park_level: u8,
    pub min_active_level: u8,
    pub max_level: u8,
    pub lambda_up: f64,
    pub lambda_down: f64,
    pub hysteresis_c: f64,
    #[serde(default = "default_ir_hysteresis_c")]
    pub ir_hysteresis_c: f64,
    pub max_ramp_up_per_tick: u8,
    pub max_ramp_down_per_tick: u8,
    pub cpu_curve: Vec<CurvePoint>,
    pub gpu_curve: Vec<CurvePoint>,
    #[serde(default)]
    pub ir_curve: Vec<CurvePoint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
pub struct CurvePoint {
    pub temp_c: f64,
    pub level: u8,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UndervoltConfig {
    pub recovery_offset_mv: i16,
}

fn default_max_consecutive_wmi_errors() -> u32 {
    3
}

fn default_max_fan_delta() -> u8 {
    10
}

fn default_safe_exit_park_level() -> u8 {
    26
}

fn default_ir_hysteresis_c() -> f64 {
    2.0
}

impl AppConfig {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let content = fs::read_to_string(path)
            .map_err(|e| ConfigError(format!("config.toml okunamadı ({}): {e}", path.display())))?;
        let cfg: Self = toml::from_str(&content)
            .map_err(|e| ConfigError(format!("config.toml parse hatası: {e}")))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.system.poll_interval_ms < 250 || self.system.poll_interval_ms > 10_000 {
            return Err(ConfigError(
                "system.poll_interval_ms 250..=10000 aralığında olmalıdır".into(),
            ));
        }
        if !(75.0..=105.0).contains(&self.system.critical_temp_c) {
            return Err(ConfigError(
                "system.critical_temp_c 75.0..=105.0 aralığında olmalıdır".into(),
            ));
        }
        if !(1..=20).contains(&self.system.max_consecutive_wmi_errors) {
            return Err(ConfigError(
                "system.max_consecutive_wmi_errors 1..=20 aralığında olmalıdır".into(),
            ));
        }
        if !matches!(
            self.fan.mode.trim().to_ascii_lowercase().as_str(),
            "curve" | "auto" | "max"
        ) {
            return Err(ConfigError(format!(
                "fan.mode='{}' geçersiz (yalnızca: curve, auto, max)",
                self.fan.mode
            )));
        }
        if self.fan.max_fan_delta > 43 {
            return Err(ConfigError(
                "fan.max_fan_delta 0..=43 aralığında olmalıdır".into(),
            ));
        }
        if self.power.smart_performance_gain_w > 15 {
            return Err(ConfigError(
                "power.smart_performance_gain_w 0..=15 aralığında olmalıdır".into(),
            ));
        }
        if !(10..=40).contains(&self.power.max_battery_drain_pct) {
            return Err(ConfigError(
                "power.max_battery_drain_pct 10..=40 aralığında olmalıdır".into(),
            ));
        }
        if self.fan.min_active_level < 18 {
            return Err(ConfigError(
                "fan.min_active_level en az 18 (1800 RPM) olmalıdır".into(),
            ));
        }
        if self.fan.max_level < self.fan.min_active_level {
            return Err(ConfigError(
                "fan.max_level, fan.min_active_level değerinden küçük olamaz".into(),
            ));
        }
        if self.fan.safe_exit_park_level < self.fan.min_active_level
            || self.fan.safe_exit_park_level > self.fan.max_level
        {
            return Err(ConfigError(format!(
                "fan.safe_exit_park_level ({}) {}..={} aralığında olmalıdır",
                self.fan.safe_exit_park_level, self.fan.min_active_level, self.fan.max_level
            )));
        }
        if !(self.fan.lambda_up > 0.0 && self.fan.lambda_up <= 1.0) {
            return Err(ConfigError(
                "fan.lambda_up (0.0, 1.0] aralığında olmalıdır".into(),
            ));
        }
        if !(self.fan.lambda_down > 0.0 && self.fan.lambda_down <= 1.0) {
            return Err(ConfigError(
                "fan.lambda_down (0.0, 1.0] aralığında olmalıdır".into(),
            ));
        }
        if self.fan.hysteresis_c < 0.0 || self.fan.hysteresis_c > 15.0 {
            return Err(ConfigError(
                "fan.hysteresis_c 0.0..=15.0 aralığında olmalıdır".into(),
            ));
        }
        if self.fan.ir_hysteresis_c < 0.0 || self.fan.ir_hysteresis_c > 15.0 {
            return Err(ConfigError(
                "fan.ir_hysteresis_c 0.0..=15.0 aralığında olmalıdır".into(),
            ));
        }

        validate_curve(
            "fan.cpu_curve",
            &self.fan.cpu_curve,
            self.fan.min_active_level,
            self.fan.max_level,
            true,
        )?;
        validate_curve(
            "fan.gpu_curve",
            &self.fan.gpu_curve,
            self.fan.min_active_level,
            self.fan.max_level,
            true,
        )?;
        if !self.fan.ir_curve.is_empty() {
            validate_curve(
                "fan.ir_curve",
                &self.fan.ir_curve,
                self.fan.min_active_level,
                self.fan.max_level,
                false,
            )?;
        }

        Ok(())
    }

    pub fn battery_floor_percent(&self) -> u8 {
        100u8.saturating_sub(self.power.max_battery_drain_pct)
    }

    pub fn max_fan2_level(&self) -> u8 {
        self.fan.max_level.saturating_add(self.fan.gpu_coupled_offset)
    }

    pub fn fan_mode_normalized(&self) -> &'static str {
        match self.fan.mode.trim().to_ascii_lowercase().as_str() {
            "auto" => "auto",
            "max" => "max",
            _ => "curve",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_fan_mode() {
        let mut cfg = AppConfig::load(Path::new("config.toml")).unwrap();
        assert_eq!(cfg.fan_mode_normalized(), "curve");
        cfg.fan.mode = "turbo_bogus".into();
        assert!(cfg.validate().is_err());
    }
}

fn validate_curve(
    name: &str,
    points: &[CurvePoint],
    min_active_level: u8,
    max_level: u8,
    require_min_two: bool,
) -> Result<(), ConfigError> {
    if require_min_two && points.len() < 2 {
        return Err(ConfigError(format!("{name} en az 2 nokta içermelidir")));
    }

    let mut prev_temp: Option<f64> = None;
    for (i, pt) in points.iter().enumerate() {
        if !pt.temp_c.is_finite() {
            return Err(ConfigError(format!(
                "{name}[{i}].temp_c geçerli bir sayı değil"
            )));
        }
        if let Some(prev) = prev_temp {
            if pt.temp_c <= prev {
                return Err(ConfigError(format!(
                    "{name}[{i}].temp_c ({}) önceki noktadan ({}) büyük olmalıdır",
                    pt.temp_c, prev
                )));
            }
        }
        prev_temp = Some(pt.temp_c);

        if pt.level != 0 && pt.level < min_active_level {
            return Err(ConfigError(format!(
                "{name}[{i}].level={} geçersiz: 1..={} aralığı yasaktır (yalnızca 0 veya >={min_active_level})",
                pt.level,
                min_active_level.saturating_sub(1)
            )));
        }
        if pt.level > max_level {
            return Err(ConfigError(format!(
                "{name}[{i}].level={} üst sınırı ({max_level}) aşıyor",
                pt.level
            )));
        }
    }

    Ok(())
}
