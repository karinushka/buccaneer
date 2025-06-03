use std::{
    io::Result,
    time::{Duration, Instant},
};

use clap::{Arg, Command};
use commander_pro::{CommanderPro, MockCommanderDevice};
use cooler::Sensor;
use env_logger::Env;
use hydro_platinum::HydroPlatinum;
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode},
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    symbols::Marker,
    widgets::{Axis, Block, BorderType, Chart, Dataset, Paragraph, Sparkline},
};

mod commander_pro;
mod cooler;
mod hydro_platinum;

// Bus 007 Device 005: ID 1b1c:0c17 Corsair H115i Platinum
// Bus 007 Device 002: ID 1b1c:0c10 Corsair Commander PRO

// const REPORT_LENGTH: usize = 64;
// const RESPONSE_LENGTH: usize = 16;

//
// _LED_PORT_STATE_HARDWARE = 0x01
// _LED_PORT_STATE_SOFTWARE = 0x02
// _LED_SPEED_FAST = 0x00
// _LED_SPEED_MEDIUM = 0x01
// _LED_SPEED_SLOW = 0x02
//
// _LED_DIRECTION_FORWARD = 0x01
// _LED_DIRECTION_BACKWARD = 0x00
//
// _FAN_MODE_DISCONNECTED = 0x00
// _FAN_MODE_DC = 0x01
// _FAN_MODE_PWM = 0x02
//
//
// _PROFILE_LENGTH = 6
// _CRITICAL_TEMPERATURE = 60
// _CRITICAL_TEMPERATURE_HIGH = 100
// _MAX_FAN_RPM = 5000             # I have no idea if this is a good value or not
// _MAX_LEDS = 204
//
// _MODES = {
//     'off': 0x04,            # this is a special case of fixed
//     'rainbow': 0x00,
//     'color_shift': 0x01,
//     'color_pulse': 0x02,
//     'color_wave': 0x03,
//     'fixed': 0x04,
//     # 'temperature': 0x05,    # ignore this
//     'visor': 0x06,
//     'marquee': 0x07,
//     'blink': 0x08,
//     'sequential': 0x09,
//     'rainbow2': 0x0a,
// }
//
// _FAN_MODES = {
//     'off': _FAN_MODE_DISCONNECTED,
//     'dc': _FAN_MODE_DC,
//     'pwm': _FAN_MODE_PWM,
// }

