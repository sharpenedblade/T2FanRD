use std::{
    io::{ErrorKind, IsTerminal, Seek, Write},
    path::{Path, PathBuf},
};

use crate::{
    config::{FanConfig, SpeedCurve},
    error::{Error, Result},
    FanPath,
};

/// Margin kept inside `macsmc_hwmon` min/max RPM bounds to prevent `EINVAL`
/// when the SMC's reported min/max readings jitter slightly between cycles.
const HWMON_RPM_MARGIN: u32 = 20;

fn read_speed(path: &Path) -> std::io::Result<Option<u32>> {
    let raw = std::fs::read_to_string(path)?;
    Ok(raw.trim().parse().ok())
}

#[derive(Debug)]
pub struct FanController {
    manual_file: Option<std::fs::File>,
    output_file: std::fs::File,
    min_speed_path: PathBuf,
    max_speed_path: PathBuf,
    is_hwmon: bool,
    config: FanConfig,

    min_speed: u32,
    max_speed: u32,
}

impl FanController {
    pub fn new(path: &FanPath, config: FanConfig) -> Result<Self> {
        let min_speed_path = path.min_speed_path();
        let max_speed_path = path.max_speed_path();

        let min_speed = std::fs::read_to_string(&min_speed_path)
            .map_err(Error::MinSpeedRead)?
            .trim()
            .parse()
            .map_err(Error::MinSpeedParse)?;

        let max_speed = std::fs::read_to_string(&max_speed_path)
            .map_err(Error::MaxSpeedRead)?
            .trim_end()
            .parse()
            .map_err(Error::MaxSpeedParse)?;

        if min_speed > max_speed {
            return Err(Error::InvalidSpeedBounds(min_speed, max_speed));
        }

        let mut open_options = std::fs::OpenOptions::new();
        open_options.write(true).truncate(true);

        let manual_file = path
            .manual_path()
            .map(|p| open_options.open(p))
            .transpose()
            .map_err(Error::FanOpen)?;

        let output_file = open_options
            .open(path.input_path())
            .map_err(Error::FanOpen)?;

        let this = Self {
            manual_file,
            output_file,
            min_speed_path,
            max_speed_path,
            is_hwmon: path.is_hwmon(),
            config,
            min_speed,
            max_speed,
        };

        let _ = writeln!(std::io::stdout(), "Found fan: {this:#?}");
        Ok(this)
    }

    pub fn set_manual(&self, enabled: bool) -> Result<()> {
        match self.manual_file.as_ref() {
            Some(mut p) => {
                p.rewind().map_err(Error::FanWrite)?;
                p.write_all(if enabled { b"1" } else { b"0" })
                    .map_err(Error::FanWrite)
            }
            // On macsmc_hwmon, writing 0 to fanN_target hands control back to firmware.
            None if !enabled => {
                (&self.output_file).rewind().map_err(Error::FanWrite)?;
                write!(&self.output_file, "0").map_err(Error::FanWrite)
            }
            None => Ok(()),
        }
    }

    fn effective_bounds(&self) -> (u32, u32) {
        if !self.is_hwmon {
            return (self.min_speed, self.max_speed);
        }

        // Validate live bounds as a pair so a transient bad read never produces min > max.
        let (min, max) = match (
            read_speed(&self.min_speed_path).ok().flatten(),
            read_speed(&self.max_speed_path).ok().flatten(),
        ) {
            (Some(live_min), Some(live_max)) if live_min <= live_max => (live_min, live_max),
            _ => (self.min_speed, self.max_speed),
        };

        if max > min.saturating_add(HWMON_RPM_MARGIN * 2) {
            (min + HWMON_RPM_MARGIN, max - HWMON_RPM_MARGIN)
        } else {
            (min, max)
        }
    }

    fn write_target_speed(&self, speed: u32) -> std::io::Result<()> {
        (&self.output_file).rewind()?;
        write!(&self.output_file, "{speed}")
    }

    pub fn set_speed(&self, speed: u32) -> Result<()> {
        let (min_speed, max_speed) = self.effective_bounds();
        let clamped = speed.clamp(min_speed, max_speed);

        {
            let mut stdout = std::io::stdout().lock();
            if stdout.is_terminal() {
                let _ = write!(stdout, "\x1b[1K\rSetting fan speed to {clamped}");
                let _ = stdout.flush();
            }
        }

        match self.write_target_speed(clamped) {
            Ok(()) => Ok(()),
            // On macsmc_hwmon, min/max can shift between read and write; refresh and retry once.
            Err(err) if self.is_hwmon && err.kind() == ErrorKind::InvalidInput => {
                let (retry_min, retry_max) = self.effective_bounds();
                let retry_speed = speed.clamp(retry_min, retry_max);
                self.write_target_speed(retry_speed)
                    .map_err(Error::FanWrite)
            }
            Err(err) => Err(Error::FanWrite(err)),
        }
    }

