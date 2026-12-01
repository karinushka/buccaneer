use crate::cooler::{DeviceSnapshot, FanDuty};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::time::Duration;

use crate::error::{BuccaneerError, BuccaneerResult};

/// Defines how multiple thermal sensors are combined into a single input temperature.
#[derive(Debug, Clone, PartialEq)]
#[allow(unused)]
pub enum SensorWeighting {
    /// Use a single sensor by channel label (e.g., "Water Temp" or "0").
    Single(String),
    /// Weighted average across multiple sensor channels (weights must sum > 0.0).
    WeightedAverage(HashMap<String, f32>),
    /// Take the maximum temperature among a set of channels (hotspot tracking).
    Max(Vec<String>),
}

/// Control strategy for determining target fan speed.
#[derive(Debug, Clone, PartialEq)]
#[allow(unused)]
pub enum RegulationStrategy {
    /// PID control targeting a specific setpoint in °C.
    Pid {
        kp: f32,
        ki: f32,
        kd: f32,
        setpoint: f32,
        /// Maximum integral accumulation to prevent windup.
        max_integral: f32,
    },
    /// Custom piecewise-linear speed curve mapping temperature (°C) to FanDuty percentage.
    /// Points must be sorted by temperature ascending; >= 2 points required.
    Curve(Vec<(f32, FanDuty)>),
    /// Fixed constant fan speed.
    Fixed(FanDuty),
}

/// Operating mode and health status of the regulation loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegulationMode {
    /// Normal closed-loop control based on active sensor telemetry.
    Normal,
    /// Commanded duty was clamped by the hardware minimum speed floor (e.g. 20%).
    SpeedFloorActive,
    /// Sensor failure detected; operating in fail-safe fallback mode (100% duty).
    SensorFallback,
    /// System pause or large time delta detected; integral accumulation was zeroed.
    PauseDetected,
}

/// Summary of historical state and telemetry.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoricalSummary {
    /// Rate of change (dT/dt) in °C/sec.
    pub temp_trend_c_per_sec: f32,
    /// Current accumulated integral error.
    pub integral_term: f32,
    /// Duration since the last valid sensor reading was received.
    pub time_since_valid_reading: Duration,
}

/// The pure domain output of a single tick of a `ThermalRegulator`.
#[derive(Debug, Clone, PartialEq)]
pub struct RegulationStep {
    /// The commanded fan duty to be applied to cooling devices.
    pub duty: FanDuty,
    /// The effective temperature (°C) calculated from sensor weighting (`None` if sensors failed).
    pub effective_temp: Option<f32>,
    /// The active operating mode and health status.
    pub mode: RegulationMode,
    /// Summary of historical state and telemetry.
    pub history: HistoricalSummary,
    /// Human-readable status string for TUI and logging.
    pub status_message: String,
}

/// Configuration for a single thermal regulation loop.
#[derive(Debug, Clone, PartialEq)]
pub struct RegulatorConfig {
    /// Unique identifier for this loop.
    pub name: String,
    /// Which sensors to read and how to weight them.
    pub sensors: SensorWeighting,
    /// Active regulation strategy (PID, Curve, or Fixed).
    pub strategy: RegulationStrategy,
    /// Absolute speed floor (e.g., 20% duty to prevent fan stalling or pump cavitation).
    pub speed_floor: FanDuty,
    /// Safe fallback duty applied when sensor readings fail or timeout (e.g. 100% duty).
    pub fail_safe_duty: FanDuty,
    /// Maximum time without valid sensor readings before triggering SensorFallback.
    pub sensor_timeout: Duration,
    /// Maximum expected duration between ticks before assuming loop pause/suspend.
    pub max_tick_delta: Duration,
    /// Maximum allowed rate of change in duty percentage per second (slew rate limiting).
    pub max_slew_rate_per_sec: Option<f32>,
}

