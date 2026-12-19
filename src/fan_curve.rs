use crate::config::{CurvePoint, DualFanMode, FanConfig};
use crate::wmi_bios::{HW_MAX_FAN1_LEVEL, HW_MAX_FAN2_LEVEL};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct FanEvalResult {
    pub ewma_cpu_c: Option<f64>,
    pub cpu_level: Option<u8>,
    pub gpu_level: Option<u8>,
    pub ir_level: Option<u8>,
    pub target_fan1_level: u8,
    pub target_fan2_level: u8,
    pub dual_fan_mode: DualFanMode,
    pub driving_source: String,
    pub used_safety_fallback: bool,
}

#[derive(Debug, Clone)]
pub struct FanControllerState {
    ewma_cpu_c: Option<f64>,
    last_cpu_level: Option<u8>,
    last_cpu_temp_at_change: Option<f64>,
    last_gpu_level: Option<u8>,
    last_gpu_temp_at_change: Option<f64>,
    last_ir_level: Option<u8>,
    last_output: Option<(u8, u8)>,
}

impl Default for FanControllerState {
    fn default() -> Self {
        Self::new()
    }
}

impl FanControllerState {
    pub fn new() -> Self {
        Self {
            ewma_cpu_c: None,
            last_cpu_level: None,
            last_cpu_temp_at_change: None,
            last_gpu_level: None,
            last_gpu_temp_at_change: None,
            last_ir_level: None,
            last_output: None,
        }
    }

    /// Stateless single-shot evaluation (used by `victus-ctl probe`).
    /// When `cpu_temp_c` is `None` and `degraded_cpu_floor` is `Some(floor)`,
    /// applies explicit CPU Degraded Mode safety floor alongside GPU/IR curves.
    pub fn evaluate_dry_run(
        cfg: &FanConfig,
        cpu_temp_c: Option<f64>,
        gpu_temp_c: Option<f64>,
        ir_temp_c: Option<f64>,
        degraded_cpu_floor: Option<u8>,
    ) -> FanEvalResult {
        let max_f1 = cfg.max_level.min(HW_MAX_FAN1_LEVEL);
        let cpu_level =
            cpu_temp_c.map(|t| interpolate_level(&cfg.cpu_curve, t, cfg.min_active_level, max_f1));
        let gpu_level =
            gpu_temp_c.map(|t| interpolate_level(&cfg.gpu_curve, t, cfg.min_active_level, max_f1));
        let ir_level = if cfg.ir_curve.is_empty() {
            None
        } else {
            ir_temp_c.map(|t| step_level(&cfg.ir_curve, t, cfg.min_active_level, max_f1))
        };

        let (fan1, fan2, source, fallback) =
            combine_dual_fan(cfg, cpu_level, gpu_level, ir_level, degraded_cpu_floor);
        FanEvalResult {
            ewma_cpu_c: cpu_temp_c,
            cpu_level,
            gpu_level,
            ir_level,
            target_fan1_level: fan1,
            target_fan2_level: fan2,
            dual_fan_mode: cfg.dual_fan_mode,
            driving_source: source,
            used_safety_fallback: fallback,
        }
    }

