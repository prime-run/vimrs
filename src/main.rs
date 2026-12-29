#![feature(test)]

use crate::deviceinfo::DeviceInfo;
use crate::mapping::*;
use crate::remapper::*;
use anyhow::{Context, Result};
use clap::{CommandFactory, Parser, Subcommand, ValueHint};
use std::path::PathBuf;
use std::time::Duration;

mod deviceinfo;
mod mapping;
mod remapper;

#[derive(Debug, Parser)]
#[command(
    name = "evremap",
    version,
    about = "Remap Linux input (evdev) events via a simple TOML config"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Command>,

    #[arg(value_name = "CONFIG-FILE", value_hint = ValueHint::FilePath)]
    config_file: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Command {
    ListDevices,

    ListKeys,

    DebugEvents {
        #[arg(long)]
        device_name: String,

        #[arg(long)]
        phys: Option<String>,
    },

    #[command(
        arg_required_else_help = true,
        about = "Apply mappings from a TOML config to a device"
    )]
    Remap {
        #[arg(
            value_name = "/path/to/config.toml",
            value_hint = ValueHint::FilePath,
            help = "Path to the remapping config (TOML). Required."
        )]
        config_file: PathBuf,

        #[arg(short, long, default_value_t = 2.0)]
        delay: f64,

        #[arg(long)]
        device_name: Option<String>,

        #[arg(long)]
        phys: Option<String>,

        #[arg(long)]
        wait_for_device: bool,
    },
}

pub fn list_keys() -> Result<()> {
    let mut keys: Vec<String> = EventCode::EV_KEY(KeyCode::KEY_RESERVED)
        .iter()
        .filter_map(|code| match code {
            EventCode::EV_KEY(_) => Some(format!("{code}")),
            _ => None,
        })
        .collect();
    keys.sort();

    Ok(())
}

fn setup_logger() {
    let mut builder = env_logger::Builder::new();
    builder.filter_level(log::LevelFilter::Info);
    let env = env_logger::Env::new()
        .filter("EVREMAP_LOG")
        .write_style("EVREMAP_LOG_STYLE");
    builder.parse_env(env);
    builder.init();
}

fn get_device(
    device_name: &str,
    phys: Option<&str>,
    wait_for_device: bool,
) -> anyhow::Result<DeviceInfo> {
    match deviceinfo::DeviceInfo::with_name(device_name, phys) {
        Ok(dev) => return Ok(dev),
        Err(err) if !wait_for_device => return Err(err),
        Err(err) => {
            log::warn!("{err:#}. Will wait until it is attached.");
        },
    }

    const MAX_SLEEP: Duration = Duration::from_secs(10);
    const ONE_SECOND: Duration = Duration::from_secs(1);
    let mut sleep = ONE_SECOND;

    loop {
        std::thread::sleep(sleep);
        sleep = (sleep + ONE_SECOND).min(MAX_SLEEP);

        match deviceinfo::DeviceInfo::with_name(device_name, phys) {
            Ok(dev) => return Ok(dev),
            Err(err) => {
                log::debug!("{err:#}");
            },
        }
    }
}

fn debug_events(device: DeviceInfo) -> Result<()> {
    let f =
        std::fs::File::open(&device.path).context(format!("opening {}", device.path.display()))?;
    let input = evdev_rs::Device::new_from_file(f).with_context(|| {
        format!("failed to create new Device from file {}", device.path.display())
    })?;

    loop {
        let (status, event) =
            input.next_event(evdev_rs::ReadFlag::NORMAL | evdev_rs::ReadFlag::BLOCKING)?;
        match status {
            evdev_rs::ReadStatus::Success => {
                if let EventCode::EV_KEY(key) = event.event_code {
                    log::info!("{key:?} {}", event.value);
                }
            },
            evdev_rs::ReadStatus::Sync => anyhow::bail!("ReadStatus::Sync!"),
        }
    }
}

