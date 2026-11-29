#![warn(rust_2018_idioms)]
#![warn(clippy::pedantic)]
#![allow(
    clippy::cast_lossless,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::similar_names,
    clippy::module_name_repetitions
)]

use std::{
    io::{ErrorKind, Read, Seek, Write},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{atomic::AtomicBool, Arc},
};

use arraydeque::ArrayDeque;
use fan_controller::FanController;
use nonempty::NonEmpty as NonEmptyVec;
use signal_hook::consts::{SIGINT, SIGTERM};

use config::load_fan_configs;
use error::{Error, Result};

mod config;
mod error;
mod fan_controller;

#[cfg(not(target_os = "linux"))]
compile_error!("This tool is only developed for Linux systems.");

#[cfg(debug_assertions)]
const PID_FILE: &str = "t2fand.pid";
#[cfg(not(debug_assertions))]
const PID_FILE: &str = "/run/t2fand.pid";

fn get_current_euid() -> libc::uid_t {
    // SAFETY: FFI call with no preconditions
    unsafe { libc::geteuid() }
}

fn join_suffix(mut path: PathBuf, suffix: &str) -> PathBuf {
    let file_name = path.file_name().unwrap().to_str().unwrap();
    path.set_file_name(format!("{file_name}{suffix}"));
    path
}

#[derive(Debug, Clone)]
enum FanPath {
    AppleSmc(PathBuf),
    Hwmon(PathBuf),
}

impl FanPath {
    pub fn is_hwmon(&self) -> bool {
        matches!(self, FanPath::Hwmon(_))
    }

    pub fn min_speed_path(&self) -> PathBuf {
        match self {
            FanPath::AppleSmc(path) | FanPath::Hwmon(path) => join_suffix(path.clone(), "_min"),
        }
    }
    pub fn max_speed_path(&self) -> PathBuf {
        match self {
            FanPath::AppleSmc(path) | FanPath::Hwmon(path) => join_suffix(path.clone(), "_max"),
        }
    }
    pub fn input_path(&self) -> PathBuf {
        match self {
            FanPath::AppleSmc(path) => join_suffix(path.clone(), "_output"),
            FanPath::Hwmon(path) => join_suffix(path.clone(), "_target"),
        }
    }
    pub fn manual_path(&self) -> Option<PathBuf> {
        match self {
            FanPath::AppleSmc(path) => Some(join_suffix(path.clone(), "_manual")),
            FanPath::Hwmon(_) => None,
        }
    }
}

fn collect_fan_paths<F>(
    pattern: &str,
    mut filter: F,
    wrap: fn(PathBuf) -> FanPath,
) -> Result<Vec<FanPath>>
where
    F: FnMut(&Path) -> bool,
{
    Ok(glob::glob(pattern)?
        .filter_map(Result::ok)
        .filter(|p| filter(p))
        .filter_map(|mut path| {
            let file_name = path.file_name()?.to_str()?;
            let fan_name = file_name.strip_suffix("_input")?;
            let fan_name_owned = fan_name.to_owned();
            path.set_file_name(fan_name_owned);
            Some(wrap(path))
        })
        .collect())
}

