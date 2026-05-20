# Buccaneer Fan Controller

This project provides a command-line application written in Rust for controlling Corsair Hydro Platinum, Commander Pro, and Commander Core (including Commander Core XT and Commander ST) fan controllers. It implements a PID (Proportional-Integral-Derivative) controller to automatically regulate fan speeds based on a chosen target temperature, aiming to maintain optimal thermal performance for your system.

## Features

- **PID-based Temperature Regulation**: Dynamically adjusts fan duty cycles to maintain a user-defined target temperature.
- **Corsair Device Support**: Compatible with Corsair Hydro Platinum AIO coolers, Commander Pro, and Commander Core / Core XT / ST fan controllers.

- **Real-time Monitoring (TUI)**: Displays live temperature graphs, fan speeds, and device status through a text-based user interface (TUI).
- **Configurable Parameters**: Allows setting target temperature and control loop delta (tick rate) via command-line arguments.
- **Mock Device Mode**: Includes mock implementations for development and testing without physical hardware.

![Animated screenshot of Buccaneer in operation.](images/screenshot.gif)

## Supported Devices

- Corsair Hydro Platinum series AIO Coolers
- Corsair Commander Pro fan controllers
- Corsair Commander Core / Commander Core XT / Commander ST fan controllers


## How It Works

The application uses a PID (Proportional-Integral-Derivative) control loop to manage the cooling performance.

1.  **Temperature Sensing**: It periodically reads temperature data from the connected Corsair devices.
2.  **Error Calculation**: The difference between the current temperature and the desired `target` temperature is calculated.
3.  **Fan Duty Adjustment**: The PID controller uses this error, its rate of change (derivative), and the accumulated error (integral) to determine the appropriate fan duty cycle. Fans are typically run at a base speed (e.g., 20%) and adjusted up to 100% based on the controller's output.
4.  **Feedback Loop**: The new fan duty cycle is applied to the cooling devices, and the process repeats, continuously seeking to minimize the temperature error.

## Usage

### Prerequisites

- Rust toolchain (stable or nightly)
- `hidapi` library (ensure necessary system dependencies for `hidapi` are installed, e.g., `libudev-dev` on Debian/Ubuntu, `hidapi` or `hidapi-libusb` on other systems).

### Building and Running

1.  **Clone the repository**:

    ```bash
    git clone https://github.com/karinushka/buccaneer.git
    cd buccaneer
    ```

2.  **Build the application**:

    ```bash
    cargo build --release
    ```

3.  **(optional) Adjust permissions of your `/dev/hidraw*` devices**:

    ```bash
    chgrp usb /dev/hidraw*
    chmod 664 /dev/hidraw*
    ```

4.  **Run the application**:
    If you do not have permissions to `/dev/hidraw*` device files, you may need elevated privileges (e.g., `sudo` on Linux) to access HID devices.

    ```bash
    # Run with default settings (target temp 42°C, delta 5 seconds)
    cargo run --release

    # Set a custom target temperature (e.g., 38°C)
    cargo run --release -- -t 38

    # Set a custom delta (e.g., update every 10 seconds)
    cargo run --release -- -d 10

    # Run in mock device mode (for testing without hardware)
    cargo run --release -- -m
    ```

### Command-line Arguments

- `-c`, `--config <FILE>`: Path to the TOML configuration file. Default: `buccaneer.toml`.
- `-t`, `--target <TEMPERATURE>`: Sets the target temperature in Celsius (0-100). Overrides the target defined in the configuration file.
- `-d`, `--delta <SECONDS>`: Sets the delta between operational ticks in seconds (0-100). Overrides the delta defined in the configuration file.
- `-m`, `--mock`: Runs the application in mock device mode. If mock devices are defined in the configuration, it will use them; otherwise, it loads default mocks.

### Configuration File

Buccaneer uses a TOML configuration file (defaulting to `buccaneer.toml` in the working directory) to define operational parameters and device relationships, avoiding hardcoded sensor-to-fan mappings.

Here is an example `buccaneer.toml` showing all options:

