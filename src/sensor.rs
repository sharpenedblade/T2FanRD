use std::path::{Path, PathBuf};

use crate::{
    config::{Curve, SensorConfig},
    error::Result,
    read_millidegrees,
};

#[derive(Debug)]
pub struct Sensor {
    name: String,
    file: std::fs::File,
    curve: Curve,
    failing: bool,
}

impl Sensor {
    fn speed_fraction(&mut self, temp_buf: &mut String) -> f32 {
        match read_millidegrees::<i32>(&mut self.file, temp_buf) {
            Ok(temp) => {
                self.failing = false;
                // Rounded to 0.1 °C, so that noise does not defeat the unchanged-input check in
                // start_temp_loop.
                let degrees = (temp as f32 / 100.0).round() / 10.0;
                self.curve.speed_fraction(degrees)
            }
            Err(err) => {
                if !self.failing {
                    eprintln!(
                        "Sensor {} cannot be read, ignoring it for now: {err:?}",
                        self.name
                    );
                }
                self.failing = true;
                0.0
            }
        }
    }
}

pub fn highest_speed_fraction(sensors: &mut [Sensor], temp_buf: &mut String) -> f32 {
    sensors
        .iter_mut()
        .map(|sensor| sensor.speed_fraction(temp_buf))
        .fold(0.0, f32::max)
}

fn label_matches(label: &str, name: &str) -> bool {
    let label = label.trim();
    label == name
        || label
            .strip_suffix(')')
            .and_then(|label| label.strip_suffix(name))
            .is_some_and(|label| label.ends_with('('))
}

fn find_input(hwmon_root: &Path, name: &str) -> Result<Option<PathBuf>> {
    // applesmc keeps its sensors on the parent device
    for pattern in ["hwmon*/temp*_label", "hwmon*/device/temp*_label"] {
        let label_path = glob::glob(&hwmon_root.join(pattern).to_string_lossy())?
            .filter_map(Result::ok)
            .find(|path| {
                std::fs::read_to_string(path).is_ok_and(|label| label_matches(&label, name))
            });
        if let Some(path) = label_path {
            let file_name = path.file_name().unwrap().to_string_lossy();
            return Ok(Some(
                path.with_file_name(file_name.replace("_label", "_input")),
            ));
        }
    }

    Ok(None)
}

pub fn open_sensors(configs: Vec<SensorConfig>) -> Result<Vec<Sensor>> {
    open_sensors_in(Path::new("/sys/class/hwmon"), configs)
}

fn open_sensors_in(hwmon_root: &Path, configs: Vec<SensorConfig>) -> Result<Vec<Sensor>> {
    let mut sensors = Vec::with_capacity(configs.len());
    for SensorConfig { name, curve } in configs {
        let Some(path) = find_input(hwmon_root, &name)? else {
            eprintln!("No temperature sensor labelled {name} found, ignoring it");
            continue;
        };

        match std::fs::File::open(&path) {
            Ok(file) => {
                println!("Found sensor: {name} at {}, {curve:?}", path.display());
                sensors.push(Sensor {
                    name,
                    file,
                    curve,
                    failing: false,
                });
            }
            Err(err) => eprintln!("Unable to open sensor {name}, ignoring it: {err}"),
        }
    }

    Ok(sensors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CurveShape;

    struct Hwmon(PathBuf);

    impl Hwmon {
        fn new(test: &str) -> Self {
            let root = std::env::temp_dir().join(format!("t2fanrd-{test}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            Self(root)
        }

        fn write(&self, input: &str, label: &str, temp: &str) {
            let input = self.0.join(input);
            std::fs::create_dir_all(input.parent().unwrap()).unwrap();
            let label_file = input.to_string_lossy().replace("_input", "_label");
            std::fs::write(label_file, format!("{label}\n")).unwrap();
            std::fs::write(input, format!("{temp}\n")).unwrap();
        }

        fn open(&self, names: &[&str]) -> Vec<Sensor> {
            let configs = names.iter().map(|name| SensorConfig {
                name: (*name).to_owned(),
                curve: Curve {
                    low_temp: 40,
                    high_temp: 44,
                    shape: CurveShape::Linear,
                },
            });
            open_sensors_in(&self.0, configs.collect()).unwrap()
        }
    }

    impl Drop for Hwmon {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn assert_fraction(sensors: &mut [Sensor], expected: f32) {
        let actual = highest_speed_fraction(sensors, &mut String::new());
        assert!((actual - expected).abs() < 1e-4, "{actual} != {expected}");
    }

    const BATTERY: &str = "Battery Temperature (TB0T)";
    const CASE: &str = "Synthetic Top Skin Temperature (Ts1S)";

    #[test]
    fn sensor_is_named_by_its_smc_key_or_whole_label() {
        assert!(label_matches(
            "Synthetic Top Skin Temperature (Ts1S)\n",
            "Ts1S"
        ));
        assert!(label_matches("Package id 0\n", "Package id 0"));
        assert!(!label_matches(CASE, "s1S"));
        assert!(!label_matches(
            "Synthetic Bottom Skin Temperature (Ts0S)",
            "Ts1S"
        ));
    }

    #[test]
    fn highest_requested_speed_wins() {
        let hwmon = Hwmon::new("hottest");
        hwmon.write("hwmon3/temp1_input", CASE, "42500");
        hwmon.write("hwmon3/temp2_input", BATTERY, "41000");
        assert_fraction(&mut hwmon.open(&["Ts1S", "TB0T"]), 0.625);
    }

    #[test]
    fn applesmc_sensor_is_found_on_the_parent_device() {
        let hwmon = Hwmon::new("applesmc");
        hwmon.write("hwmon3/device/temp1_input", "Ts1S", "42000");
        assert_fraction(&mut hwmon.open(&["Ts1S"]), 0.5);
    }

    #[test]
    fn sensor_the_machine_lacks_is_ignored() {
        let hwmon = Hwmon::new("missing");
        hwmon.write("hwmon3/temp1_input", CASE, "42000");
        assert_fraction(&mut hwmon.open(&["Nope", "Ts1S"]), 0.5);
    }

    #[test]
    fn sensor_that_cannot_be_opened_is_ignored() {
        let hwmon = Hwmon::new("unopenable");
        hwmon.write("hwmon3/temp1_input", CASE, "42000");
        hwmon.write("hwmon3/temp2_input", BATTERY, "43000");
        std::fs::remove_file(hwmon.0.join("hwmon3/temp2_input")).unwrap();
        assert_fraction(&mut hwmon.open(&["Ts1S", "TB0T"]), 0.5);
    }

    #[test]
    fn drift_below_a_tenth_of_a_degree_keeps_the_speed() {
        let hwmon = Hwmon::new("drift");
        hwmon.write("hwmon3/temp1_input", CASE, "42040");
        assert_fraction(&mut hwmon.open(&["Ts1S"]), 0.5);
    }

    #[test]
    fn unreadable_sensor_is_ignored_until_it_recovers() {
        let hwmon = Hwmon::new("unreadable");
        hwmon.write("hwmon3/temp1_input", CASE, "43000");
        hwmon.write("hwmon3/temp2_input", BATTERY, "41000");
        let mut sensors = hwmon.open(&["Ts1S", "TB0T"]);

        hwmon.write("hwmon3/temp1_input", CASE, "garbage");
        assert_fraction(&mut sensors, 0.25);
        hwmon.write("hwmon3/temp1_input", CASE, "43000");
        assert_fraction(&mut sensors, 0.75);
    }
}
