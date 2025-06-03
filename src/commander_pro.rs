use log::debug;
use std::{cell::RefCell, rc::Rc};

use crate::cooler::{Cooler, REPORT_LENGTH, Sensor};

#[derive(Debug)]
enum Command {
    GetFirmware = 0x02,
    GetBootloader = 0x06,

    GetTempConfig = 0x10,
    GetTemp = 0x11,
    // GetVolts = 0x12,
    GetFanModes = 0x20,
    GetFanRpm = 0x21,
    SetFanDuty = 0x23,
    // SetFanProfile = 0x25,
    // SetFanMode = 0x28,

    // ResetLedChannel = 0x37,
    // BeginLedEffect = 0x34,
    // SetLedChannelState = 0x38,
    // LedEffect = 0x35,
    // LedCommit = 0x33,
}

#[derive(Debug, PartialEq)]
pub enum FanMode {
    Off = 0,
    Dc = 1,
    Pwm = 2,
}

pub struct CommanderPro<C: Cooler> {
    inner: Rc<RefCell<InnerCommanderPro<C>>>,
}

#[derive(Debug)]
struct InnerCommanderPro<C: Cooler> {
    cooler: C,
    fw_version: String,
    boot_loader: String,
    sensors: Vec<bool>,
    fans: Vec<FanMode>,
}

impl<C: Cooler + 'static> CommanderPro<C> {
    fn send_command(
        cooler: &mut C,
        command: Command,
        data: Option<&[u8]>,
    ) -> Result<Vec<u8>, String> {
        cooler.clear_enqueued_reports()?;

        let mut buf = [0u8; REPORT_LENGTH + 1];
        buf[0] = 0x00; // Report ID (or 0)
        buf[1] = command as u8;
        if let Some(data) = data {
            buf[2..2 + data.len()].copy_from_slice(data);
        }

        cooler.write(&buf[..])?;

        let mut output = vec![0u8; REPORT_LENGTH];
        if 0 == cooler.read(&mut output[..])? {
            debug!("Short read!");
        }
        Ok(output)
    }

    pub fn new(mut cooler: C) -> Result<Self, String> {
        cooler.set_blocking_mode(false)?;

        let fw_version = Self::send_command(&mut cooler, Command::GetFirmware, None)?
            .into_iter()
            .skip(1)
            .take(3)
            .map(|d| format!("{d}"))
            .collect::<Vec<_>>()
            .join(".");
        let boot_loader = Self::send_command(&mut cooler, Command::GetBootloader, None)?
            .into_iter()
            .skip(1)
            .take(2)
            .map(|d| format!("{d}"))
            .collect::<Vec<_>>()
            .join(".");
        let sensors = Self::send_command(&mut cooler, Command::GetTempConfig, None)?
            .into_iter()
            .skip(1)
            .take(4)
            .map(|s| s != 0)
            .collect::<Vec<_>>();

        let fans = Self::send_command(&mut cooler, Command::GetFanModes, None)?
            .into_iter()
            .skip(1)
            .take(6)
            .map(|f| match f {
                1 => FanMode::Dc,
                2 => FanMode::Pwm,
                _ => FanMode::Off,
            })
            .collect::<Vec<_>>();

        Ok(CommanderPro {
            inner: Rc::new(RefCell::new(InnerCommanderPro {
                cooler,
                fw_version,
                boot_loader,
                sensors,
                fans,
            })),
        })
    }

    pub fn sensors(&self) -> usize {
        self.inner.borrow_mut().sensors.len()
    }

    pub fn fans(&self) -> usize {
        self.inner.borrow_mut().fans.len()
    }

    pub fn get_sensor_top_fans(&self, sensor: u8) -> Box<dyn Sensor> {
        Box::new(CommanderSensor {
            commander: CommanderPro {
                inner: self.inner.clone(),
            },
            temp_sensor: sensor,
            fans: vec![0, 1, 2],
        })
    }

    pub fn get_fan_speed(&self, fan: u8) -> Result<u16, String> {
        assert!(fan < self.inner.borrow_mut().fans.len() as u8);
        let out = Self::send_command(
            &mut self.inner.borrow_mut().cooler,
            Command::GetFanRpm,
            Some(&[fan]),
        )?;
        let rpm = u16::from_be_bytes([out[1], out[2]]);
        debug!("fan: {fan} {rpm}");
        Ok(rpm)
    }

    pub fn get_temperature(&self, sensor: u8) -> Result<f32, String> {
        assert!(sensor < self.inner.borrow_mut().sensors.len() as u8);

        let out = Self::send_command(
            &mut self.inner.borrow_mut().cooler,
            Command::GetTemp,
            Some(&[sensor]),
        )?;
        let temp = u16::from_be_bytes([out[1], out[2]]) as f32 / 100.0;
        debug!("temp: sensor {sensor} temperature {temp:.02}");
        Ok(temp)
    }

    fn set_fan_duty(&self, fan: u8, duty: u8) -> Result<(), String> {
        assert!(fan < self.inner.borrow_mut().fans.len() as u8);
        Self::send_command(
            &mut self.inner.borrow_mut().cooler,
            Command::SetFanDuty,
            Some(&[fan, duty]),
        )?;
        debug!("set fan: {fan} {duty}");
        Ok(())
    }
}