    /// Stateful evaluation with asymmetric EWMA, +-hysteresis deadband, and slew-rate limiting.
    pub fn step(
        &mut self,
        cfg: &FanConfig,
        cpu_temp_c: Option<f64>,
        gpu_temp_c: Option<f64>,
        ir_temp_c: Option<f64>,
        degraded_cpu_floor: Option<u8>,
    ) -> FanEvalResult {
        let max_f1 = cfg.max_level.min(HW_MAX_FAN1_LEVEL);
        let max_f2 = cfg
            .max_level
            .saturating_add(cfg.gpu_coupled_offset)
            .min(HW_MAX_FAN2_LEVEL);

        let ewma_cpu_c = match (self.ewma_cpu_c, cpu_temp_c) {
            (None, Some(t)) => {
                self.ewma_cpu_c = Some(t);
                Some(t)
            }
            (Some(prev), Some(t)) => {
                let alpha = if t >= prev {
                    cfg.lambda_up
                } else {
                    cfg.lambda_down
                };
                let next = alpha * t + (1.0 - alpha) * prev;
                self.ewma_cpu_c = Some(next);
                Some(next)
            }
            // Never hold stale CPU EWMA if PawnIO disappears!
            (Some(_), None) => {
                self.ewma_cpu_c = None;
                self.last_cpu_level = None;
                self.last_cpu_temp_at_change = None;
                None
            }
            (None, None) => None,
        };

        let cpu_level = ewma_cpu_c.map(|t| {
            eval_with_hysteresis(
                &cfg.cpu_curve,
                t,
                cfg.min_active_level,
                max_f1,
                cfg.hysteresis_c,
                &mut self.last_cpu_level,
                &mut self.last_cpu_temp_at_change,
            )
        });

        let gpu_level = gpu_temp_c.map(|t| {
            eval_with_hysteresis(
                &cfg.gpu_curve,
                t,
                cfg.min_active_level,
                max_f1,
                cfg.hysteresis_c,
                &mut self.last_gpu_level,
                &mut self.last_gpu_temp_at_change,
            )
        });

        let ir_level = if cfg.ir_curve.is_empty() {
            None
        } else {
            ir_temp_c.map(|t| {
                eval_step_with_hysteresis(
                    &cfg.ir_curve,
                    t,
                    cfg.min_active_level,
                    max_f1,
                    cfg.ir_hysteresis_c,
                    &mut self.last_ir_level,
                )
            })
        };

        let (raw_f1, raw_f2, source, fallback) =
            combine_dual_fan(cfg, cpu_level, gpu_level, ir_level, degraded_cpu_floor);

        let (fan1, fan2) = match self.last_output {
            None => (raw_f1, raw_f2),
            Some((prev1, prev2)) => {
                let f1 = apply_slew(
                    prev1,
                    raw_f1,
                    cfg.max_ramp_up_per_tick,
                    cfg.max_ramp_down_per_tick,
                    cfg.min_active_level,
                )
                .min(max_f1);
                let (f1, f2) = match cfg.dual_fan_mode {
                    DualFanMode::Coupled => (
                        f1,
                        apply_coupled_offset(f1, cfg.gpu_coupled_offset).min(max_f2),
                    ),
                    DualFanMode::Independent => {
                        let raw_f2_slewed = apply_slew(
                            prev2,
                            raw_f2,
                            cfg.max_ramp_up_per_tick,
                            cfg.max_ramp_down_per_tick,
                            cfg.min_active_level,
                        )
                        .min(max_f2);
                        clamp_fan_delta(
                            f1,
                            raw_f2_slewed,
                            cfg.max_fan_delta,
                            cfg.min_active_level,
                            max_f1,
                            max_f2,
                        )
                    }
                };
                (f1, f2)
            }
        };
        self.last_output = Some((fan1, fan2));

        FanEvalResult {
            ewma_cpu_c,
            cpu_level,
            gpu_level,
            ir_level,
            target_fan1_level: fan1,
            target_fan2_level: fan2,
            dual_fan_mode: cfg.dual_fan_mode,
            driving_source: source,
            used_safety_fallback: fallback,
        }
    }
}

/// Piecewise-linear interpolation quantized to 1 level (100 RPM).
/// Strictly prevents outputs in `1..(min_active_level)`.
pub fn interpolate_level(
    points: &[CurvePoint],
    temp_c: f64,
    min_active_level: u8,
    max_level: u8,
) -> u8 {
    if points.is_empty() {
        return 0;
    }
    let raw = if temp_c <= points[0].temp_c {
        points[0].level as f64
    } else if temp_c >= points[points.len() - 1].temp_c {
        points[points.len() - 1].level as f64
    } else {
        let mut val = points[points.len() - 1].level as f64;
        for pair in points.windows(2) {
            let (p0, p1) = (pair[0], pair[1]);
            if temp_c >= p0.temp_c && temp_c <= p1.temp_c {
                let span = p1.temp_c - p0.temp_c;
                let t = if span > f64::EPSILON {
                    (temp_c - p0.temp_c) / span
                } else {
                    1.0
                };
                val = p0.level as f64 + t * (p1.level as f64 - p0.level as f64);
                break;
            }
        }
        val
    };

    sanitize_level(
        raw.round().clamp(0.0, u8::MAX as f64) as u8,
        min_active_level,
        max_level,
    )
}

