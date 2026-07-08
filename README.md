# Buccaneer Fan Controller

Buccaneer is a decoupled system-wide thermal regulation engine and real-time TUI dashboard written in Rust. It regulates fan speeds and liquid cooling pumps on Corsair controllers (Hydro Platinum AIO, Commander Pro, and Commander Core/Core XT/ST series) based on arbitrary temperature inputs, supporting cross-device control loops over a local UNIX domain socket IPC architecture.

 Buccaneer splits the system into two processes:
- **The Daemon (`buccaneer daemon`)**: A background service that runs as a standalone daemon, driving sensors and fans. It features safe startup duty initialization, FS config hot-reloading with validation rollback, and an optional Prometheus exporter.
- **The UI (`buccaneer ui`)**: A real-time terminal user interface (TUI) dashboard that connects via UNIX socket `/tmp/buccaneer.socket`. Features a 1-second auto-reconnection loop that stays active even if the daemon crashes or restarts.

![Animated screenshot of Buccaneer in operation.](images/screenshot.gif)

## Features

- **Decoupled Thermal Grid**: Define control loops independently of hardware. Set case fans or radiator pumps on multiple different physical devices to react to a single coolant temperature sensor on another device (or host OS sensors).
- **PID Control with Anti-Windup**: Integrates advanced anti-windup clamping to prevent fans from staying loud after system sleep/resume or prolonged periods of over-cooling.
- **Proactive Stale Socket Probing**: The daemon validates UNIX socket status on startup, automatically unlinking stale/dead socket files and binding with strict `0600` owner-only file permissions.
- **Live Config Hot-Reloading**: Debounces disk flushes (100ms) on configuration changes. If validation fails, it absorbs the error, logs a warning, and continues running on the last known good configuration.
- **Prometheus Telemetry**: Includes an HTTP metrics server (`tiny_http`) to export sensor temperatures and fan duty percentages to Prometheus.

---

## How It Works

Buccaneer organizes temperature sensors and fan actuators into a system-wide unified grid:

1.  **Read (Unified Polling)**: The daemon polls all active hardware devices in parallel on every tick, prefixing local sensor names with their parent device name to construct a single `GlobalSystemSnapshot` (e.g. `Map["Front Cmdr/GPU Exhaust"] -> 39.5`).
2.  **Evaluate**: Independent PID/Curve regulation loops evaluate their target speeds against this global snapshot.
3.  **Write (Consolidated Batching)**: Loop outputs are aggregated into a per-device map (`Map[DeviceName, Map[FanLabel, FanDuty]]`). The daemon locks each device's mutex **exactly once** to execute a consolidated write batch.

---

## Installation & Running

### Build the application
```bash
cargo build --release
```

### Running the Daemon
Start the background controller service (it can be run in the background or foreground). To enable elevated privileges for HID USB access, run with `sudo` (or adjust your `/dev/hidraw*` group permissions).

```bash
# Run with default settings (loads buccaneer.toml, binds to /tmp/buccaneer.socket)
buccaneer daemon

# Run in mock mode (simulates devices and ticks in the foreground)
buccaneer daemon --mock --debug

# Run with custom socket path and CLI target override (set target to 38.0°C)
buccaneer daemon --socket /tmp/my.socket --target 38
```

### Running the TUI Client
Start the frontend monitoring dashboard on the same machine. It does **not** require elevated privileges.

```bash
# Run using the default socket path
buccaneer ui

# Run with a custom socket path
buccaneer ui --socket /tmp/my.socket
```

---

## Configuration File (`buccaneer.toml`)

Buccaneer parses `buccaneer.toml` in the working directory. In the new schema, physical device hardware is defined separately from logical control loops:

```toml
# Operational tick rate in seconds (how often the control loop evaluates)
delta = 5

# Global target temperature in Celsius (default setpoint used if omitted in loop)
target = 42.0

# 1. Hardware Devices list
[[devices]]
type = "CommanderPro"
name = "Front Cmdr"
temp_labels = { "0" = "Radiator Temp", "1" = "GPU Exhaust" }
fan_labels = { "0" = "Rad Pull 1", "1" = "Rad Pull 2", "2" = "Rad Pull 3" }

[[devices]]
type = "CommanderCore"
name = "Core XT"
fan_labels = { "0" = "Pump Speed", "1" = "Rad Push 1" }

# 2. Decoupled Loops list (Cross-device control loops!)
[[loops]]
name = "Liquid GPU Loop"
target = 38.0
# Reads temperature from Front Cmdr's radiator temp sensor!
sensors = ["Front Cmdr/Radiator Temp"]
# Drives fans on BOTH Front Cmdr and Core XT controllers!
fans = [
    "Front Cmdr/Rad Pull 1",
    "Front Cmdr/Rad Pull 2",
    "Front Cmdr/Rad Pull 3",
    "Core XT/Rad Push 1"
]
speed_floor = 20        # Minimum fan speed percentage
fail_safe_duty = 100    # Emergency fan speed if sensor times out
kp = 8.0                # Proportional gain (Optional, defaults to 8.0)
ki = 0.4                # Integral gain (Optional, defaults to 0.4)
kd = 4.0                # Derivative gain (Optional, defaults to 4.0)
max_integral = 200.0    # Integrator windup limit (Optional, defaults to 200.0)

# 3. Prometheus Telemetry configuration
[metrics]
enabled = true
port = 9940
```

---

## TUI Controls

- `q`: Close the TUI client (exits the dashboard immediately, leaving the background daemon running safely).
- `Tab`: Cycle focus between multiple active regulation loops.
- `j`: Decrease target setpoint temperature by 1°C for the focused loop (sends `SetTarget` command to the daemon).
- `k`: Increase target setpoint temperature by 1°C for the focused loop.

---

## Code Architecture

- **`src/main.rs`**: Clean 100-line CLI orchestrator routing CLI commands (`buccaneer daemon` or `buccaneer ui`).
- **`src/ipc.rs`**: The authoritative home for the IPC protocol schemas (`ServerMessage`, `ClientMessage`, `AppState`, `RegulatorState`) and stream reader/writer utilities.
- **`src/daemon.rs`**: Implements the background controller daemon. Polls devices to build global snapshots, ticks independent loop engines, and consolidated duty writes.
- **`src/tui.rs`**: Implements the Ratatui monitoring dashboard. Handles the resilient 1-second auto-reconnection loop.
- **`src/config.rs`**: Autonomous config engine. Parses TOML loops, merges CLI overrides, and debounces hot-reloads.
- **`src/regulator.rs`**: In-memory regulation loop engine (PID mathematics, hotspot tracking, and anti-windup checks).
- **`src/cooler.rs`**: The hardware abstraction layer trait (`CoolingDevice`) and bulk snapshot payloads.
- **`src/telemetry.rs`**: Prometheus HTTP metrics server.

---

## License

This project is licensed under the MIT license - see the `LICENSE.txt` file for details.