```toml
# Operational tick rate in seconds (how often the controller updates)
delta = 5

# Global target temperature in Celsius (default used if not specified per-device)
target = 42.0

# List of devices to manage
[[devices]]
type = "HydroPlatinum"
name = "H115i Platinum"
target = 38.0  # Custom target temperature for this AIO cooler (optional)

# Custom labels for the AIO cooler components (optional)
temp_labels = { temp = "Coolant" }
fan_labels = { fan1 = "Rad Fan Left", fan2 = "Rad Fan Right", pump = "Coolant Pump" }

[[devices]]
type = "CommanderPro"
name = "Commander PRO"
# For Commander Pro, you map specific sensors to specific lists of fans.
# You can define multiple regulators (sensor-to-fans mappings) per device.
regulators = [
    # Radiator temperature sensor (0) controls fans 0, 1, and 2
    { sensor = 0, fans = [0, 1, 2], target = 38.0 },
    # Case exhaust temperature sensor (1) controls case fan 3
    { sensor = 1, fans = [3] } # Uses the global target of 42.0
]

# Custom labels for the Commander Pro components (optional)
# Note: keys must be strings representing the sensor/fan indices
temp_labels = { "0" = "Radiator Temp", "1" = "GPU Exhaust" }
fan_labels = { "0" = "Rad Pull 1", "1" = "Rad Pull 2", "2" = "Rad Pull 3", "3" = "Rear Exhaust" }

[[devices]]
type = "CommanderCore"
name = "iCUE Commander CORE XT"
# Optional: explicitly specify whether device has an integrated pump (defaults to auto-detect from name)
has_pump = false
regulators = [
    { sensor = 0, fans = [0, 1, 2], target = 38.0 },
    { sensor = 1, fans = [3, 4, 5] }
]
temp_labels = { "0" = "Front Intake Temp", "1" = "Top Exhaust Temp" }
fan_labels = { "0" = "Front 1", "1" = "Front 2", "2" = "Front 3", "3" = "Top 1", "4" = "Top 2", "5" = "Rear" }

# You can also define mock devices for dry-run testing/development

[[devices]]
type = "MockHydro"
name = "Mock Hydro Platinum"
temp = 3500         # Initial temperature in hundredths of °C (35.00°C)
change_high = 50    # Duty cycle threshold above which temp decreases
change_low = 30     # Duty cycle threshold below which temp increases
target = 40.0
temp_labels = { temp = "AIO Liquid" }
fan_labels = { fan1 = "Radiator Left", fan2 = "Radiator Right", pump = "Coolant Pump" }
```


### TUI Controls

- `q`: Quit the application.
- `Tab`: Cycle focus between multiple `Regulator` instances (switches focus between Commander Pro and HydroPlatinum devices).
- `j`: Decrease the target temperature for the focused regulator.
- `k`: Increase the target temperature for the focused regulator.

## Code Structure

- **`src/main.rs`**: The main application entry point. It parses command-line arguments, initializes devices (or mock devices), sets up the PID controllers, and manages the TUI.
- **`src/cooler.rs`**: Defines the core traits (`Cooler` and `Sensor`) for abstracting cooling device interactions. It also contains the `open_device` function for discovering HID devices and a `MockCooler` for testing.
- **`src/hydro_platinum.rs`**: Implements the `Cooler` and `Sensor` traits for Corsair Hydro Platinum devices, handling their specific communication protocols and commands. It also includes a `MockHydroDevice`.
- **`src/commander_pro.rs`**: Implements the `Cooler` and `Sensor` traits for Corsair Commander Pro devices, managing their unique commands and responses. It includes a `MockCommanderDevice` for testing.
- **`src/commander_core.rs`**: Implements the `Cooler` and `Sensor` traits for Corsair Commander Core, Commander Core XT, and Commander ST devices, handling multi-packet endpoint reads/writes and caching. It includes a `MockCommanderCoreDevice` for testing.


## Dependencies

This project relies on the following Rust crates:

- [`hidapi`](<https://www.google.com/search?q=%5Bhttps://crates.io/crates/hidapi%5D(https://crates.io/crates/hidapi)>): For interacting with HID (Human Interface Device) USB devices.
- [`clap`](<https://www.google.com/search?q=%5Bhttps://crates.io/crates/clap%5D(https://crates.io/crates/clap)>): A powerful command-line argument parser.
- [`ratatui`](<https://www.google.com/search?q=%5Bhttps://crates.io/crates/ratatui%5D(https://crates.io/crates/ratatui)>): A library for building text-based user interfaces (TUIs).
- [`log`](<https://www.google.com/search?q=%5Bhttps://crates.io/crates/log%5D(https://crates.io/crates/log)>): A logging facade.
- [`env_logger`](<https://www.google.com/search?q=%5Bhttps://crates.io/crates/env_logger%5D(https://crates.io/crates/env_logger)>): An opinionated `log` implementation.

## License

This project is licensed under the MIT license - see the `LICENSE.txt` file for details.

## Contributing

Contributions are welcome\! Please feel free to open issues or submit pull requests.