/// Step-threshold lookup matching OGH `SwFanControl.cs:220-240` (`IrFanTuning`).
/// Holds `points[i].level` across `[points[i].temp_c, points[i + 1].temp_c)`.
pub fn step_level(points: &[CurvePoint], temp_c: f64, min_active_level: u8, max_level: u8) -> u8 {
    if points.is_empty() {
        return 0;
    }
    let raw = if temp_c <= points[0].temp_c {
        points[0].level
    } else if temp_c >= points[points.len() - 1].temp_c {
        points[points.len() - 1].level
    } else {
        let mut val = points[0].level;
        for pair in points.windows(2) {
            let (p0, p1) = (pair[0], pair[1]);
            if temp_c >= p0.temp_c && temp_c < p1.temp_c {
                val = p0.level;
                break;
            }
        }
        val
    };
    sanitize_level(raw, min_active_level, max_level)
}

/// Hardware guard: never return 1..=(min_active_level - 1) (100..=1700 RPM).
pub fn sanitize_level(level: u8, min_active_level: u8, max_level: u8) -> u8 {
    if level == 0 {
        0
    } else {
        level.clamp(min_active_level, max_level)
    }
}

pub fn apply_coupled_offset(fan1: u8, offset: u8) -> u8 {
    if fan1 == 0 {
        0
    } else {
        fan1.saturating_add(offset)
    }
}

/// Safety cap on `|fan1 - fan2|` in independent dual-fan mode.
/// Raises the lower fan toward the higher fan; NEVER lowers the hotter fan.
pub fn clamp_fan_delta(
    fan1: u8,
    fan2: u8,
    max_delta: u8,
    min_active_level: u8,
    max_fan1: u8,
    max_fan2: u8,
) -> (u8, u8) {
    if fan1 == 0 && fan2 == 0 {
        return (0, 0);
    }
    if fan2 > fan1.saturating_add(max_delta) {
        let raised = sanitize_level(fan2.saturating_sub(max_delta), min_active_level, max_fan1);
        (raised, fan2)
    } else if fan1 > fan2.saturating_add(max_delta) {
        let raised = sanitize_level(fan1.saturating_sub(max_delta), min_active_level, max_fan2);
        (fan1, raised)
    } else {
        (fan1, fan2)
    }
}

fn eval_with_hysteresis(
    curve: &[CurvePoint],
    temp_c: f64,
    min_active_level: u8,
    max_level: u8,
    hysteresis_c: f64,
    last_level: &mut Option<u8>,
    last_temp: &mut Option<f64>,
) -> u8 {
    let candidate = interpolate_level(curve, temp_c, min_active_level, max_level);
    match (*last_level, *last_temp) {
        (Some(prev_lvl), Some(prev_temp)) if candidate < prev_lvl => {
            if prev_temp - temp_c < hysteresis_c {
                prev_lvl
            } else {
                *last_level = Some(candidate);
                *last_temp = Some(temp_c);
                candidate
            }
        }
        _ => {
            if *last_level != Some(candidate) {
                *last_level = Some(candidate);
                *last_temp = Some(temp_c);
            } else if candidate > last_level.unwrap_or(0) || last_temp.is_none() {
                *last_temp = Some(temp_c);
            } else if let Some(prev_temp) = *last_temp {
                if temp_c > prev_temp {
                    *last_temp = Some(temp_c);
                }
            }
            candidate
        }
    }
}