pub struct CommanderSensor<C: Cooler> {
    commander: CommanderPro<C>,
    temp_sensor: u8,
    fans: Vec<u8>,
}

impl<C: Cooler + 'static> Sensor for CommanderSensor<C> {
    fn get_temperature(&mut self) -> Result<f32, String> {
        self.commander.get_temperature(self.temp_sensor)
    }

    fn set_fan_duty(&mut self, duty: u8) -> Result<(), String> {
        self.fans
            .iter()
            .map(|fan| self.commander.set_fan_duty(*fan, duty))
            .collect::<Result<Vec<_>, String>>()
            .map(|_| ())
    }

    fn get_status(&mut self) -> String {
        format!(
            r#"CPU: {:.02} °C
GPU: {:.02} °C
Bottom: {:.02} °C
Back Fan: {}
Bottom Fan: {}
Fw: {}
Boot: {}"#,
            self.commander.get_temperature(1).unwrap_or_default(),
            self.commander.get_temperature(2).unwrap_or_default(),
            self.commander.get_temperature(3).unwrap_or_default(),
            self.commander.get_fan_speed(3).unwrap_or_default(),
            self.commander.get_fan_speed(4).unwrap_or_default(),
            self.commander.inner.borrow().fw_version,
            self.commander.inner.borrow().boot_loader,
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::commander_pro::*;
    use crate::cooler::MockCooler;

    fn mock_cooler() -> MockCooler {
        let mut cooler = MockCooler::new();
        cooler.add_response(vec![0, Command::GetFirmware as u8], vec![0, 1, 2, 3]);
        cooler.add_response(vec![0, Command::GetBootloader as u8], vec![0, 3, 4]);
        cooler.add_response(
            vec![0, Command::GetTempConfig as u8],
            vec![0, 1, 1, 1, 1, 0, 0, 0],
        );
        cooler.add_response(
            vec![0, Command::GetFanModes as u8],
            vec![0, 2, 2, 2, 0, 1, 1, 0, 0, 0],
        );
        cooler
    }

    #[test]
    fn test_init() {
        let commander = CommanderPro::new(mock_cooler());
        assert!(commander.is_ok());

        let commander = commander.unwrap();
        assert_eq!(
            commander.inner.borrow_mut().fw_version,
            String::from("1.2.3")
        );
        assert_eq!(
            commander.inner.borrow_mut().boot_loader,
            String::from("3.4")
        );
        assert_eq!(
            commander.inner.borrow_mut().sensors,
            vec![true, true, true, true]
        );
        assert_eq!(
            commander.inner.borrow_mut().fans,
            vec![
                FanMode::Pwm,
                FanMode::Pwm,
                FanMode::Pwm,
                FanMode::Off,
                FanMode::Dc,
                FanMode::Dc
            ]
        );
    }

    #[test]
    fn test_get_temp() {
        let mut cooler = mock_cooler();
        cooler.add_response(vec![0, Command::GetTemp as u8], vec![0, 1, 2]);
        let commander = CommanderPro::new(cooler).unwrap();
        assert_eq!(commander.get_temperature(0).unwrap(), 2.58);
    }

    #[test]
    fn test_get_fan() {
        let mut cooler = mock_cooler();
        cooler.add_response(vec![0, Command::GetFanRpm as u8], vec![0, 1, 2]);
        let commander = CommanderPro::new(cooler).unwrap();
        assert_eq!(commander.get_fan_speed(0).unwrap(), 258);
    }

    #[test]
    fn test_set_fan() {
        let mut cooler = mock_cooler();
        cooler.add_response(vec![0, Command::SetFanDuty as u8, 1, 20], vec![0, 1, 2]);
        let commander = CommanderPro::new(cooler).unwrap();
        assert!(commander.set_fan_duty(1, 20).is_ok());
    }
}
