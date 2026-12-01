use crate::cooler::split_qualified_name;
use crate::error::{BuccaneerError, BuccaneerResult};
use crate::ipc::AppState;
use log::{info, warn};
use std::borrow::Cow;
use std::fmt::Write;
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use tiny_http::{Header, Response, Server};

pub struct MetricsServer {
    _handle: JoinHandle<()>,
}

impl MetricsServer {
    /// Spawns the HTTP metrics server on the specified port.
    pub fn start(port: u16, shared_state: Arc<RwLock<Option<AppState>>>) -> BuccaneerResult<Self> {
        let addr = format!("0.0.0.0:{port}");
        let server = Server::http(&addr).map_err(|e| {
            BuccaneerError::Ipc(format!("Failed to start metrics server on {addr}: {e}"))
        })?;
        let content_type = Header::from_bytes(
            &b"Content-Type"[..],
            &b"text/plain; version=0.0.4; charset=utf-8"[..],
        )
        .map_err(|()| BuccaneerError::Ipc("Invalid Prometheus Content-Type header".to_string()))?;

        info!("Prometheus metrics server listening on http://{}", addr);

        let handle = thread::spawn(move || {
            for request in server.incoming_requests() {
                let body = {
                    let state_lock = shared_state.read().unwrap_or_else(|e| e.into_inner());
                    state_lock
                        .as_ref()
                        .map(format_prometheus_metrics)
                        .unwrap_or_default()
                };

                let response = Response::from_string(body)
                    .with_status_code(200)
                    .with_header(content_type.clone());

                if let Err(e) = request.respond(response) {
                    warn!("Failed to respond to metrics request: {}", e);
                }
            }
        });

        Ok(Self { _handle: handle })
    }
}

/// Formats the global snapshot and regulator states into Prometheus text exposition format.
pub fn format_prometheus_metrics(state: &AppState) -> String {
    let mut out = String::new();

    // 1. Temperatures
    out.push_str("# HELP buccaneer_temperature_celsius Current temperature reading in Celsius\n");
    out.push_str("# TYPE buccaneer_temperature_celsius gauge\n");

    let mut temps: Vec<_> = state.global_snapshot.temperatures.iter().collect();
    temps.sort_by_key(|(k, _)| k.as_str());

    for (k, &temp) in temps {
        if let Some((device, sensor)) = split_qualified_name(k) {
            let _ = writeln!(
                out,
                "buccaneer_temperature_celsius{{device=\"{}\",sensor=\"{}\"}} {:.2}",
                escape_prom_label(device),
                escape_prom_label(sensor),
                temp
            );
        }
    }

    // 2. Fan Speeds (RPM)
    out.push_str("\n# HELP buccaneer_fan_speed_rpm Current fan speed in RPM\n");
    out.push_str("# TYPE buccaneer_fan_speed_rpm gauge\n");

    let mut fans: Vec<_> = state.global_snapshot.fan_rpms.iter().collect();
    fans.sort_by_key(|(k, _)| k.as_str());

    for (k, &rpm) in fans {
        if let Some((device, fan)) = split_qualified_name(k) {
            let _ = writeln!(
                out,
                "buccaneer_fan_speed_rpm{{device=\"{}\",fan=\"{}\"}} {}",
                escape_prom_label(device),
                escape_prom_label(fan),
                rpm
            );
        }
    }

    // 3. Fan Duties (Percent) — preserves the `device` label for dashboard compatibility.
    out.push_str("\n# HELP buccaneer_fan_duty_percent Current fan duty cycle in percent\n");
    out.push_str("# TYPE buccaneer_fan_duty_percent gauge\n");
    for reg in &state.regulators {
        if let Some(last_duty) = reg.fan_history.last() {
            let _ = writeln!(
                out,
                "buccaneer_fan_duty_percent{{device=\"{}\"}} {}",
                escape_prom_label(&reg.name),
                last_duty
            );
        }
    }

    out
}

/// Escapes Prometheus exposition format label values (`\`, `"`, and `\n`).
fn escape_prom_label(value: &str) -> Cow<'_, str> {
    if !value.contains(['\\', '"', '\n']) {
        return Cow::Borrowed(value);
    }
    let mut escaped = String::with_capacity(value.len() + 4);
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            other => escaped.push(other),
        }
    }
    Cow::Owned(escaped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cooler::DeviceSnapshot;
    use crate::ipc::RegulatorState;

    #[test]
    fn test_format_prometheus_metrics() {
        let reg = RegulatorState {
            name: "Front Hydro".to_string(),
            target: 40.0,
            temp_history: vec![(0.0, 38.5)],
            fan_history: vec![45],
            status_text: "OK".to_string(),
            associated_devices: Vec::new(),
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

    #[test]
    fn test_escapes_prometheus_label_values() {
        let reg = RegulatorState {
            name: "Loop \"A\"\n\\1".to_string(),
            target: 40.0,
            temp_history: vec![],
            fan_history: vec![60],
            status_text: String::new(),
            associated_devices: Vec::new(),
        };
        let state = AppState {
            regulators: vec![reg],
            global_snapshot: DeviceSnapshot::default(),
        };
        let output = format_prometheus_metrics(&state);
        assert!(
            output.contains("buccaneer_fan_duty_percent{device=\"Loop \\\"A\\\"\\n\\\\1\"} 60")
        );
    }
}