fn eval_step_with_hysteresis(
    curve: &[CurvePoint],
    temp_c: f64,
    min_active_level: u8,
    max_level: u8,
    ir_hysteresis_c: f64,
    last_level: &mut Option<u8>,
) -> u8 {
    let candidate = step_level(curve, temp_c, min_active_level, max_level);
    if let Some(prev) = *last_level {
        if candidate < prev {
            let trigger_temp = curve
                .iter()
                .find(|pt| sanitize_level(pt.level, min_active_level, max_level) >= prev)
                .map(|pt| pt.temp_c);
            if let Some(t_trig) = trigger_temp {
                if temp_c > t_trig - ir_hysteresis_c {
                    return prev;
                }
            }
        }
    }
    *last_level = Some(candidate);
    candidate
}

fn apply_slew(prev: u8, target: u8, max_up: u8, max_down: u8, min_active_level: u8) -> u8 {
    if target > prev {
        if prev == 0 && target >= min_active_level {
            return target;
        }
        let step = max_up.max(1);
        prev.saturating_add(step).min(target)
    } else if target < prev {
        if target == 0 {
            return 0;
        }
        let step = max_down.max(1);
        prev.saturating_sub(step).max(target).max(min_active_level)
    } else {
        target
    }
}

fn combine_dual_fan(
    cfg: &FanConfig,
    cpu_level: Option<u8>,
    gpu_level: Option<u8>,
    ir_level: Option<u8>,
    degraded_cpu_floor: Option<u8>,
) -> (u8, u8, String, bool) {
    let max_f1 = cfg.max_level.min(HW_MAX_FAN1_LEVEL);
    let max_f2 = cfg
        .max_level
        .saturating_add(cfg.gpu_coupled_offset)
        .min(HW_MAX_FAN2_LEVEL);

    if cpu_level.is_none() && gpu_level.is_none() && ir_level.is_none() {
        // Never allow silent 1800 RPM or 0 RPM if all sensors vanish — use safe cooling park floor.
        let safe = cfg
            .safe_exit_park_level
            .max(degraded_cpu_floor.unwrap_or(0))
            .clamp(cfg.min_active_level, max_f1);
        return (
            safe,
            apply_coupled_offset(safe, cfg.gpu_coupled_offset).min(max_f2),
            "fallback(no-sensor)".into(),
            true,
        );
    }

    if cpu_level.is_none() {
        if let Some(raw_floor) = degraded_cpu_floor {
            let floor = raw_floor.clamp(cfg.min_active_level, max_f1);
            return match cfg.dual_fan_mode {
                DualFanMode::Coupled => {
                    let mut best = floor;
                    let mut source = "degraded-cpu(floor)";
                    if let Some(g) = gpu_level {
                        if g > best {
                            best = g;
                            source = "degraded-cpu+gpu";
                        }
                    }
                    if let Some(ir) = ir_level {
                        if ir > best {
                            best = ir;
                            source = "degraded-cpu+ir";
                        }
                    }
                    let f1 = sanitize_level(best, cfg.min_active_level, max_f1);
                    let f2 = apply_coupled_offset(f1, cfg.gpu_coupled_offset).min(max_f2);
                    (f1, f2, source.into(), true)
                }
                DualFanMode::Independent => {
                    let f1_raw = floor.max(ir_level.unwrap_or(0));
                    let f2_raw = gpu_level.unwrap_or(0).max(ir_level.unwrap_or(0));
                    let f1 = sanitize_level(f1_raw, cfg.min_active_level, max_f1);
                    let f2 = sanitize_level(f2_raw, cfg.min_active_level, max_f2);
                    let (f1, f2) = clamp_fan_delta(
                        f1,
                        f2,
                        cfg.max_fan_delta,
                        cfg.min_active_level,
                        max_f1,
                        max_f2,
                    );
                    let src2 = if ir_level.unwrap_or(0) > gpu_level.unwrap_or(0) {
                        "ir"
                    } else {
                        "gpu"
                    };
                    (f1, f2, format!("degraded-cpu/f2:{src2}"), true)
                }
            };
        }
    }

    match cfg.dual_fan_mode {
        DualFanMode::Coupled => {
            let mut best = 0u8;
            let mut source = "idle";
            if let Some(c) = cpu_level {
                if c >= best {
                    best = c;
                    source = "cpu";
                }
            }
            if let Some(g) = gpu_level {
                if g > best {
                    best = g;
                    source = "gpu";
                }
            }
            if let Some(ir) = ir_level {
                if ir > best {
                    best = ir;
                    source = "ir";
                }
            }
            let f1 = sanitize_level(best, cfg.min_active_level, max_f1);
            let f2 = apply_coupled_offset(f1, cfg.gpu_coupled_offset).min(max_f2);
            (f1, f2, source.into(), false)
        }
        DualFanMode::Independent => {
            let f1_raw = cpu_level.unwrap_or(0).max(ir_level.unwrap_or(0));
            let f2_raw = gpu_level.unwrap_or(0).max(ir_level.unwrap_or(0));
            let f1 = sanitize_level(f1_raw, cfg.min_active_level, max_f1);
            let f2 = sanitize_level(f2_raw, cfg.min_active_level, max_f2);
            let (f1, f2) = clamp_fan_delta(
                f1,
                f2,
                cfg.max_fan_delta,
                cfg.min_active_level,
                max_f1,
                max_f2,
            );
            let src1 = if ir_level.unwrap_or(0) > cpu_level.unwrap_or(0) {
                "ir"
            } else {
                "cpu"
            };
            let src2 = if ir_level.unwrap_or(0) > gpu_level.unwrap_or(0) {
                "ir"
            } else {
                "gpu"
            };
            (f1, f2, format!("f1:{src1}/f2:{src2}"), false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use std::path::Path;

    fn sample_cfg() -> FanConfig {
        FanConfig {
            mode: "curve".into(),
            dual_fan_mode: DualFanMode::Coupled,
            gpu_coupled_offset: 3,
            max_fan_delta: 10,
            safe_exit_park_level: 26,
            min_active_level: 18,
            max_level: 58,
            lambda_up: 0.25,
            lambda_down: 0.08,
            hysteresis_c: 1.5,
            ir_hysteresis_c: 2.0,
            max_ramp_up_per_tick: 4,
            max_ramp_down_per_tick: 2,
            cpu_curve: vec![
                CurvePoint {
                    temp_c: 50.0,
                    level: 18,
                },
                CurvePoint {
                    temp_c: 68.0,
                    level: 18,
                },
                CurvePoint {
                    temp_c: 72.0,
                    level: 23,
                },
                CurvePoint {
                    temp_c: 77.0,
                    level: 31,
                },
                CurvePoint {
                    temp_c: 80.0,
                    level: 36,
                },
                CurvePoint {
                    temp_c: 84.0,
                    level: 41,
                },
                CurvePoint {
                    temp_c: 87.0,
                    level: 48,
                },
                CurvePoint {
                    temp_c: 90.0,
                    level: 58,
                },
            ],
            gpu_curve: vec![
                CurvePoint {
                    temp_c: 68.0,
                    level: 18,
                },
                CurvePoint {
                    temp_c: 72.0,
                    level: 25,
                },
                CurvePoint {
                    temp_c: 77.0,
                    level: 34,
                },
                CurvePoint {
                    temp_c: 80.0,
                    level: 40,
                },
                CurvePoint {
                    temp_c: 83.0,
                    level: 50,
                },
                CurvePoint {
                    temp_c: 85.0,
                    level: 58,
                },
            ],
            ir_curve: vec![
                CurvePoint {
                    temp_c: 40.0,
                    level: 0,
                },
                CurvePoint {
                    temp_c: 55.0,
                    level: 39,
                },
            ],
        }
    }

    #[test]
    fn loads_workspace_config_toml() {
        let cfg = AppConfig::load(Path::new("config.toml")).expect("config.toml must be valid");
        assert_eq!(cfg.system.expected_board_id, "8C99");
        assert_eq!(cfg.system.critical_temp_c, 95.0);
        assert_eq!(cfg.system.max_consecutive_wmi_errors, 3);
        assert_eq!(cfg.fan.ir_hysteresis_c, 2.0);
        assert_eq!(cfg.fan.max_fan_delta, 10);
        assert_eq!(cfg.fan.safe_exit_park_level, 26);
        assert_eq!(cfg.battery_floor_percent(), 60);
        assert_eq!(cfg.max_fan2_level(), 61);
    }

    #[test]
    fn rejects_forbidden_1_to_17_level() {
        let mut cfg = AppConfig::load(Path::new("config.toml")).unwrap();
        cfg.fan.cpu_curve[0].level = 12;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn interpolates_arbitrary_points_at_1_level_resolution() {
        let cfg = sample_cfg();
        assert_eq!(interpolate_level(&cfg.cpu_curve, 40.0, 18, 58), 18);
        assert_eq!(interpolate_level(&cfg.cpu_curve, 65.0, 18, 58), 18);
        assert_eq!(interpolate_level(&cfg.cpu_curve, 70.0, 18, 58), 21); // midpoint 18..23 -> 20.5 -> 21
        assert_eq!(interpolate_level(&cfg.cpu_curve, 80.0, 18, 58), 36);
        assert_eq!(interpolate_level(&cfg.cpu_curve, 82.0, 18, 58), 39); // midpoint 36..41 -> 38.5 -> 39
        assert_eq!(interpolate_level(&cfg.cpu_curve, 95.0, 18, 58), 58);
    }

    #[test]
    fn ir_step_curve_matches_ogh_and_hysteresis() {
        let cfg = sample_cfg();
        assert_eq!(step_level(&cfg.ir_curve, 35.0, 18, 58), 0);
        assert_eq!(step_level(&cfg.ir_curve, 40.0, 18, 58), 0);
        assert_eq!(step_level(&cfg.ir_curve, 51.0, 18, 58), 0);
        assert_eq!(step_level(&cfg.ir_curve, 54.9, 18, 58), 0);
        assert_eq!(step_level(&cfg.ir_curve, 55.0, 18, 58), 39);

        let mut st = FanControllerState::new();
        assert_eq!(
            st.step(&cfg, Some(65.0), Some(50.0), Some(51.0), None)
                .ir_level,
            Some(0)
        );
        assert_eq!(
            st.step(&cfg, Some(65.0), Some(50.0), Some(55.0), None)
                .ir_level,
            Some(39)
        );
        assert_eq!(
            st.step(&cfg, Some(65.0), Some(50.0), Some(57.0), None)
                .ir_level,
            Some(39)
        );
        assert_eq!(
            st.step(&cfg, Some(65.0), Some(50.0), Some(54.5), None)
                .ir_level,
            Some(39)
        );
        assert_eq!(
            st.step(&cfg, Some(65.0), Some(50.0), Some(53.1), None)
                .ir_level,
            Some(39)
        );
        assert_eq!(
            st.step(&cfg, Some(65.0), Some(50.0), Some(53.0), None)
                .ir_level,
            Some(0)
        );
    }

    #[test]
    fn idle_snapshot_matches_live_ogh() {
        let cfg = sample_cfg();
        let res =
            FanControllerState::evaluate_dry_run(&cfg, Some(67.0), Some(52.0), Some(51.0), None);
        assert_eq!(res.ir_level, Some(0));
        assert_eq!(res.target_fan1_level, 18);
        assert_eq!(res.target_fan2_level, 21);
        assert_eq!(res.driving_source, "cpu");
    }

    #[test]
    fn coupled_vs_independent_dual_fan_modes() {
        let mut cfg = sample_cfg();
        let coupled =
            FanControllerState::evaluate_dry_run(&cfg, Some(72.0), Some(80.0), Some(38.0), None);
        assert_eq!(coupled.target_fan1_level, 40);
        assert_eq!(coupled.target_fan2_level, 43);
        assert_eq!(coupled.driving_source, "gpu");

        cfg.dual_fan_mode = DualFanMode::Independent;
        let indep =
            FanControllerState::evaluate_dry_run(&cfg, Some(72.0), Some(80.0), Some(38.0), None);
        // CPU=23, GPU=40 -> max_fan_delta=10 raises Fan1 from 23 to 30 (never lowers GPU=40).
        assert_eq!(indep.target_fan1_level, 30);
        assert_eq!(indep.target_fan2_level, 40);
    }

    #[test]
    fn independent_mode_enforces_max_fan_delta_upward() {
        assert_eq!(clamp_fan_delta(18, 40, 10, 18, 58, 61), (30, 40));
        assert_eq!(clamp_fan_delta(45, 18, 10, 18, 58, 61), (45, 35));
        assert_eq!(clamp_fan_delta(18, 26, 10, 18, 58, 61), (18, 26));
        assert_eq!(clamp_fan_delta(0, 0, 10, 18, 58, 61), (0, 0));
    }

    #[test]
    fn ewma_asymmetry_and_hysteresis_hold() {
        let cfg = sample_cfg();
        let mut st = FanControllerState::new();
        let r0 = st.step(&cfg, Some(80.0), Some(60.0), Some(38.0), None);
        assert_eq!(r0.target_fan1_level, 36);
        assert_eq!(r0.target_fan2_level, 39);

        // Small dip inside hysteresis deadband stays at 36
        let r1 = st.step(&cfg, Some(78.0), Some(60.0), Some(38.0), None);
        assert!(r1.ewma_cpu_c.unwrap() < 80.0);
        assert_eq!(r1.target_fan1_level, 36);

        // Fast jump upward moves EWMA faster than downward (lambda_up=0.25 vs lambda_down=0.08)
        let prev = r1.ewma_cpu_c.unwrap();
        let r2 = st.step(&cfg, Some(90.0), Some(60.0), Some(38.0), None);
        let delta_up = r2.ewma_cpu_c.unwrap() - prev;
        let delta_down = 80.0 - prev;
        assert!(delta_up > delta_down);
    }

    #[test]
    fn no_sensor_and_degraded_cpu_fallbacks_are_safe() {
        let cfg = sample_cfg();

        // All sensors missing -> safe_exit_park_level (26/29), NOT min_active_level (18/21).
        let no_sensor = FanControllerState::evaluate_dry_run(&cfg, None, None, None, None);
        assert_eq!(no_sensor.target_fan1_level, 26);
        assert_eq!(no_sensor.target_fan2_level, 29);
        assert_eq!(no_sensor.driving_source, "fallback(no-sensor)");
        assert!(no_sensor.used_safety_fallback);

        // CPU missing + cool GPU + degraded floor=28 -> 28/31 explicit degraded mode.
        let deg_floor =
            FanControllerState::evaluate_dry_run(&cfg, None, Some(50.0), Some(45.0), Some(28));
        assert_eq!(deg_floor.target_fan1_level, 28);
        assert_eq!(deg_floor.target_fan2_level, 31);
        assert_eq!(deg_floor.driving_source, "degraded-cpu(floor)");
        assert!(deg_floor.used_safety_fallback);

        // CPU missing + hot GPU (80 C -> 40) -> raises above floor to 40/43.
        let deg_gpu =
            FanControllerState::evaluate_dry_run(&cfg, None, Some(80.0), Some(45.0), Some(28));
        assert_eq!(deg_gpu.target_fan1_level, 40);
        assert_eq!(deg_gpu.target_fan2_level, 43);
        assert_eq!(deg_gpu.driving_source, "degraded-cpu+gpu");
        assert!(deg_gpu.used_safety_fallback);

        // Stateful: losing CPU clears stale EWMA instead of holding old 65 C.
        let mut st = FanControllerState::new();
        let r0 = st.step(&cfg, Some(65.0), Some(50.0), Some(45.0), Some(28));
        assert_eq!(r0.ewma_cpu_c, Some(65.0));
        assert_eq!(r0.target_fan1_level, 18);
        let r1 = st.step(&cfg, None, Some(50.0), Some(45.0), Some(28));
        assert_eq!(r1.ewma_cpu_c, None);
        assert!(r1.used_safety_fallback);
        assert_eq!(r1.driving_source, "degraded-cpu(floor)");
        assert!(r1.target_fan1_level > 18);
    }
}