/// A deep in-memory domain engine for thermal regulation of a single cooling loop.
#[derive(Debug, Clone)]
pub struct ThermalRegulator {
    config: RegulatorConfig,
    last_temp: Option<f32>,
    last_pid_temp: Option<f32>,
    last_sane_temp: Option<f32>,
    last_duty: FanDuty,
    integral_term: f32,
    time_since_valid_reading: Duration,
    temp_trend_c_per_sec: f32,
}

impl ThermalRegulator {
    /// Creates a new regulator, validating configuration invariants.
    pub fn new(config: RegulatorConfig) -> BuccaneerResult<Self> {
        if config.speed_floor.value() > config.fail_safe_duty.value() {
            return Err(BuccaneerError::Config(
                "speed_floor cannot be greater than fail_safe_duty".to_string(),
            ));
        }

        match &config.sensors {
            SensorWeighting::Single(label) if label.is_empty() => {
                return Err(BuccaneerError::Config(
                    "Single sensor label cannot be empty".to_string(),
                ));
            }
            SensorWeighting::Max(labels) if labels.is_empty() => {
                return Err(BuccaneerError::Config(
                    "Max sensor weighting requires at least one sensor".to_string(),
                ));
            }
            SensorWeighting::WeightedAverage(weights) => {
                if weights.values().any(|w| !w.is_finite() || *w < 0.0) {
                    return Err(BuccaneerError::Config(
                        "Sensor weights must be finite and non-negative".to_string(),
                    ));
                }
                let total: f32 = weights.values().copied().sum();
                if !(total.is_finite() && total > 0.0) {
                    return Err(BuccaneerError::Config(
                        "Sensor weights must sum to a positive finite number".to_string(),
                    ));
                }
            }
            _ => {}
        }

        match &config.strategy {
            RegulationStrategy::Curve(points) => {
                if points.len() < 2 {
                    return Err(BuccaneerError::Config(
                        "Curve strategy requires at least 2 points".to_string(),
                    ));
                }
                if points.iter().any(|(t, _)| !t.is_finite())
                    || points
                        .windows(2)
                        .any(|w| w[0].0.partial_cmp(&w[1].0) != Some(Ordering::Less))
                {
                    return Err(BuccaneerError::Config(
                        "Curve temperature points must be finite and strictly increasing"
                            .to_string(),
                    ));
                }
            }
            RegulationStrategy::Pid {
                kp,
                ki,
                kd,
                setpoint,
                max_integral,
            } => {
                if !kp.is_finite()
                    || !ki.is_finite()
                    || !kd.is_finite()
                    || !setpoint.is_finite()
                    || !max_integral.is_finite()
                {
                    return Err(BuccaneerError::Config(
                        "PID parameters and setpoint must be finite".to_string(),
                    ));
                }
                if *kp < 0.0 || *ki < 0.0 || *kd < 0.0 || *max_integral < 0.0 {
                    return Err(BuccaneerError::Config(
                        "PID gains and max_integral must be non-negative".to_string(),
                    ));
                }
            }
            RegulationStrategy::Fixed(_) => {}
        }

        if let Some(rate) = config.max_slew_rate_per_sec
            && (!rate.is_finite() || rate < 0.0)
        {
            return Err(BuccaneerError::Config(
                "max_slew_rate_per_sec must be finite and non-negative".to_string(),
            ));
        }

        let speed_floor = config.speed_floor;
        Ok(Self {
            config,
            last_temp: None,
            last_pid_temp: None,
            last_sane_temp: None,
            last_duty: speed_floor,
            integral_term: 0.0,
            time_since_valid_reading: Duration::ZERO,
            temp_trend_c_per_sec: 0.0,
        })
    }

    /// Sets a new target temperature setpoint (clamped to `0.0..=100.0`) if the strategy is PID.
    /// Non-finite inputs are ignored.
    pub fn set_target_temp(&mut self, target: f32) {
        if !target.is_finite() {
            return;
        }
        if let RegulationStrategy::Pid {
            ref mut setpoint, ..
        } = self.config.strategy
        {
            *setpoint = target.clamp(0.0, 100.0);
        }
    }