// fn clear_enqueued_reports(device: &HidDevice) {
//     let mut buf = [0u8; REPORT_LENGTH + 1];
//
//     while let Ok(bytes_read) = device.read(&mut buf[..]) {
//         if bytes_read == 0 {
//             break;
//         }
//         println!("Flushing reports: {bytes_read}");
//         //     Ok(bytes_read) => {
//         //         println!("Read {} bytes: {:?}", bytes_read, &buf[0..bytes_read]);
//         //     }
//         //     Err(e) => {
//         //         eprintln!("Error reading from HID device: {}", e);
//         //     }
//     }
// }
//
// fn send_command(device: &HidDevice, command: Command, data: &[u8]) -> [u8; RESPONSE_LENGTH] {
//     clear_enqueued_reports(device);
//
//     let mut buf = [0u8; REPORT_LENGTH + 1];
//     buf[0] = 0x00; // Report ID (or 0)
//     buf[1] = command as u8;
//     if !data.is_empty() {
//         buf[2..2 + data.len()].copy_from_slice(data);
//     }
//
//     // println!("Attempting to set a feature report...");
//     // match device.send_feature_report(&set_feature_data[..]) {
//     //     Ok(bytes_written) => {
//     //         println!("Set feature report ({} bytes)", bytes_written);
//     //     },
//     //     Err(e) => {
//     //         eprintln!("Error setting feature report: {}", e);
//     //     }
//     // }
//     match device.write(&buf[..]) {
//         Ok(bytes_read) => {
//             // println!("Wrote {} bytes: {:?}", bytes_read, &buf[0..bytes_read]);
//         }
//         Err(e) => {
//             eprintln!("Error writing from HID device: {}", e);
//         }
//     }
//
//     // Wait for the write to propagate
//     thread::sleep(Duration::from_millis(50)); // Small delay for async operations to complete if any
//
//     let mut output = [0u8; RESPONSE_LENGTH];
//     match device.read(&mut output[..]) {
//         Ok(bytes_read) => {
//             println!("Read {} bytes: {:?}", bytes_read, &output[0..bytes_read]);
//         }
//         Err(e) => {
//             eprintln!("Error reading from HID device: {}", e);
//         }
//     }
//     output
// }
//
// fn commanderpro() -> Result<(), hidapi::HidError> {
//     let api = HidApi::new()?;
//
//     let mut vendor_id = 0u16;
//     let mut product_id = 0u16;
//
//     // List all connected HID devices (optional, for debugging/discovery)
//     println!("Listing HID devices:");
//     for device_info in api.device_list() {
//         if device_info
//             .product_string()
//             .unwrap_or_default()
//             .contains("Corsair Commander PRO")
//         {
//             println!(
//                 "  {:04x}:{:04x} - {} (Path: {:?})",
//                 device_info.vendor_id(),
//                 device_info.product_id(),
//                 device_info.product_string().unwrap_or("N/A"),
//                 device_info.path()
//             );
//             vendor_id = device_info.vendor_id();
//             product_id = device_info.product_id();
//         }
//     }
//
//     // Open the HID device by VID and PID
//     let device = api.open(vendor_id, product_id)?;
//     println!(
//         "Successfully opened HID device {:04x}:{:04x}",
//         vendor_id, product_id
//     );
//
//     device.set_blocking_mode(false)?;
//
//     let fw_version = send_command(&device, Command::GetFirmware, &[]);
//     println!("\nfirmware: {:x?}", &fw_version[1..4]);
//
//     let boot_loader = send_command(&device, Command::GetBootloader, &[]);
//     println!("\nbootloader: {:x?}", &boot_loader[1..4]);
//
//     let sensor_config = send_command(&device, Command::GetTempConfig, &[]);
//     println!("\nsensor config: {:x?}", &sensor_config[1..5]);
//
//     let fans = send_command(&device, Command::GetFanModes, &[]);
//     println!(
//         "\nfan modes: {:x?}",
//         &fans[1..7]
//             .iter()
//             .map(|fan| {
//                 match fan {
//                     1 => "dc",
//                     2 => "pwm",
//                     _ => "-",
//                 }
//             })
//             .collect::<Vec<_>>()
//             .join(" ")
//     );
//
//     for sensor in [0, 1, 2, 3] {
//         let out = send_command(&device, Command::GetTemp, &[sensor]);
//         let temp = u16::from_be_bytes([out[1], out[2]]) as f32 / 100.0;
//         println!("temp: {sensor} {temp}\n");
//     }
//
//     for fan in [0, 1, 2, 3, 4, 5] {
//         let out = send_command(&device, Command::GetFanRpm, &[fan]);
//         let rpm = u16::from_be_bytes([out[1], out[2]]);
//         println!("fan: {fan} {rpm}\n");
//     }
//
//     let fan = 0;
//     let duty = 10; // 10%
//     send_command(&device, Command::SetFanDuty, &[fan, duty]);
//
//     thread::sleep(Duration::from_millis(1000)); // Small delay for async operations to complete if any
//
//     for fan in [0, 1, 2, 3, 4, 5] {
//         let out = send_command(&device, Command::GetFanRpm, &[fan]);
//         let rpm = u16::from_be_bytes([out[1], out[2]]);
//         println!("fan: {fan} {rpm}\n");
//     }
//
//     // // --- Example: Writing to the device (Output Report) ---
//     // // Output reports are sent to the device to control it.
//     // // The first byte of the buffer is typically the Report ID (0 if not used).
//     // let mut output_data = [0u8; 65]; // +1 for Report ID if device uses them, else 64
//     // output_data[0] = 0x00; // Report ID (or 0 if device doesn't use report IDs)
//     // output_data[1] = 0x01; // Example data byte
//     // // ... fill other bytes as per your device's protocol
//     //
//     // println!("Attempting to write an output report...");
//     // match device.write(&output_data[..]) {
//     //     Ok(bytes_written) => {
//     //         println!("Wrote {} bytes: {:?}", bytes_written, &output_data[0..bytes_written]);
//     //     },
//     //     Err(e) => {
//     //         eprintln!("Error writing to HID device: {}", e);
//     //     }
//     // }
//     //
//     // // --- Example: Getting/Setting Feature Reports ---
//     // // Feature reports are used for configuration or persistent settings.
//     // // These are typically synchronous.
//     // let mut feature_buf = [0u8; 64]; // Adjust buffer size
//     // feature_buf[0] = 0x00; // Report ID if used
//     //
//     // println!("Attempting to get a feature report...");
//     // match device.get_feature_report(&mut feature_buf[..]) {
//     //     Ok(bytes_read) => {
//     //         println!("Got feature report ({} bytes): {:?}", bytes_read, &feature_buf[0..bytes_read]);
//     //     },
//     //     Err(e) => {
//     //         eprintln!("Error getting feature report: {}", e);
//     //     }
//     // }
//     //
//
//     // The `device` handle will be closed automatically when it goes out of scope.
//     // It's good practice to ensure all operations are complete before exiting.
//     thread::sleep(Duration::from_millis(500)); // Small delay for async operations to complete if any
//
//     Ok(())
// }

