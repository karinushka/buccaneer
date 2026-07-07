use crate::error::{BuccaneerError, BuccaneerResult};
use crate::ipc::AppState;
use log::info;
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};

pub struct MetricsServer {
    _handle: JoinHandle<()>,
}

impl MetricsServer {
    /// Starts a Prometheus HTTP metrics server on the specified port in a background thread.
    pub fn start(port: u16, shared_state: Arc<RwLock<Option<AppState>>>) -> BuccaneerResult<Self> {
        let server_addr = format!("0.0.0.0:{}", port);
        let server = tiny_http::Server::http(&server_addr).map_err(|e| {
            BuccaneerError::Config(format!(
                "Failed to bind HTTP metrics server on {}: {}",
                server_addr, e
            ))
        })?;

        info!(
            "Prometheus metrics server listening on http://{}",
            server_addr
        );

        let handle = thread::spawn(move || {
            for request in server.incoming_requests() {
                if request.url() == "/metrics" {
                    let state_lock = shared_state.read().unwrap();
                    if let Some(ref state) = *state_lock {
                        let body = format_prometheus_metrics(state);
                        let response = tiny_http::Response::from_string(body).with_header(
                            tiny_http::Header::from_bytes(
                                &b"Content-Type"[..],
                                &b"text/plain; version=0.0.4"[..],
                            )
                            .unwrap(),
                        );
                        let _ = request.respond(response);
                    } else {
                        let _ = request.respond(
                            tiny_http::Response::from_string("No metrics cached yet")
                                .with_status_code(503),
                        );
                    }
                } else {
                    let _ = request.respond(
                        tiny_http::Response::from_string("Not Found").with_status_code(404),
                    );
                }
            }
        });

        Ok(Self { _handle: handle })
    }
}

/// Formats an `AppState` snapshot into standard Prometheus text exposition format.
pub fn format_prometheus_metrics(state: &AppState) -> String {
    let mut out = String::new();
    let mut exported_temps = std::collections::HashSet::new();

    out.push_str("# HELP buccaneer_temperature_celsius Current temperature reading in Celsius\n");
    out.push_str("# TYPE buccaneer_temperature_celsius gauge\n");
    for reg in &state.regulators {
        for (sensor_label, &temp) in &reg.all_temperatures {
            let metric_key = format!("{}-{}", reg.device_name, sensor_label);
            if !exported_temps.contains(&metric_key) {
                exported_temps.insert(metric_key);
                out.push_str(&format!(
                    "buccaneer_temperature_celsius{{device=\"{}\",sensor=\"{}\"}} {:.2}\n",
                    reg.device_name, sensor_label, temp
                ));
            }
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::RegulatorState;
    use std::collections::HashMap;

    #[test]
    fn test_format_prometheus_metrics() {
        let mut temps = HashMap::new();
        temps.insert("Liquid".to_string(), 38.5);
        temps.insert("VRM".to_string(), 50.0);

        let reg = RegulatorState {
            name: "Front Hydro".to_string(),
            device_name: "Hydro Platinum".to_string(),
            target: 40.0,
            temp_history: vec![(0.0, 38.5)],
            fan_history: vec![45],
            status_text: "OK".to_string(),
            all_temperatures: temps,
        };

        let state = AppState {
            regulators: vec![reg],
        };

        let output = format_prometheus_metrics(&state);
        assert!(output.contains("# HELP buccaneer_temperature_celsius"));
        assert!(output.contains(
            "buccaneer_temperature_celsius{device=\"Hydro Platinum\",sensor=\"Liquid\"} 38.50"
        ));
        assert!(output.contains(
            "buccaneer_temperature_celsius{device=\"Hydro Platinum\",sensor=\"VRM\"} 50.00"
        ));
        assert!(output.contains("buccaneer_fan_duty_percent{device=\"Front Hydro\"} 45"));
    }
}