    /// Returns the current target temperature setpoint (or 0.0 if not PID).
    pub fn target_temp(&self) -> f32 {
        match self.config.strategy {
            RegulationStrategy::Pid { setpoint, .. } => setpoint,
            _ => 0.0,
        }
    }

    fn valid_temp(snapshot: &DeviceSnapshot, label: &str) -> Option<f32> {
        snapshot
            .temperatures
            .get(label)
            .copied()
            .filter(|t| t.is_finite() && *t > 0.0)
    }

    /// Resolves the effective temperature from the snapshot according to `SensorWeighting`.
    fn resolve_temperature(&self, snapshot: &DeviceSnapshot) -> Option<f32> {
        match &self.config.sensors {
            SensorWeighting::Single(label) => Self::valid_temp(snapshot, label),
            SensorWeighting::Max(labels) => labels
                .iter()
                .filter_map(|label| Self::valid_temp(snapshot, label))
                .reduce(f32::max),
            SensorWeighting::WeightedAverage(weights) => {
                let (sum_val, sum_weight) = weights
                    .iter()
                    .filter(|(_, w)| **w > 0.0)
                    .filter_map(|(label, &w)| Self::valid_temp(snapshot, label).map(|t| (t * w, w)))
                    .fold((0.0_f32, 0.0_f32), |(sv, sw), (v, w)| (sv + v, sw + w));
                (sum_weight > 0.0).then_some(sum_val / sum_weight)
            }
        }
    }

    fn historical_summary(&self) -> HistoricalSummary {
        HistoricalSummary {
            temp_trend_c_per_sec: self.temp_trend_c_per_sec,
            integral_term: self.integral_term,
            time_since_valid_reading: self.time_since_valid_reading,
        }
    }

    fn evaluate_strategy(&mut self, temp: f32, dt_secs: f32, is_pause: bool) -> f32 {
        let floor = f32::from(self.config.speed_floor.value());
        match &self.config.strategy {
            RegulationStrategy::Fixed(duty) => f32::from(duty.value()),
            RegulationStrategy::Curve(points) => {
                let first = &points[0];
                let last = &points[points.len() - 1];
                if temp <= first.0 {
                    f32::from(first.1.value())
                } else if temp >= last.0 {
                    f32::from(last.1.value())
                } else if let Some(pair) =
                    points.windows(2).find(|w| temp >= w[0].0 && temp <= w[1].0)
                {
                    let t_span = pair[1].0 - pair[0].0;
                    let d0 = f32::from(pair[0].1.value());
                    let d1 = f32::from(pair[1].1.value());
                    let frac = (temp - pair[0].0) / t_span;
                    d0 + frac * (d1 - d0)
                } else {
                    f32::from(first.1.value())
                }
            }
            RegulationStrategy::Pid {
                kp,
                ki,
                kd,
                setpoint,
                max_integral,
            } => {
                let p_error = temp - *setpoint;
                let d_error = match self.last_pid_temp {
                    Some(prev_pid_t) if dt_secs > 0.0 && !is_pause => (temp - prev_pid_t) / dt_secs,
                    _ => 0.0,
                };
                self.last_pid_temp = Some(temp);

                let pd_out = *kp * p_error + *kd * d_error;
                let pid_out = pd_out + *ki * self.integral_term;

                if !is_pause && dt_secs > 0.0 {
                    let max_headroom = 100.0 - floor;
                    let saturated_high = pid_out >= max_headroom && p_error > 0.0;
                    let saturated_low = pid_out <= 0.0 && p_error < 0.0;
                    if !saturated_high && !saturated_low {
                        self.integral_term = (self.integral_term + p_error * dt_secs)
                            .clamp(-*max_integral, *max_integral);
                    }
                }

                floor + pd_out + *ki * self.integral_term
            }
        }
    }