/// Works out which devices to remap. The `--device-name`/`--phys` options select
/// exactly one device and take precedence over the devices in the config file.
fn resolve_devices(
    mapping_config: &MappingConfig,
    device_name: Option<String>,
    phys: Option<String>,
) -> Result<Vec<DeviceSpec>> {
    if device_name.is_some() || phys.is_some() {
        let device_name = match device_name {
            Some(device_name) => device_name,
            None => match mapping_config.devices.as_slice() {
                // A lone `--phys` overrides the `phys` of a single-device config.
                [only] => only.device_name.clone(),
                [] => anyhow::bail!(
                    "device_name is missing; specify it either in the config file or via the \
                     --device-name command line option"
                ),
                _ => anyhow::bail!(
                    "--phys requires --device-name when the config file declares multiple devices"
                ),
            },
        };
        return Ok(vec![DeviceSpec { device_name, phys }]);
    }

    if mapping_config.devices.is_empty() {
        anyhow::bail!(
            "device_name is missing; specify it either in the config file or via the \
             --device-name command line option"
        );
    }

    Ok(mapping_config.devices.clone())
}

/// Looks up every configured device before any of them is grabbed. That way, while
/// `--wait-for-device` polls for a missing device, the devices that are already
/// attached keep working normally instead of being grabbed but not read.
fn resolve_device_infos(devices: &[DeviceSpec], wait_for_device: bool) -> Result<Vec<DeviceInfo>> {
    let mut device_infos: Vec<DeviceInfo> = Vec::new();
    for spec in devices {
        let device_info = get_device(&spec.device_name, spec.phys.as_deref(), wait_for_device)?;
        if device_infos
            .iter()
            .any(|other| other.path == device_info.path)
        {
            log::warn!(
                "`{}` (phys: {}) is already covered by an earlier device entry; it will be \
                 remapped only once",
                spec.device_name,
                spec.phys
                    .as_deref()
                    .unwrap_or("<unspecified>")
            );
            continue;
        }
        device_infos.push(device_info);
    }
    Ok(device_infos)
}

/// Runs one mapper per device, each on its own thread since every mapper blocks on
/// the device it reads from. A mapper that stops with an error (for example, after
/// its device is unplugged) leaves the others running; this returns once all of
/// them have stopped, with the first error that occurred.
fn run_mappers(mappers: Vec<(DeviceInfo, InputMapper)>) -> Result<()> {
    let mut handles = vec![];
    for (device_info, mut mapper) in mappers {
        let path = device_info.path.clone();
        log::info!("Remapping `{}` ({})", device_info.name, path.display());

        handles.push(
            std::thread::Builder::new()
                .name("evremap-mapper".to_string())
                .spawn(move || {
                    let result = mapper.run_mapper();
                    if let Err(err) = &result {
                        log::error!("Remapper for {} stopped: {err:#}", path.display());
                    }
                    result
                })?,
        );
    }

    let mut first_error: Option<anyhow::Error> = None;
    for handle in handles {
        let result = handle
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("a remapper thread panicked")));
        if let Err(err) = result
            && first_error.is_none()
        {
            first_error = Some(err);
        }
    }

    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn do_remap(
    config_file: PathBuf,
    delay: f64,
    device_name: Option<String>,
    phys: Option<String>,
    wait_for_device: bool,
) -> Result<()> {
    let mapping_config = MappingConfig::from_file(&config_file)
        .context(format!("loading MappingConfig from {}", config_file.display()))?;
    let devices = resolve_devices(&mapping_config, device_name, phys)?;

    log::warn!("Short delay: release any keys now!");
    std::thread::sleep(Duration::from_secs_f64(delay));

    let device_infos = resolve_device_infos(&devices, wait_for_device)?;

    // Every mapper owns its own state, so each one needs its own copy of the mappings.
    let mappers = device_infos
        .into_iter()
        .map(|device_info| {
            let mapper =
                InputMapper::create_mapper(&device_info.path, mapping_config.mappings.clone())?;
            Ok((device_info, mapper))
        })
        .collect::<Result<Vec<_>>>()?;

    run_mappers(mappers)
}