    pub fn calc_speed(&self, temp: u8) -> u32 {
        if self.config.always_full_speed {
            return self.max_speed;
        }

        if temp <= self.config.low_temp {
            return self.min_speed;
        }
        if temp >= self.config.high_temp {
            return self.max_speed;
        }

        let temp = temp as u32;
        let low_temp = self.config.low_temp as u32;
        let high_temp = self.config.high_temp as u32;
        match self.config.speed_curve {
            SpeedCurve::Linear => {
                ((temp - low_temp) as f32 / (high_temp - low_temp) as f32
                    * (self.max_speed - self.min_speed) as f32) as u32
                    + self.min_speed
            }
            SpeedCurve::Exponential => {
                ((temp - low_temp).pow(3) as f32 / (high_temp - low_temp).pow(3) as f32
                    * (self.max_speed - self.min_speed) as f32) as u32
                    + self.min_speed
            }
            SpeedCurve::Logarithmic => {
                (((temp - low_temp) as f32).log((high_temp - low_temp) as f32)
                    * (self.max_speed - self.min_speed) as f32) as u32
                    + self.min_speed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn make_temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("t2fanrd-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn hwmon_shutdown_hands_control_back_to_firmware() {
        let dir = make_temp_dir("hwmon-handback");
        fs::write(dir.join("fan1_min"), "1836\n").unwrap();
        fs::write(dir.join("fan1_max"), "5616\n").unwrap();
        fs::write(dir.join("fan1_target"), "3000\n").unwrap();

        let fan_path = FanPath::Hwmon(dir.join("fan1"));
        let controller = FanController::new(&fan_path, FanConfig::default()).unwrap();

        controller.set_manual(true).unwrap();
        controller.set_manual(false).unwrap();

        assert_eq!(fs::read_to_string(dir.join("fan1_target")).unwrap(), "0");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hwmon_set_speed_rereads_bounds_with_margin() {
        let dir = make_temp_dir("hwmon-margin");
        fs::write(dir.join("fan1_min"), "1700\n").unwrap();
        fs::write(dir.join("fan1_max"), "4400\n").unwrap();
        fs::write(dir.join("fan1_target"), "1700\n").unwrap();

        let fan_path = FanPath::Hwmon(dir.join("fan1"));
        let controller = FanController::new(&fan_path, FanConfig::default()).unwrap();

        // Simulate SMC min/max jitter after startup.
        fs::write(dir.join("fan1_min"), "1705\n").unwrap();
        fs::write(dir.join("fan1_max"), "4395\n").unwrap();

        controller.set_speed(1700).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("fan1_target")).unwrap(),
            (1705 + HWMON_RPM_MARGIN).to_string()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn applesmc_shutdown_writes_zero_to_manual() {
        let dir = make_temp_dir("applesmc-handback");
        fs::write(dir.join("fan1_min"), "1836\n").unwrap();
        fs::write(dir.join("fan1_max"), "5616\n").unwrap();
        fs::write(dir.join("fan1_manual"), "0\n").unwrap();
        fs::write(dir.join("fan1_output"), "1836\n").unwrap();

        let fan_path = FanPath::AppleSmc(dir.join("fan1"));
        let controller = FanController::new(&fan_path, FanConfig::default()).unwrap();

        controller.set_manual(true).unwrap();
        assert_eq!(fs::read_to_string(dir.join("fan1_manual")).unwrap(), "1");
        controller.set_manual(false).unwrap();
        assert_eq!(fs::read_to_string(dir.join("fan1_manual")).unwrap(), "0");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hwmon_inverted_live_bounds_fall_back_without_panicking() {
        let dir = make_temp_dir("hwmon-inverted-live");
        fs::write(dir.join("fan1_min"), "1836\n").unwrap();
        fs::write(dir.join("fan1_max"), "5616\n").unwrap();
        fs::write(dir.join("fan1_target"), "2000\n").unwrap();

        let fan_path = FanPath::Hwmon(dir.join("fan1"));
        let controller = FanController::new(&fan_path, FanConfig::default()).unwrap();

        // Simulate a bogus live SMC read where max < min.
        fs::write(dir.join("fan1_min"), "5000\n").unwrap();
        fs::write(dir.join("fan1_max"), "0\n").unwrap();

        controller.set_speed(1000).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("fan1_target")).unwrap(),
            (1836 + HWMON_RPM_MARGIN).to_string()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_rejects_inverted_bounds() {
        let dir = make_temp_dir("inverted-startup");
        fs::write(dir.join("fan1_min"), "5616\n").unwrap();
        fs::write(dir.join("fan1_max"), "1836\n").unwrap();
        fs::write(dir.join("fan1_target"), "2000\n").unwrap();

        let fan_path = FanPath::Hwmon(dir.join("fan1"));
        let err = FanController::new(&fan_path, FanConfig::default()).unwrap_err();
        assert!(matches!(err, Error::InvalidSpeedBounds(5616, 1836)));
        let _ = fs::remove_dir_all(&dir);
    }
}