fn is_macsmc_hwmon(fan_input_path: &Path) -> bool {
    fan_input_path
        .parent()
        .map(|p| p.join("name"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|name| name.trim() == "macsmc_hwmon")
}

fn find_fan_paths() -> Result<NonEmptyVec<FanPath>> {
    // Prefer the canonical ACPI bus path (covers both LNXSYSTM and PCI hierarchies
    // without duplicates), falling back to the legacy PCI glob if absent.
    let mut applesmc_fans = collect_fan_paths(
        "/sys/bus/acpi/devices/APP0001:00/fan*_input",
        |_| true,
        FanPath::AppleSmc,
    )?;
    if applesmc_fans.is_empty() {
        applesmc_fans = collect_fan_paths(
            "/sys/devices/pci*/*/*/*/APP0001:00/fan*_input",
            |_| true,
            FanPath::AppleSmc,
        )?;
    }
    if let Some(fans) = NonEmptyVec::from_vec(applesmc_fans) {
        return Ok(fans);
    }

    let hwmon_fans = collect_fan_paths(
        "/sys/class/hwmon/hwmon*/fan*_input",
        is_macsmc_hwmon,
        FanPath::Hwmon,
    )?;
    NonEmptyVec::from_vec(hwmon_fans).ok_or(Error::NoFan)
}

fn acquire_pid_file(pid_path: &Path) -> Result<std::fs::File> {
    loop {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(pid_path)
            .map_err(Error::PidWrite)?;

        // SAFETY: `file.as_raw_fd()` is a valid open file descriptor for the duration of this call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let err = std::io::Error::last_os_error();
            return if err.kind() == ErrorKind::WouldBlock {
                Err(Error::AlreadyRunning)
            } else {
                Err(Error::PidWrite(err))
            };
        }

        // Verify the locked fd still refers to the file at `pid_path` in case a prior
        // instance unlinked it between `open` and `flock`.
        let fd_meta = file.metadata().map_err(Error::PidWrite)?;
        match std::fs::metadata(pid_path) {
            Ok(path_meta)
                if fd_meta.dev() == path_meta.dev() && fd_meta.ino() == path_meta.ino() => {}
            Ok(_) => continue,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(Error::PidWrite(err)),
        }

        let current_pid = std::process::id().to_string();
        file.set_len(0)
            .and_then(|()| file.rewind())
            .and_then(|()| file.write_all(current_pid.as_bytes()))
            .map_err(Error::PidWrite)?;

        return Ok(file);
    }
}

fn read_temp_file(temp_file: &mut std::fs::File, temp_buf: &mut String) -> Result<u8> {
    temp_file
        .read_to_string(temp_buf)
        .map_err(Error::TempRead)?;

    temp_file.rewind().map_err(Error::TempSeek)?;

    let temp = temp_buf.trim_end().parse::<u32>().map_err(Error::TempParse);
    temp_buf.clear();
    temp.map(|t| (t / 1000) as u8)
}

fn find_temp_file(temps: glob::Paths, temp_buf: &mut String) -> Option<std::fs::File> {
    for temp_path_res in temps {
        let Ok(temp_path) = temp_path_res else {
            let _ = writeln!(std::io::stderr(), "Unable to read glob path");
            continue;
        };

        let Ok(mut temp_file) = std::fs::File::open(temp_path) else {
            let _ = writeln!(std::io::stderr(), "Unable to open temperature sensor");
            continue;
        };

        if read_temp_file(&mut temp_file, temp_buf).is_ok() {
            return Some(temp_file);
        }
    }

    None
}

fn find_cpu_temp_file(temp_buf: &mut String) -> Result<std::fs::File> {
    let temps = glob::glob("/sys/devices/platform/coretemp.0/hwmon/hwmon*/temp1_input")?;
    find_temp_file(temps, temp_buf).ok_or(Error::NoCpu)
}

fn find_gpu_temp_file(temp_buf: &mut String) -> Result<Option<std::fs::File>> {
    let temps = glob::glob("/sys/class/drm/card0/device/hwmon/hwmon*/temp1_input")?;
    Ok(find_temp_file(temps, temp_buf))
}

fn main() -> ExitCode {
    match real_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::FAILURE
        }
    }
}

const MAX_CONSECUTIVE_WRITE_FAILURES: u32 = 10;

fn format_error_with_source(err: &Error) -> String {
    match std::error::Error::source(err) {
        Some(source) => format!("{err}: {source}"),
        None => err.to_string(),
    }
}