    /// Executes a single regulation step given the latest bulk telemetry and elapsed time.
    pub fn step(&mut self, snapshot: &DeviceSnapshot, dt: Duration) -> RegulationStep {
        let dt_secs = dt.as_secs_f32();
        let is_pause = dt > self.config.max_tick_delta;
        let mut mode = if is_pause {
            self.integral_term = 0.0;
            RegulationMode::PauseDetected
        } else {
            RegulationMode::Normal
        };

        let temp = match self.resolve_temperature(snapshot) {
            Some(t) => {
                self.last_sane_temp = Some(t);
                if let Some(prev_t) = self.last_temp
                    && dt_secs > 0.0
                    && !is_pause
                {
                    self.temp_trend_c_per_sec = (t - prev_t) / dt_secs;
                }
                self.last_temp = Some(t);
                self.time_since_valid_reading = Duration::ZERO;
                t
            }
            None => {
                self.time_since_valid_reading = self.time_since_valid_reading.saturating_add(dt);
                match self.last_sane_temp {
                    Some(last) if self.time_since_valid_reading <= self.config.sensor_timeout => {
                        // Use last sane temp during brief dropouts within timeout
                        last
                    }
                    _ => {
                        let duty = self.config.fail_safe_duty;
                        self.last_duty = duty;
                        return RegulationStep {
                            duty,
                            effective_temp: None,
                            mode: RegulationMode::SensorFallback,
                            history: self.historical_summary(),
                            status_message: format!(
                                "FAIL-SAFE: Sensor reading missing for {:?}. Commanding safe duty: {}%",
                                self.time_since_valid_reading,
                                duty.value()
                            ),
                        };
                    }
                }
            }
        };

        let floor = f32::from(self.config.speed_floor.value());
        let raw_duty_val = self.evaluate_strategy(temp, dt_secs, is_pause);

        let mut target_duty_val = if !raw_duty_val.is_finite() {
            f32::from(self.last_duty.value())
        } else if raw_duty_val < floor {
            if mode != RegulationMode::PauseDetected {
                mode = RegulationMode::SpeedFloorActive;
            }
            floor
        } else {
            raw_duty_val.clamp(floor, 100.0)
        };

        // Apply slew rate limiting unless paused (so we jump immediately on wake)
        if !is_pause
            && dt_secs > 0.0
            && let Some(max_slew) = self.config.max_slew_rate_per_sec
        {
            let prev_duty = f32::from(self.last_duty.value());
            let max_change = max_slew * dt_secs;
            let change = target_duty_val - prev_duty;
            if change.abs() > max_change {
                target_duty_val = (prev_duty + change.signum() * max_change).clamp(floor, 100.0);
            }
        }

        let final_duty = if target_duty_val.is_finite() {
            FanDuty::new(target_duty_val.clamp(floor, 100.0).round() as u8)
                .unwrap_or(self.last_duty)
        } else {
            self.last_duty
        };
        self.last_duty = final_duty;

        let status_msg = match mode {
            RegulationMode::Normal => {
                format!("Normal: {:.1}°C -> Duty {}%", temp, final_duty.value())
            }
            RegulationMode::SpeedFloorActive => format!(
                "SpeedFloor: {:.1}°C -> Clamped {}%",
                temp,
                final_duty.value()
            ),
            RegulationMode::PauseDetected => format!(
                "PauseDetected (dt={:?}): Integral zeroed -> Duty {}%",
                dt,
                final_duty.value()
            ),
            RegulationMode::SensorFallback => {
                format!(
                    "FAIL-SAFE: Sensor reading missing for {:?}. Commanding safe duty: {}%",
                    self.time_since_valid_reading,
                    final_duty.value()
                )
            }
        };

        RegulationStep {
            duty: final_duty,
            effective_temp: Some(temp),
            mode,
            history: self.historical_summary(),
            status_message: status_msg,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_test_config() -> RegulatorConfig {
        RegulatorConfig {
            name: "TestRegulator".to_string(),
            sensors: SensorWeighting::Single("CPU".to_string()),
            strategy: RegulationStrategy::Pid {
                kp: 8.0,
                ki: 0.4,
                kd: 4.0,
                setpoint: 40.0,
                max_integral: 50.0,
            },
            speed_floor: FanDuty::new(20).unwrap(),
            fail_safe_duty: FanDuty::new(100).unwrap(),
            sensor_timeout: Duration::from_secs(10),

            max_tick_delta: Duration::from_secs(30),
            max_slew_rate_per_sec: None,
        }
    }

    #[test]
    fn test_normal_pid_response() {
        let mut reg = ThermalRegulator::new(default_test_config()).unwrap();
        let mut snap = DeviceSnapshot::default();
        snap.temperatures.insert("CPU".to_string(), 42.0); // 2°C above target 40.0

        let step1 = reg.step(&snap, Duration::from_secs(1));
        assert!(step1.duty.value() > 20);
        assert_eq!(step1.mode, RegulationMode::Normal);

        // Further heating increases duty and integral accumulation
        snap.temperatures.insert("CPU".to_string(), 45.0); // 5°C above target 40.0
        let step2 = reg.step(&snap, Duration::from_secs(1));
        assert!(step2.duty.value() > step1.duty.value());
    }

    #[test]
    fn test_hotspot_sensor_weighting_with_partial_dropouts() {
        let mut cfg = default_test_config();
        cfg.sensors = SensorWeighting::Max(vec![
            "CPU".to_string(),
            "GPU".to_string(),
            "Missing".to_string(),
        ]);
        let mut reg = ThermalRegulator::new(cfg).unwrap();

        let mut snap = DeviceSnapshot::default();
        snap.temperatures.insert("CPU".to_string(), 45.0);
        snap.temperatures.insert("GPU".to_string(), 65.0); // Hotspot!

        let step = reg.step(&snap, Duration::from_secs(1));
        assert_eq!(step.effective_temp, Some(65.0));
        assert_ne!(step.mode, RegulationMode::SensorFallback);
    }

    #[test]
    fn test_laptop_sleep_resume_anti_windup() {
        let mut reg = ThermalRegulator::new(default_test_config()).unwrap();
        let mut snap = DeviceSnapshot::default();
        snap.temperatures.insert("CPU".to_string(), 45.0);

        let _ = reg.step(&snap, Duration::from_secs(1));
        assert!(reg.integral_term > 0.0);

        // Simulate 60-second laptop sleep (exceeds max_tick_delta = 30s)
        let step_sleep = reg.step(&snap, Duration::from_secs(60));
        assert_eq!(step_sleep.mode, RegulationMode::PauseDetected);
        assert_eq!(reg.integral_term, 0.0);
        assert_eq!(step_sleep.history.integral_term, 0.0);
    }

    #[test]
    fn test_minimum_speed_floor_clamping() {
        let mut reg = ThermalRegulator::new(default_test_config()).unwrap();
        let mut snap = DeviceSnapshot::default();
        snap.temperatures.insert("CPU".to_string(), 25.0); // Well below setpoint 40.0°C

        let step = reg.step(&snap, Duration::from_secs(1));
        assert_eq!(step.duty.value(), 20);
        assert_eq!(step.mode, RegulationMode::SpeedFloorActive);
    }

    #[test]
    fn test_complete_sensor_loss_fail_safe() {
        let mut reg = ThermalRegulator::new(default_test_config()).unwrap();
        let empty_snap = DeviceSnapshot::default(); // No sensors at all!

        // Exceed sensor_timeout (10s)
        let step = reg.step(&empty_snap, Duration::from_secs(11));
        assert_eq!(step.mode, RegulationMode::SensorFallback);
        assert_eq!(step.duty.value(), 100); // Emergency 100% duty!
    }

    #[test]
    fn test_weighted_average_sensor_weighting() {
        let mut cfg = default_test_config();
        let mut weights = HashMap::new();
        weights.insert("CPU".to_string(), 2.0);
        weights.insert("GPU".to_string(), 1.0);
        cfg.sensors = SensorWeighting::WeightedAverage(weights);
        let mut reg = ThermalRegulator::new(cfg).unwrap();

        let mut snap = DeviceSnapshot::default();
        snap.temperatures.insert("CPU".to_string(), 60.0);
        snap.temperatures.insert("GPU".to_string(), 75.0);

        let step = reg.step(&snap, Duration::from_secs(1));
        assert_eq!(step.effective_temp, Some(65.0));
    }

    #[test]
    fn test_curve_strategy_interpolation() {
        let mut cfg = default_test_config();
        cfg.strategy = RegulationStrategy::Curve(vec![
            (30.0, FanDuty::new(20).unwrap()),
            (70.0, FanDuty::new(100).unwrap()),
        ]);
        let mut reg = ThermalRegulator::new(cfg).unwrap();

        let mut snap = DeviceSnapshot::default();
        snap.temperatures.insert("CPU".to_string(), 50.0); // Midway between 30°C and 70°C

        let step = reg.step(&snap, Duration::from_secs(1));
        assert_eq!(step.duty.value(), 60);
    }

    #[test]
    fn test_fixed_strategy() {
        let mut cfg = default_test_config();
        cfg.strategy = RegulationStrategy::Fixed(FanDuty::new(65).unwrap());
        let mut reg = ThermalRegulator::new(cfg).unwrap();

        let mut snap = DeviceSnapshot::default();
        snap.temperatures.insert("CPU".to_string(), 30.0);

        let step = reg.step(&snap, Duration::from_secs(1));
        assert_eq!(step.duty.value(), 65);
    }

    #[test]
    fn test_rejects_invalid_configs() {
        let mut bad_floor = default_test_config();
        bad_floor.speed_floor = FanDuty::new(80).unwrap();
        bad_floor.fail_safe_duty = FanDuty::new(50).unwrap();
        assert!(ThermalRegulator::new(bad_floor).is_err());

        let mut bad_integral = default_test_config();
        bad_integral.strategy = RegulationStrategy::Pid {
            kp: 8.0,
            ki: 0.4,
            kd: 4.0,
            setpoint: 40.0,
            max_integral: -1.0,
        };
        assert!(ThermalRegulator::new(bad_integral).is_err());

        let mut nan_curve = default_test_config();
        nan_curve.strategy = RegulationStrategy::Curve(vec![
            (30.0, FanDuty::new(20).unwrap()),
            (f32::NAN, FanDuty::new(80).unwrap()),
        ]);
        assert!(ThermalRegulator::new(nan_curve).is_err());

        let mut empty_max = default_test_config();
        empty_max.sensors = SensorWeighting::Max(vec![]);
        assert!(ThermalRegulator::new(empty_max).is_err());

        let mut zero_weights = default_test_config();
        zero_weights.sensors =
            SensorWeighting::WeightedAverage(HashMap::from([("CPU".to_string(), 0.0)]));
        assert!(ThermalRegulator::new(zero_weights).is_err());
    }

    #[test]
    fn test_ignores_non_finite_temperatures() {
        let mut reg = ThermalRegulator::new(default_test_config()).unwrap();
        let mut snap = DeviceSnapshot::default();
        snap.temperatures.insert("CPU".to_string(), f32::INFINITY);

        let step = reg.step(&snap, Duration::from_secs(1));
        assert_eq!(step.mode, RegulationMode::SensorFallback);
        assert_eq!(step.duty.value(), 100);
    }

    #[test]
    fn test_set_target_temp_clamps_and_ignores_non_finite() {
        let mut reg = ThermalRegulator::new(default_test_config()).unwrap();
        reg.set_target_temp(150.0);
        assert_eq!(reg.target_temp(), 100.0);
        reg.set_target_temp(-5.0);
        assert_eq!(reg.target_temp(), 0.0);
        reg.set_target_temp(f32::NAN);
        assert_eq!(reg.target_temp(), 0.0);
        reg.set_target_temp(f32::INFINITY);
        assert_eq!(reg.target_temp(), 0.0);
    }
}