// fn hydro_send_command(
//     device: &HidDevice,
//     feature: u16,
//     command: u16,
//     data: &[u8],
// ) -> [u8; RESPONSE_LENGTH] {
//     clear_enqueued_reports(device);
//
//     let mut buf = [0u8; REPORT_LENGTH + 1];
//     buf[0] = 0x00; // Report ID (or 0)
//     buf[1] = WRITE_PREFIX;
//     if !data.is_empty() {
//         buf[2..2 + data.len()].copy_from_slice(data);
//     }
//
//     // println!("Attempting to set a feature report...");
//     // match device.send_feature_report(&set_feature_data[..]) {
//     //     Ok(bytes_written) => {
//     //         println!("Set feature report ({} bytes)", bytes_written);
//     //     },
//     //     Err(e) => {
//     //         eprintln!("Error setting feature report: {}", e);
//     //     }
//     // }
//     match device.write(&buf[..]) {
//         Ok(bytes_read) => {
//             // println!("Wrote {} bytes: {:?}", bytes_read, &buf[0..bytes_read]);
//         }
//         Err(e) => {
//             eprintln!("Error writing from HID device: {}", e);
//         }
//     }
//
//     // Wait for the write to propagate
//     thread::sleep(Duration::from_millis(50)); // Small delay for async operations to complete if any
//
//     let mut output = [0u8; RESPONSE_LENGTH];
//     match device.read(&mut output[..]) {
//         Ok(bytes_read) => {
//             println!("Read {} bytes: {:?}", bytes_read, &output[0..bytes_read]);
//         }
//         Err(e) => {
//             eprintln!("Error reading from HID device: {}", e);
//         }
//     }
//     output
// }
//
// fn platinum_main() -> Result<(), hidapi::HidError> {
//     let api = HidApi::new()?;
//
//     let mut vendor_id = 0u16;
//     let mut product_id = 0u16;
//
//     // List all connected HID devices (optional, for debugging/discovery)
//     println!("Listing HID devices:");
//     for device_info in api.device_list() {
//         if device_info
//             .product_string()
//             .unwrap_or_default()
//             .contains("Corsair H115i Platinum")
//         {
//             println!(
//                 "  {:04x}:{:04x} - {} (Path: {:?})",
//                 device_info.vendor_id(),
//                 device_info.product_id(),
//                 device_info.product_string().unwrap_or("N/A"),
//                 device_info.path()
//             );
//             vendor_id = device_info.vendor_id();
//             product_id = device_info.product_id();
//         }
//     }
//
//     // Open the HID device by VID and PID
//     let device = api.open(vendor_id, product_id)?;
//     println!(
//         "Successfully opened HID device {:04x}:{:04x}",
//         vendor_id, product_id
//     );
//
//     device.set_blocking_mode(false)?;
//     thread::sleep(Duration::from_millis(500)); // Small delay for async operations to complete if any
//
//     Ok(())
// }