fn apply_fan_speeds<'a>(
    fans: impl IntoIterator<Item = &'a FanController>,
    mean_temp: u8,
    consecutive_failures: &mut [u32],
) -> Result<bool> {
    let mut all_ok = true;
    for (idx, fan) in fans.into_iter().enumerate() {
        match fan.set_speed(fan.calc_speed(mean_temp)) {
            Ok(()) => {
                consecutive_failures[idx] = 0;
            }
            Err(err) => {
                consecutive_failures[idx] += 1;
                if consecutive_failures[idx] == 1 {
                    let _ = writeln!(
                        std::io::stderr(),
                        "Warning: failed to set speed for Fan{}: {}",
                        idx + 1,
                        format_error_with_source(&err)
                    );
                }
                if consecutive_failures[idx] >= MAX_CONSECUTIVE_WRITE_FAILURES {
                    return Err(err);
                }
                all_ok = false;
            }
        }
    }
    Ok(all_ok)
}

fn start_temp_loop(
    mut temp_buffer: String,
    mut cpu_temp_file: std::fs::File,
    mut gpu_temp_file: Option<std::fs::File>,
    fans: &NonEmptyVec<FanController>,
    cancellation_token: &Arc<AtomicBool>,
) -> Result<()> {
    let mut last_temp: Option<u16> = None;
    let mut temps = ArrayDeque::<u8, 50, arraydeque::Wrapping>::new();
    let mut was_long_sleep = false;
    let mut consecutive_failures = vec![0u32; fans.len()];
    while !cancellation_token.load(std::sync::atomic::Ordering::Relaxed) {
        let cpu_temp = read_temp_file(&mut cpu_temp_file, &mut temp_buffer)?;
        let temp = if let Some(gpu_temp_file) = &mut gpu_temp_file {
            let gpu_temp = read_temp_file(gpu_temp_file, &mut temp_buffer)?;
            if gpu_temp > cpu_temp {
                gpu_temp
            } else {
                cpu_temp
            }
        } else {
            cpu_temp
        };

        temps.push_back(temp);
        if was_long_sleep {
            // Avoid messing up the mean due to the longer sleep.
            for _ in 0..9 {
                temps.push_back(temp);
            }
        }

        let sum_temp: u16 = temps.iter().map(|t| *t as u16).sum();
        let mean_temp = sum_temp / (temps.len() as u16);
        if last_temp == Some(mean_temp) {
            std::thread::sleep(std::time::Duration::from_secs(1));
            was_long_sleep = true;
        } else {
            let all_ok = apply_fan_speeds(fans.iter(), mean_temp as u8, &mut consecutive_failures)?;
            last_temp = all_ok.then_some(mean_temp);

            std::thread::sleep(std::time::Duration::from_millis(100));
            was_long_sleep = false;
        }
    }

    Ok(())
}

const MACSMC_MANUAL_FILE: &str = "/sys/module/macsmc_hwmon/parameters/fan_control";
fn enable_macsmc_manual_support() -> Result<()> {
    if let Ok(true) = std::fs::exists(MACSMC_MANUAL_FILE) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(MACSMC_MANUAL_FILE)
            .map_err(Error::MacSmcManualToggle)?
            .write_all("1".as_bytes())
            .map_err(Error::MacSmcManualToggle)?;
        let _ = writeln!(std::io::stdout(), "Enabled macsmc fan control support");
    }
    Ok(())
}

fn release_fans<'a>(fans: impl IntoIterator<Item = &'a FanController>) -> Result<()> {
    let mut first_err = None;
    for (idx, fan) in fans.into_iter().enumerate() {
        if let Err(err) = fan.set_manual(false) {
            let _ = writeln!(
                std::io::stderr(),
                "Warning: failed to release Fan{} back to firmware: {}",
                idx + 1,
                format_error_with_source(&err)
            );
            if first_err.is_none() {
                first_err = Some(err);
            }
        }
    }
    first_err.map_or(Ok(()), Err)
}

