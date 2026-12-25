use std::io::{IsTerminal, Write};

use crate::{
    config::FanConfig,
    error::{Error, Result},
    FanPath,
};

#[derive(Debug)]
pub struct FanController {
    manual_file: Option<std::fs::File>,
    output_file: std::fs::File,
    config: FanConfig,

    min_speed: u32,
    max_speed: u32,
}

impl FanController {
    pub fn new(path: &FanPath, config: FanConfig) -> Result<Self> {
        let min_speed = std::fs::read_to_string(path.min_speed_path())
            .map_err(Error::MinSpeedRead)?
            .trim()
            .parse()
            .map_err(Error::MinSpeedParse)?;

        let max_speed = std::fs::read_to_string(path.max_speed_path())
            .map_err(Error::MaxSpeedRead)?
            .trim_end()
            .parse()
            .map_err(Error::MaxSpeedParse)?;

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
            config,
            min_speed,
            max_speed,
        };

        println!("Found fan: {this:#?}");
        Ok(this)
    }

    pub fn set_manual(&self, enabled: bool) -> Result<()> {
        self.manual_file
            .as_ref()
            .map_or(Ok(()), |mut p| {
                (&mut p).write_all(if enabled { b"1" } else { b"0" })
            })
            .map_err(Error::FanWrite)
    }

    pub fn set_speed(&self, mut speed: u32) -> Result<()> {
        if speed < self.min_speed {
            speed = self.min_speed;
        } else if speed > self.max_speed {
            speed = self.max_speed;
        }

        {
            let mut stdout = std::io::stdout().lock();
            if stdout.is_terminal() {
                print!("\x1b[1K\rSetting fan speed to {speed}");
                let _ = stdout.flush();
            }
        }

        write!(&self.output_file, "{speed}").map_err(Error::FanWrite)?;
        Ok(())
    }

    pub fn calc_speed(&self, temp: u8, sensor_speed_fraction: f32) -> u32 {
        if self.config.always_full_speed {
            return self.max_speed;
        }

        let fraction = self
            .config
            .curve
            .speed_fraction(temp as f32)
            .max(sensor_speed_fraction);
        (fraction * (self.max_speed - self.min_speed) as f32) as u32 + self.min_speed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Curve, CurveShape};

    fn fan(always_full_speed: bool) -> FanController {
        FanController {
            manual_file: None,
            output_file: std::fs::File::open("/dev/null").unwrap(),
            config: FanConfig {
                curve: Curve {
                    low_temp: 55,
                    high_temp: 80,
                    shape: CurveShape::Linear,
                },
                always_full_speed,
            },
            min_speed: 1250,
            max_speed: 6250,
        }
    }

    #[test]
    fn fan_that_is_always_at_full_speed_ignores_temperatures() {
        assert_eq!(fan(true).calc_speed(20, 0.0), 6250);
    }

    #[test]
    fn highest_requested_speed_wins() {
        let fan = fan(false);
        assert_eq!(fan.calc_speed(50, 0.0), 1250);
        assert_eq!(fan.calc_speed(50, 0.5), 3750);
        assert_eq!(fan.calc_speed(80, 0.5), 6250);
    }
}