// fn main() {
//     // Set up logging (default level is INFO)
//     env_logger::Builder::from_env(Env::default().default_filter_or("info")).init();
//
//     let mut vendor_id = 0u16;
//     let mut product_id = 0u16;
//
//     // let api = HidApi::new().unwrap();
//     // for device_info in api.device_list() {
//     //     if device_info
//     //         .product_string()
//     //         .unwrap_or_default()
//     //         .eq("Commander PRO")
//     //     {
//     //         println!(
//     //             "  {:04x}:{:04x} - {} (Path: {:?})",
//     //             device_info.vendor_id(),
//     //             device_info.product_id(),
//     //             device_info.product_string().unwrap_or("N/A"),
//     //             device_info.path()
//     //         );
//     //         vendor_id = device_info.vendor_id();
//     //         product_id = device_info.product_id();
//     //     }
//     // }
//     //
//     // // Open the HID device by VID and PID
//     // let device = api.open(vendor_id, product_id).unwrap();
//     // println!(
//     //     "Successfully opened HID device {:04x}:{:04x}",
//     //     vendor_id, product_id
//     // );
//     //
//     // let mut commander = CommanderPro::new(device).unwrap();
//     // println!("{commander:#?}");
//     //
//     // for sensor in 0..commander.sensors.len() {
//     //     println!(
//     //         "sensor: {sensor} {}",
//     //         commander.temperature(sensor as u8).unwrap()
//     //     )
//     // }
//
//     let api = HidApi::new().unwrap();
//     for device_info in api.device_list() {
//         if device_info
//             .product_string()
//             .unwrap_or_default()
//             .eq("H115i Platinum")
//         {
//             println!(
//                 "  {:04x}:{:04x} - {} (Path: {:?})",
//                 device_info.vendor_id(),
//                 device_info.product_id(),
//                 device_info.product_string().unwrap_or("N/A"),
//                 device_info.path()
//             );
//             vendor_id = device_info.vendor_id();
//             product_id = device_info.product_id();
//         }
//     }
//
//     // Open the HID device by VID and PID
//     let device = api.open(vendor_id, product_id).unwrap();
//     println!(
//         "Successfully opened HID device {:04x}:{:04x}",
//         vendor_id, product_id
//     );
//
//     let mut platinum = HydroPlatinum::new(device).unwrap();
//
//     platinum.get_status().unwrap();
//
//     // platinum.set_fan_duty(20).unwrap();
//
//     // platinum.get_status().unwrap();
// }

// trait Regulator {
//     fn get_temperature(&mut self) -> u16;
//     fn set_fan_duty(&mut self, duty: u8);
// }

#[derive(Debug)]
struct PIDController {
    pub target: f32,
    previous: f32,
    error_sum: f32,

    p_value: f32,
    d_value: f32,
    i_value: f32,
}

impl PIDController {
    pub fn new(target: f32) -> Self {
        Self {
            target,
            previous: 0.0,
            error_sum: 0.0,

            p_value: 0.10,
            d_value: 0.05,
            i_value: 0.005,
        }
    }

    pub fn control<T>(&mut self, input: T, passed: Duration) -> f32
    where
        T: Into<f32> + Copy + std::fmt::Debug,
    {
        let p = input.into() - self.target;
        let d = (input.into() - self.previous) / passed.as_secs_f32();

        self.previous = input.into();
        let result = self.p_value * p + self.d_value * d + self.i_value * self.error_sum;
        if result > 0.0 && result < 1.0 {
            self.error_sum += p;
        }
        result.clamp(0.0, 1.0)
    }
}