fn main() -> Result<()> {
    setup_logger();
    let cli = Cli::parse();

    match cli.cmd {
        Some(Command::ListDevices) => deviceinfo::list_devices(),
        Some(Command::ListKeys) => list_keys(),
        Some(Command::DebugEvents { device_name, phys }) => {
            let device_info = get_device(&device_name, phys.as_deref(), false)?;
            debug_events(device_info)
        },
        Some(Command::Remap { config_file, delay, device_name, phys, wait_for_device }) => {
            do_remap(config_file, delay, device_name, phys, wait_for_device)
        },
        None => {
            if let Some(config_file) = cli.config_file {
                do_remap(config_file, 2.0, None, None, false)
            } else {
                Cli::command().print_help()?;
                println!();
                Ok(())
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_default_cmd() {
        let cli = Cli::try_parse_from(["evremap", "foo.toml"]).expect("parse ok");
        assert!(cli.cmd.is_none());
        assert_eq!(cli.config_file, Some(PathBuf::from("foo.toml")));
    }

    #[test]
    fn parse_remap_cmd() {
        let cli = Cli::try_parse_from([
            "evremap",
            "remap",
            "foo.toml",
            "--delay",
            "1.5",
            "--device-name",
            "dev",
            "--phys",
            "p",
            "--wait-for-device",
        ])
        .expect("parse ok");

        let Some(Command::Remap { config_file, delay, device_name, phys, wait_for_device }) =
            cli.cmd
        else {
            panic!("expected 'remap' subcommand");
        };

        assert_eq!(config_file, PathBuf::from("foo.toml"));
        assert!((delay - 1.5).abs() < f64::EPSILON);
        assert_eq!(device_name.as_deref(), Some("dev"));
        assert_eq!(phys.as_deref(), Some("p"));
        assert!(wait_for_device);
    }

    fn spec(device_name: &str, phys: Option<&str>) -> DeviceSpec {
        DeviceSpec { device_name: device_name.to_string(), phys: phys.map(str::to_string) }
    }

    fn two_device_config() -> MappingConfig {
        MappingConfig::from_toml(
            r#"
[[devices]]
device_name = "RAPOO Rapoo 2.4G Wireless Device"
phys = "usb-0000:00:14.0-1/input0"

[[devices]]
device_name = "AT Translated Set 2 keyboard"
"#,
        )
        .expect("parse ok")
    }

    #[test]
    fn devices_default_to_the_config() {
        let devices = resolve_devices(&two_device_config(), None, None).expect("resolve ok");
        assert_eq!(devices, vec![
            spec("RAPOO Rapoo 2.4G Wireless Device", Some("usb-0000:00:14.0-1/input0")),
            spec("AT Translated Set 2 keyboard", None),
        ]);
    }

    #[test]
    fn cli_device_name_selects_a_single_device() {
        let devices = resolve_devices(&two_device_config(), Some("Usb KeyBoard".into()), None)
            .expect("resolve ok");
        assert_eq!(devices, vec![spec("Usb KeyBoard", None)]);
    }

    #[test]
    fn cli_device_name_and_phys_select_a_single_device() {
        let devices = resolve_devices(
            &two_device_config(),
            Some("Usb KeyBoard".into()),
            Some("usb-1/input0".into()),
        )
        .expect("resolve ok");
        assert_eq!(devices, vec![spec("Usb KeyBoard", Some("usb-1/input0"))]);
    }

    #[test]
    fn cli_phys_alone_keeps_the_name_of_a_single_device_config() {
        let config =
            MappingConfig::from_toml("device_name = \"Usb KeyBoard\"\nphys = \"usb-1/input0\"\n")
                .expect("parse ok");
        let devices =
            resolve_devices(&config, None, Some("usb-2/input0".into())).expect("resolve ok");
        assert_eq!(devices, vec![spec("Usb KeyBoard", Some("usb-2/input0"))]);
    }

    #[test]
    fn cli_phys_alone_is_rejected_for_multiple_devices() {
        let err = resolve_devices(&two_device_config(), None, Some("usb-2/input0".into()))
            .expect_err("ambiguous");
        assert!(
            err.to_string()
                .contains("--device-name"),
            "{err}"
        );
    }

    #[test]
    fn cli_device_name_works_without_any_configured_device() {
        let config = MappingConfig::from_toml("").expect("parse ok");
        let devices =
            resolve_devices(&config, Some("Usb KeyBoard".into()), None).expect("resolve ok");
        assert_eq!(devices, vec![spec("Usb KeyBoard", None)]);
    }

    #[test]
    fn missing_device_name_is_reported() {
        let config = MappingConfig::from_toml("").expect("parse ok");
        let err = resolve_devices(&config, None, None).expect_err("no device");
        assert!(
            err.to_string()
                .contains("device_name is missing"),
            "{err}"
        );

        let err = resolve_devices(&config, None, Some("usb-1/input0".into()))
            .expect_err("no device name");
        assert!(
            err.to_string()
                .contains("device_name is missing"),
            "{err}"
        );
    }
}
