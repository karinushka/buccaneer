use crate::ipc::AppState;
use log::{info, warn};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use tiny_http::Server;

pub struct MetricsServer {
    _handle: JoinHandle<()>,
}

impl MetricsServer {
    /// Spawns the HTTP metrics server on the specified port.
    pub fn start(
        port: u16,
        shared_state: Arc<RwLock<Option<AppState>>>,
    ) -> crate::error::BuccaneerResult<Self> {
        let addr = format!("0.0.0.0:{}", port);
        let server = Server::http(&addr).map_err(|e| {
            crate::error::BuccaneerError::Config(format!(
                "Failed to start metrics server on {}: {}",
                addr, e
            ))
        })?;

        info!("Prometheus metrics server listening on http://{}", addr);

        let handle = thread::spawn(move || {
            for request in server.incoming_requests() {
                let state_lock = shared_state.read().unwrap();
                let body = if let Some(ref state) = *state_lock {
                    format_prometheus_metrics(state)
                } else {
                    String::new()
                };

                let response = tiny_http::Response::from_string(body)
                    .with_status_code(200)
                    .with_header(
                        tiny_http::Header::from_bytes(
                            &b"Content-Type"[..],
                            &b"text/plain; version=0.0.4; charset=utf-8"[..],
                        )
                        .unwrap(),
                    );

                if let Err(e) = request.respond(response) {
                    warn!("Failed to respond to metrics request: {}", e);
                }
            }
        });

        Ok(Self { _handle: handle })
    }
}

/// Formats the global snapshot and regulator states into standard Prometheus text exposition format.
pub fn format_prometheus_metrics(state: &AppState) -> String {
    let mut out = String::new();

    // 1. Temperatures
    out.push_str("# HELP buccaneer_temperature_celsius Current temperature reading in Celsius\n");
    out.push_str("# TYPE buccaneer_temperature_celsius gauge\n");

    let mut temps: Vec<_> = state.global_snapshot.temperatures.iter().collect();
    temps.sort_by_key(|(k, _)| (*k).clone());

    for (k, &temp) in temps {
        if let Some((device, sensor)) = split_fully_qualified(k) {
            out.push_str(&format!(
                "buccaneer_temperature_celsius{{device=\"{}\",sensor=\"{}\"}} {:.2}\n",
                device, sensor, temp
            ));
        }
    }

    // 2. Fan Speeds (RPM)
    out.push_str("\n# HELP buccaneer_fan_speed_rpm Current fan speed in RPM\n");
    out.push_str("# TYPE buccaneer_fan_speed_rpm gauge\n");

    let mut fans: Vec<_> = state.global_snapshot.fan_rpms.iter().collect();
    fans.sort_by_key(|(k, _)| (*k).clone());

    for (k, &rpm) in fans {
        if let Some((device, fan)) = split_fully_qualified(k) {
            out.push_str(&format!(
                "buccaneer_fan_speed_rpm{{device=\"{}\",fan=\"{}\"}} {}\n",
                device, fan, rpm
            ));
        }
    }

    // 3. Fan Duties (Percent)
    out.push_str("\n# HELP buccaneer_fan_duty_percent Current fan duty cycle in percent\n");
    out.push_str("# TYPE buccaneer_fan_duty_percent gauge\n");
    for reg in &state.regulators {
        if let Some(last_duty) = reg.fan_history.last() {
            out.push_str(&format!(
                "buccaneer_fan_duty_percent{{device=\"{}\"}} {}\n",
                reg.name, last_duty
            ));
        }
    }

    out
}

fn split_fully_qualified(s: &str) -> Option<(&str, &str)> {
    s.split_once('/')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cooler::DeviceSnapshot;
    use crate::ipc::RegulatorState;
    use std::collections::HashMap;

    #[test]
    fn test_format_prometheus_metrics() {
        let reg = RegulatorState {
            name: "Front Hydro".to_string(),
            device_name: "Grid".to_string(),
            target: 40.0,
            temp_history: vec![(0.0, 38.5)],
            fan_history: vec![45],
            status_text: "OK".to_string(),
            all_temperatures: HashMap::new(),
        };

        let mut global_snap = DeviceSnapshot::default();
        global_snap
            .temperatures
            .insert("Hydro Platinum/Liquid".to_string(), 38.5);
        global_snap
            .temperatures
            .insert("Hydro Platinum/VRM".to_string(), 50.0);
        global_snap
            .fan_rpms
            .insert("Hydro Platinum/Fan 1".to_string(), 1200);

        let state = AppState {
            regulators: vec![reg],
            global_snapshot: global_snap,
        };

        let output = format_prometheus_metrics(&state);
        assert!(output.contains("# HELP buccaneer_temperature_celsius"));
        assert!(output.contains(
            "buccaneer_temperature_celsius{device=\"Hydro Platinum\",sensor=\"Liquid\"} 38.50"
        ));
        assert!(output.contains(
            "buccaneer_temperature_celsius{device=\"Hydro Platinum\",sensor=\"VRM\"} 50.00"
        ));
        assert!(
            output
                .contains("buccaneer_fan_speed_rpm{device=\"Hydro Platinum\",fan=\"Fan 1\"} 1200")
        );
        assert!(output.contains("buccaneer_fan_duty_percent{device=\"Front Hydro\"} 45"));
    }
}