struct Regulator {
    controller: PIDController,
    temp_history: Vec<(f64, f64)>,
    fan_history: Vec<u64>,
    sensor: Box<dyn Sensor>,
}

impl Regulator {
    pub fn new(target: f32, sensor: Box<dyn Sensor>) -> Self {
        Self {
            controller: PIDController::new(target),
            temp_history: vec![],
            fan_history: vec![],
            sensor,
        }
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        let border_color = if focused { Color::Blue } else { Color::White };
        let main_block = Block::bordered()
            .border_type(BorderType::Double)
            .border_style(Style::default().fg(border_color));
        let inner = main_block.inner(area);
        frame.render_widget(main_block, area);

        let [top, bottom] =
            Layout::vertical(vec![Constraint::Percentage(80), Constraint::Percentage(20)])
                .areas(inner);
        let bottom_split: [Rect; 2] =
            Layout::horizontal(vec![Constraint::Fill(4), Constraint::Min(20)]).areas(bottom);

        self.render_temp_graph(frame, top);
        self.render_fan_speed(frame, bottom_split[0]);
        self.render_status(frame, bottom_split[1]);
    }

    fn render_status(&mut self, frame: &mut Frame, rect: Rect) {
        let text_block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title("Status");
        let status = self.sensor.get_status();
        let paragraph = Paragraph::new(status).left_aligned().block(text_block);
        frame.render_widget(paragraph, rect);
    }

    fn render_fan_speed(&self, frame: &mut Frame, rect: Rect) {
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title("Fan Speed");
        let sparkline = Sparkline::default()
            .block(block.title(format!("{}%", self.fan_history.last().unwrap_or(&0))))
            .data(&self.fan_history)
            // .max(100)
            .style(Style::default().fg(Color::Yellow));
        frame.render_widget(sparkline, rect);
    }

    fn render_temp_graph(&self, frame: &mut Frame, rect: Rect) {
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title_alignment(Alignment::Right)
            .title(format!(
                "Target temperature {:.02} °C",
                self.controller.target
            ));
        let datasets = vec![
            Dataset::default()
                // .name("data2")
                .marker(Marker::Dot)
                .style(Style::default().fg(Color::Cyan))
                .data(&self.temp_history),
        ];
        let chart = Chart::new(datasets)
            .block(block)
            .x_axis(
                Axis::default()
                    .style(Style::default().fg(Color::Gray))
                    .bounds([
                        self.temp_history.first().unwrap_or(&(0.0, 0.0)).0,
                        1.0 + self.temp_history.last().unwrap_or(&(0.0, 0.0)).0,
                    ]),
            )
            .y_axis(
                Axis::default()
                    .title(format!(
                        "{:.02} °C",
                        self.temp_history.last().unwrap_or(&(0.0, 0.0)).1
                    ))
                    .style(Style::default().fg(Color::Cyan))
                    .labels(["20".into(), "80".bold()])
                    .bounds([20.0, 80.0]),
            );
        frame.render_widget(chart, rect);
    }

    fn tick(&mut self, elapsed: Duration) {
        const MAX_SAMPLES: usize = 90;

        let last = self.temp_history.last().unwrap_or(&(0.0, 0.0)).0;
        let temp = self.sensor.get_temperature().unwrap();
        // Always run the fans at 20% base speed.
        let fan_duty = ((0.2 + 0.8 * self.controller.control(temp, elapsed)) * 100.0) as u8;
        let last_fan_duty = *self.fan_history.last().unwrap_or(&20) as u8;
        if last_fan_duty != fan_duty {
            // println!("Setting fan duty");
            self.sensor.set_fan_duty(fan_duty).unwrap()
        }

        if self.temp_history.len() >= MAX_SAMPLES {
            self.temp_history.remove(0);
            self.fan_history.remove(0);
        }
        self.temp_history
            .push((last + 1000.0 * elapsed.as_secs_f64(), temp as f64));
        self.fan_history.push(fan_duty as u64);
    }
}