fn remove_owned_pid_file(pid_path: &Path, lock_file: &std::fs::File) -> Result<()> {
    let fd_meta = lock_file.metadata().map_err(Error::PidDelete)?;
    match std::fs::metadata(pid_path) {
        Ok(path_meta) if fd_meta.dev() == path_meta.dev() && fd_meta.ino() == path_meta.ino() => {
            match std::fs::remove_file(pid_path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
                Err(err) => Err(Error::PidDelete(err)),
            }
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(Error::PidDelete(err)),
    }
}

fn with_pid_file<F>(pid_path: &Path, f: F) -> Result<()>
where
    F: FnOnce() -> Result<()>,
{
    let pid_lock = acquire_pid_file(pid_path)?;
    let run_res = f();
    let pid_res = remove_owned_pid_file(pid_path, &pid_lock);
    match (run_res, pid_res) {
        (Err(err), _) | (_, Err(err)) => Err(err),
        (Ok(()), Ok(())) => Ok(()),
    }
}

fn run_daemon(cancellation_token: &Arc<AtomicBool>) -> Result<()> {
    let mut temp_buffer = String::new();

    let fan_paths = find_fan_paths()?;
    if fan_paths.first().is_hwmon() {
        enable_macsmc_manual_support()?;
    }
    let fans = load_fan_configs(fan_paths)?;
    let cpu_temp_file = find_cpu_temp_file(&mut temp_buffer)?;
    let gpu_temp_file = find_gpu_temp_file(&mut temp_buffer)?;

    let _ = writeln!(std::io::stdout());
    let mut acquired = 0usize;
    let mut acquire_err = None;
    for fan in &fans {
        if let Err(err) = fan.set_manual(true) {
            acquire_err = Some(err);
            break;
        }
        acquired += 1;
    }

    let run_res = if let Some(err) = acquire_err {
        Err(err)
    } else {
        start_temp_loop(
            temp_buffer,
            cpu_temp_file,
            gpu_temp_file,
            &fans,
            cancellation_token,
        )
    };

    let release_res = release_fans(fans.iter().take(acquired));
    let _ = writeln!(std::io::stdout(), "T2 Fan Daemon is shutting down...");

    match (run_res, release_res) {
        (Err(err), _) | (_, Err(err)) => Err(err),
        (Ok(()), Ok(())) => Ok(()),
    }
}

fn real_main() -> Result<()> {
    if get_current_euid() != 0 {
        return Err(Error::NotRoot);
    }

    let cancellation_token = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(SIGINT, cancellation_token.clone()).map_err(Error::Signal)?;
    signal_hook::flag::register(SIGTERM, cancellation_token.clone()).map_err(Error::Signal)?;

    with_pid_file(Path::new(PID_FILE), || run_daemon(&cancellation_token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn hwmon_filter_matches_only_macsmc_hwmon() {
        let base =
            std::env::temp_dir().join(format!("t2fanrd-hwmon-filter-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        let macsmc = base.join("hwmon6");
        let amdgpu = base.join("hwmon1");
        fs::create_dir_all(&macsmc).unwrap();
        fs::create_dir_all(&amdgpu).unwrap();

        fs::write(macsmc.join("name"), "macsmc_hwmon\n").unwrap();
        fs::write(macsmc.join("fan1_input"), "1832\n").unwrap();
        fs::write(amdgpu.join("name"), "amdgpu\n").unwrap();
        fs::write(amdgpu.join("fan1_input"), "0\n").unwrap();

        assert!(is_macsmc_hwmon(&macsmc.join("fan1_input")));
        assert!(!is_macsmc_hwmon(&amdgpu.join("fan1_input")));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn release_fans_releases_second_fan_even_if_first_fails() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("t2fanrd-release-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // Fan 1 targets /dev/full so writing "0" fails with ENOSPC.
        fs::write(base.join("fan1_min"), "1836\n").unwrap();
        fs::write(base.join("fan1_max"), "5616\n").unwrap();
        symlink("/dev/full", base.join("fan1_target")).unwrap();

        // Fan 2 is a normal writable target file.
        fs::write(base.join("fan2_min"), "1700\n").unwrap();
        fs::write(base.join("fan2_max"), "5200\n").unwrap();
        fs::write(base.join("fan2_target"), "3000\n").unwrap();

        let fan1 = FanController::new(
            &FanPath::Hwmon(base.join("fan1")),
            config::FanConfig::default(),
        )
        .unwrap();
        let fan2 = FanController::new(
            &FanPath::Hwmon(base.join("fan2")),
            config::FanConfig::default(),
        )
        .unwrap();

        // release_fans should report Fan 1's error AND still release Fan 2 to firmware ("0").
        assert!(release_fans([&fan1, &fan2]).is_err());
        assert_eq!(fs::read_to_string(base.join("fan2_target")).unwrap(), "0");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn apply_fan_speeds_bounds_persistent_failures_and_resets_on_recovery() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("t2fanrd-retries-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        fs::write(base.join("fan1_min"), "1836\n").unwrap();
        fs::write(base.join("fan1_max"), "5616\n").unwrap();
        symlink("/dev/full", base.join("fan1_target")).unwrap();

        fs::write(base.join("fan2_min"), "1700\n").unwrap();
        fs::write(base.join("fan2_max"), "5200\n").unwrap();
        fs::write(base.join("fan2_target"), "2000\n").unwrap();

        let failing_fan = FanController::new(
            &FanPath::Hwmon(base.join("fan1")),
            config::FanConfig::default(),
        )
        .unwrap();
        let healthy_fan = FanController::new(
            &FanPath::Hwmon(base.join("fan2")),
            config::FanConfig::default(),
        )
        .unwrap();

        // Transient failures below the cap return Ok(false) so the loop retries;
        // reaching MAX_CONSECUTIVE_WRITE_FAILURES returns Err so shutdown hands fans back.
        let mut failures = [0u32; 2];
        for _ in 1..MAX_CONSECUTIVE_WRITE_FAILURES {
            assert!(!apply_fan_speeds([&failing_fan, &healthy_fan], 65, &mut failures).unwrap());
            assert_eq!(failures[1], 0);
        }
        assert!(apply_fan_speeds([&failing_fan, &healthy_fan], 65, &mut failures).is_err());

        // A successful write resets the per-fan consecutive failure counter.
        let mut recovery_failures = [MAX_CONSECUTIVE_WRITE_FAILURES - 1];
        assert!(apply_fan_speeds([&healthy_fan], 65, &mut recovery_failures).unwrap());
        assert_eq!(recovery_failures[0], 0);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn with_pid_file_removes_pid_file_on_startup_error() {
        let pid_path =
            std::env::temp_dir().join(format!("t2fanrd-pid-cleanup-{}.pid", std::process::id()));
        let _ = fs::remove_file(&pid_path);

        let err = with_pid_file(&pid_path, || {
            assert!(pid_path.exists());
            Err(Error::InvalidSpeedBounds(5616, 1836))
        })
        .unwrap_err();

        assert!(matches!(err, Error::InvalidSpeedBounds(5616, 1836)));
        assert!(!pid_path.exists());
    }

    #[test]
    fn empty_pid_file_does_not_report_already_running() {
        let pid_path =
            std::env::temp_dir().join(format!("t2fanrd-empty-pid-{}.pid", std::process::id()));
        fs::write(&pid_path, "").unwrap();

        with_pid_file(&pid_path, || Ok(())).unwrap();
        assert!(!pid_path.exists());
    }

    #[test]
    fn second_pid_file_acquisition_fails_while_lock_is_held() {
        let pid_path =
            std::env::temp_dir().join(format!("t2fanrd-lock-pid-{}.pid", std::process::id()));
        let _ = fs::remove_file(&pid_path);

        with_pid_file(&pid_path, || {
            let err = acquire_pid_file(&pid_path).unwrap_err();
            assert!(matches!(err, Error::AlreadyRunning));
            Ok(())
        })
        .unwrap();
        assert!(!pid_path.exists());
    }
}