struct App {
    delta: u8,
    regulators: Vec<Regulator>,
    focus: usize,
}

impl App {
    fn draw(&mut self, frame: &mut Frame) {
        let stripes = Layout::vertical(vec![
            Constraint::Min(20),
            Constraint::Percentage(100 / self.regulators.len() as u16),
        ])
        .split(frame.area());
        for i in 0..self.regulators.len() {
            let [rect] = Layout::horizontal(vec![Constraint::Min(100)]).areas(stripes[i]);
            self.regulators[i].render(frame, rect, self.focus == i);
        }
    }

    fn run(mut self, mut terminal: DefaultTerminal) -> Result<()> {
        let tick_rate = Duration::from_secs(self.delta as u64);
        // let tick_rate = Duration::from_millis(500);
        let mut last_tick = Instant::now();
        loop {
            terminal.draw(|frame| self.draw(frame))?;

            let timeout = tick_rate.saturating_sub(last_tick.elapsed());
            if event::poll(timeout)? {
                if let Event::Key(key) = event::read()? {
                    match key.code {
                        KeyCode::Char('q') => {
                            return Ok(());
                        }
                        KeyCode::Tab => {
                            self.focus = (self.focus + 1) % self.regulators.len();
                        }
                        KeyCode::Char('j') => {
                            self.regulators[self.focus].controller.target -= 1.0;
                        }
                        KeyCode::Char('k') => {
                            self.regulators[self.focus].controller.target += 1.0;
                        }

                        _ => (),
                    }
                }
            }
            if last_tick.elapsed() >= tick_rate {
                self.regulators
                    .iter_mut()
                    .for_each(|regulator| regulator.tick(last_tick.elapsed()));
                last_tick = Instant::now();
            }
        }
    }
}

#[derive(Debug)]
struct MockSensor {
    temp: u16,
    change_high: u8,
    change_low: u8,
    fan_duty: u8,
}

impl Sensor for MockSensor {
    fn get_temperature(&mut self) -> core::result::Result<f32, String> {
        if self.fan_duty > self.change_high {
            self.temp -= 100 + ((self.fan_duty - self.change_high) / 10) as u16;
        }
        if self.fan_duty < self.change_low {
            self.temp += 100;
        }
        Ok(self.temp as f32 / 100.0)
    }

    fn set_fan_duty(&mut self, duty: u8) -> core::result::Result<(), String> {
        assert!((0..=100).contains(&duty));
        self.fan_duty = duty;
        Ok(())
    }

    fn get_status(&mut self) -> String {
        format!("{:#?}", self)
    }
}

fn main() -> Result<()> {
    // Set up logging (default level is INFO)
    env_logger::Builder::from_env(Env::default().default_filter_or("info")).init();

    let matches = Command::new("Cooler Commander")
        .version("1.0")
        .about("Regulates fan speed according to set target temperature.")
        .args([
            Arg::new("target")
                .short('t')
                .long("target")
                .help("Target temperature (between 0 and 100)")
                .default_value("42")
                .value_parser(clap::value_parser!(u8).range(0..100)),
            Arg::new("delta")
                .short('d')
                .long("delta")
                .help("Delta between operational ticks")
                .default_value("5")
                .value_parser(clap::value_parser!(u8).range(0..100)),
            Arg::new("mock")
                .short('m') // You can use a short flag like -d
                .long("mock") // Or a long flag like --debug
                .help("Run in mock device mode")
                .action(clap::ArgAction::SetTrue), // This is the key!
        ])
        .get_matches();

    let target_temp: f32 =
        (*((matches.get_one("target").expect("required argument")) as &u8)).into();
    let mock_mode: bool = *matches.get_one("mock").expect("required argument");
    let delta: u8 = *matches.get_one("delta").unwrap();

    let regulators = if mock_mode {
        // let sensor_first = MockSensor {
        //     temp: 4000,
        //     change_high: 40,
        //     change_low: 30,
        //     fan_duty: 20,
        // };
        // let sensor_second = MockSensor {
        //     temp: 6000,
        //     change_high: 60,
        //     change_low: 40,
        //     fan_duty: 20,
        // };
        // vec![
        //     Regulator::new(target_temp, Box::new(sensor_first)),
        //     Regulator::new(target_temp, Box::new(sensor_second)),
        // ]

        let mock = MockCommanderDevice::new(4000, 50, 30);
        let commander = CommanderPro::new(mock).unwrap();
        let sensor1 = commander.get_sensor_top_fans(0);

        let mock = MockCommanderDevice::new(4000, 60, 40);
        let commander = CommanderPro::new(mock).unwrap();
        let sensor2 = commander.get_sensor_top_fans(1);
        vec![
            Regulator::new(target_temp, sensor1),
            Regulator::new(target_temp, sensor2),
        ]
    } else {
        let device = cooler::open_device("H115i Platinum").and_then(HydroPlatinum::new);
        let platinum = match device {
            Err(err) => {
                println!("{err}");
                return Ok(());
            }
            Ok(device) => device,
        };

        println!(
            "Platinum temperature: {}",
            platinum.get_temperature().unwrap()
        );
        let speed = platinum.get_fan_speed().unwrap().to_vec();
        platinum
            .get_fan_duty()
            .unwrap()
            .iter()
            .zip(speed)
            .for_each(|(duty, speed)| {
                println!("speed: {speed} duty: {duty}%");
            });

        println!("\nCommander Pro:");
        let device = cooler::open_device("Commander PRO").and_then(CommanderPro::new);
        let commander = match device {
            Err(err) => {
                println!("{err}");
                return Ok(());
            }
            Ok(device) => device,
        };

        for (sensor, name) in (0..commander.sensors()).zip(["Radiator", "CPU", "GPU", "Bottom"]) {
            println!(
                "sensor: {name} {}",
                commander.get_temperature(sensor as u8).unwrap()
            )
        }
        for (fan, name) in (0..commander.fans()).zip(["R1", "R2", "R3", "Back", "Bottom"]) {
            println!(
                "fan: {name} {}",
                commander.get_fan_speed(fan as u8).unwrap()
            )
        }
        vec![
            Regulator::new(target_temp, platinum.get_sensor()),
            Regulator::new(target_temp, commander.get_sensor_top_fans(0)),
        ]
    };

    let terminal = ratatui::init();
    let app = App {
        delta,
        regulators,
        focus: 0,
    };
    let app_result = app.run(terminal);
    ratatui::restore();
    app_result
}

#[cfg(test)]
mod tests {
    // use crate::cooler::MockCooler;
    // use crate::hydro_platinum::*;

    #[test]
    fn test_get_temp() {
        // let mut cooler = MockCooler::new();
        // let mut resp = vec![0u8; REPORT_LENGTH];
        // resp[8] = 30;
        // resp[7] = 255 / 2;
        // cooler.add_response(vec![0u8, WRITE_PREFIX, 1 << 3, CMD_GET_STATUS], resp);
        // let mut hydro = HydroPlatinum::new(cooler).unwrap();
        // assert_eq!(hydro.temperature().unwrap(), 3049);
    }

    // #[test]
    // fn test_set_temp() {
    //     let cooler = MockCooler::new();
    //     let mut hydro = HydroPlatinum::new(cooler).unwrap();
    //     _ = hydro.set_fan_duty(50);
    //     println!("{:x?}", hydro.cooler.request);
    //     assert_eq!(
    //         hydro.cooler.request,
    //         vec![
    //             0, 63, 8, 20, 0, 255, 5, 255, 255, 255, 255, 255, 2, 0, 0, 0, 0, 127, 2, 0, 0, 0,
    //             0, 127, 1, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    //             0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 171
    //         ]
    //     );
    // }
}
