use anyhow::{Context, bail};
pub use evdev_rs::enums::{EV_KEY as KeyCode, EventCode, EventType};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use thiserror::Error;

fn all_ev_keys() -> Vec<KeyCode> {
    EventCode::EV_KEY(KeyCode::KEY_RESERVED)
        .iter()
        .filter_map(|ec| if let EventCode::EV_KEY(k) = ec { Some(k) } else { None })
        .collect()
}

/// One physical device that the mappings should be applied to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DeviceSpec {
    pub device_name: String,

    #[serde(default)]
    pub phys: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MappingConfig {
    /// The devices to remap. Can be empty when the device is meant to be
    /// selected on the command line instead.
    pub devices: Vec<DeviceSpec>,
    pub mappings: Vec<Mapping>,
}

impl MappingConfig {
    pub fn from_file<P: AsRef<Path>>(path: P) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let toml_data = std::fs::read_to_string(path)
            .context(format!("reading toml from {}", path.display()))?;
        Self::from_toml(&toml_data).context(format!("parsing toml from {}", path.display()))
    }

    pub fn from_toml(toml_data: &str) -> anyhow::Result<Self> {
        let config_file: ConfigFile = toml::from_str(toml_data)?;
        let devices = config_file.devices()?;
        let mut mappings = vec![];
        for dual in config_file.dual_role {
            mappings.push(dual.into());
        }
        for remap in config_file.remap {
            mappings.push(remap.into());
        }

        let has_global_default_switch = config_file
            .mode_switch
            .iter()
            .any(|ms| ms.mode == "default");

        let all_keys = all_ev_keys();

        for (mode_name, section) in config_file.modes {
            let allowed = section.allowed_inputs();
            let is_exclusive = section.exclusive;
            mappings.extend(section.into_mappings(&mode_name));
            if is_exclusive {
                mappings.extend(exclusive_noops(&mode_name, &allowed, &all_keys));
            }
        }

        for ms in config_file.mode_switch {
            mappings.push(ms.into());
        }

        inject_emergency_default(&mut mappings, has_global_default_switch);

        Ok(Self { devices, mappings })
    }
}

// #[derive(Debug, Clone, Eq, PartialEq)]
// pub enum Mode {
//     Visual,
//     Normal,
//     Insert,
//     VisualLine,
// }

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum Mapping {
    DualRole {
        input: KeyCode,
        hold: Vec<KeyCode>,
        tap: Vec<KeyCode>,
        mode: Option<String>,
        // mode: Mode,
    },
    Remap {
        input: HashSet<KeyCode>,
        output: HashSet<KeyCode>,
        mode: Option<String>,
        // mode: Mode,
    },
    ModeSwitch {
        input: HashSet<KeyCode>,
        mode: String,
        scope: Option<String>,
    },
}

fn exclusive_noops(mode: &str, allowed: &HashSet<KeyCode>, all_keys: &[KeyCode]) -> Vec<Mapping> {
    let mut out = Vec::new();
    for &k in all_keys {
        if !allowed.contains(&k) {
            let mut input = HashSet::new();
            input.insert(k);
            out.push(Mapping::Remap {
                input,
                output: HashSet::new(),
                mode: Some(mode.to_string()),
            });
        }
    }
    out
}

fn inject_emergency_default(mappings: &mut Vec<Mapping>, has_global_default_switch: bool) {
    if has_global_default_switch {
        return;
    }

    mappings.push(Mapping::ModeSwitch {
        input: [KeyCode::KEY_LEFTCTRL, KeyCode::KEY_BACKSLASH]
            .iter()
            .cloned()
            .collect(),
        mode: "default".to_string(),
        scope: None,
    });

    // let somemodes = Mapping::ModeSwitch {
    //     input: (KeyCode::KEY_LEFTCTRL, KeyCode::KEY_BACKSLASH),
    //     mode: (),
    //     scope: (),
    // };
    //
    // let somemap = Mapping::Remap {
    //     input: [KEY_LEFTCTRL, KEY_BACKSLASH]
    //         .iter()
    //         .cloned()
    //         .collect(),
    //     output: [].iter().cloned().collect(),
    //     mode: Some("default".to_string()),
    // };

    // left C would do for now!
    // i'll add it back in future if i have to write a macro for manuall mapping
    //
    //
    // let mut right_ctrl_bs: HashSet<KeyCode> = HashSet::new();
    // right_ctrl_bs.insert(KeyCode::KEY_RIGHTCTRL);
    // right_ctrl_bs.insert(KeyCode::KEY_BACKSLASH);
    // mappings.push(Mapping::ModeSwitch {
    //     input: right_ctrl_bs,
    //     mode: "default".to_string(),
    //     scope: None,
    // });
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "String")]
struct KeyCodeWrapper {
    pub code: KeyCode,
}

impl From<KeyCodeWrapper> for KeyCode {
    fn from(val: KeyCodeWrapper) -> Self {
        val.code
    }
}

#[derive(Error, Debug)]
pub enum ConfigError {
    #[error("Invalid key `{0}`.  Use `evremap list-keys` to see possible keys.")]
    InvalidKey(String),
    #[error("Impossible: parsed KEY_XXX but not into an EV_KEY")]
    ImpossibleParseKey,
}

impl std::convert::TryFrom<String> for KeyCodeWrapper {
    type Error = ConfigError;

    fn try_from(s: String) -> Result<KeyCodeWrapper, Self::Error> {
        match EventCode::from_str(&EventType::EV_KEY, &s) {
            Some(code) => match code {
                EventCode::EV_KEY(code) => Ok(KeyCodeWrapper { code }),
                _ => Err(ConfigError::ImpossibleParseKey),
            },
            None => Err(ConfigError::InvalidKey(s)),
        }
    }
}

#[derive(Debug, Deserialize)]
struct DualRoleConfig {
    input: KeyCodeWrapper,
    hold: Vec<KeyCodeWrapper>,
    tap: Vec<KeyCodeWrapper>,
}

impl From<DualRoleConfig> for Mapping {
    fn from(val: DualRoleConfig) -> Self {
        Mapping::DualRole {
            input: val.input.into(),
            hold: val
                .hold
                .into_iter()
                .map(Into::into)
                .collect(),
            tap: val
                .tap
                .into_iter()
                .map(Into::into)
                .collect(),
            mode: None,
            // mode: Mode::Insert,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RemapConfig {
    input: Vec<KeyCodeWrapper>,
    output: Vec<KeyCodeWrapper>,
    #[serde(default)]
    mode: Option<String>,
}

impl From<RemapConfig> for Mapping {
    fn from(val: RemapConfig) -> Self {
        Mapping::Remap {
            input: val
                .input
                .into_iter()
                .map(Into::into)
                .collect(),
            output: val
                .output
                .into_iter()
                .map(Into::into)
                .collect(),
            // NOTE: If no mode is specified, treat it as the implicit "default" mode.
            mode: Some(
                val.mode
                    .unwrap_or_else(|| "default".to_string()),
            ),
            // mode: Mode::Insert,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ModeSwitchConfig {
    input: Vec<KeyCodeWrapper>,
    mode: String,
}

impl From<ModeSwitchConfig> for Mapping {
    fn from(val: ModeSwitchConfig) -> Self {
        Mapping::ModeSwitch {
            input: val
                .input
                .into_iter()
                .map(Into::into)
                .collect(),
            mode: val.mode,
            scope: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ModeSection {
    #[serde(default)]
    dual_role: Vec<DualRoleConfig>,
    #[serde(default)]
    remap: Vec<RemapConfig>,
    #[serde(default, rename = "switch")]
    switch_to: Vec<ModeSwitchConfig>,
    #[serde(default)]
    exclusive: bool,
}

impl ModeSection {
    fn allowed_inputs(&self) -> HashSet<KeyCode> {
        let mut allowed: HashSet<KeyCode> = HashSet::new();
        for dual in &self.dual_role {
            allowed.insert(dual.input.code);
        }
        for remap in &self.remap {
            for i in &remap.input {
                allowed.insert(i.code);
            }
        }
        for ms in &self.switch_to {
            for i in &ms.input {
                allowed.insert(i.code);
            }
        }
        allowed
    }

    fn into_mappings(self, mode: &str) -> Vec<Mapping> {
        let mut out = Vec::new();

        for dual in self.dual_role {
            out.push(Mapping::DualRole {
                input: dual.input.into(),
                hold: dual
                    .hold
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                tap: dual
                    .tap
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                mode: Some(mode.to_string()),
            });
        }

        for remap in self.remap {
            out.push(Mapping::Remap {
                input: remap
                    .input
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                output: remap
                    .output
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                mode: Some(mode.to_string()),
            });
        }

        for ms in self.switch_to {
            out.push(Mapping::ModeSwitch {
                input: ms
                    .input
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                mode: ms.mode,
                scope: Some(mode.to_string()),
            });
        }

        out
    }
}

#[derive(Debug, Deserialize)]
struct ConfigFile {
    // Legacy single-device form, kept for compatibility with existing configs.
    #[serde(default)]
    device_name: Option<String>,

    #[serde(default)]
    phys: Option<String>,

    #[serde(default)]
    devices: Vec<DeviceSpec>,

    #[serde(default)]
    dual_role: Vec<DualRoleConfig>,

    #[serde(default)]
    remap: Vec<RemapConfig>,

    #[serde(default)]
    mode_switch: Vec<ModeSwitchConfig>,

    #[serde(default)]
    modes: HashMap<String, ModeSection>,
}

impl ConfigFile {
    /// Collects the devices to remap from either the `[[devices]]` array or the
    /// legacy top-level `device_name`/`phys` pair, but not both at once.
    fn devices(&self) -> anyhow::Result<Vec<DeviceSpec>> {
        if !self.devices.is_empty() {
            if self.device_name.is_some() || self.phys.is_some() {
                bail!(
                    "the `[[devices]]` array cannot be combined with the top-level `device_name` \
                     and `phys` keys; move them into a `[[devices]]` entry"
                );
            }
            return Ok(self.devices.clone());
        }

        // A lone top-level `phys` is not a usable device on its own; it is left
        // out here and `device_name` then has to be supplied on the command line.
        match &self.device_name {
            Some(device_name) => {
                Ok(vec![DeviceSpec { device_name: device_name.clone(), phys: self.phys.clone() }])
            },
            None => Ok(vec![]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(device_name: &str, phys: Option<&str>) -> DeviceSpec {
        DeviceSpec { device_name: device_name.to_string(), phys: phys.map(str::to_string) }
    }

    #[test]
    fn legacy_single_device_still_works() {
        let config = MappingConfig::from_toml(
            "device_name = \"AT Translated Set 2 keyboard\"\nphys = \"isa0060/serio0/input0\"\n",
        )
        .expect("parse ok");

        assert_eq!(config.devices, vec![spec(
            "AT Translated Set 2 keyboard",
            Some("isa0060/serio0/input0")
        )]);
    }

    #[test]
    fn legacy_device_without_phys() {
        let config = MappingConfig::from_toml("device_name = \"Usb KeyBoard Usb KeyBoard\"\n")
            .expect("parse ok");

        assert_eq!(config.devices, vec![spec("Usb KeyBoard Usb KeyBoard", None)]);
    }

    #[test]
    fn no_device_configured_is_allowed() {
        // The device may be selected on the command line instead.
        let config = MappingConfig::from_toml("").expect("parse ok");
        assert!(config.devices.is_empty());
    }

    #[test]
    fn devices_array_keeps_order_and_phys() {
        let config = MappingConfig::from_toml(
            r#"
[[devices]]
device_name = "RAPOO Rapoo 2.4G Wireless Device"
phys = "usb-0000:00:14.0-1/input0"

[[devices]]
device_name = "AT Translated Set 2 keyboard"

[[devices]]
device_name = "RAPOO Rapoo 2.4G Wireless Device"
phys = "usb-0000:00:14.0-2/input0"
"#,
        )
        .expect("parse ok");

        assert_eq!(config.devices, vec![
            spec("RAPOO Rapoo 2.4G Wireless Device", Some("usb-0000:00:14.0-1/input0")),
            spec("AT Translated Set 2 keyboard", None),
            spec("RAPOO Rapoo 2.4G Wireless Device", Some("usb-0000:00:14.0-2/input0")),
        ]);
    }

    #[test]
    fn devices_array_does_not_disturb_mappings() {
        let config = MappingConfig::from_toml(
            r#"
[[devices]]
device_name = "RAPOO Rapoo 2.4G Wireless Device"
phys = "usb-0000:00:14.0-1/input0"

[[modes.default.remap]]
input = ["KEY_CAPSLOCK"]
output = ["KEY_ESC"]
"#,
        )
        .expect("parse ok");

        let remaps = config
            .mappings
            .iter()
            .filter(|m| {
                matches!(m, Mapping::Remap { input, .. } if input.contains(&KeyCode::KEY_CAPSLOCK))
            })
            .count();
        assert_eq!(remaps, 1);
    }

    #[test]
    fn legacy_keys_and_devices_array_cannot_be_mixed() {
        let err =
            MappingConfig::from_toml("device_name = \"a\"\n\n[[devices]]\ndevice_name = \"b\"\n")
                .expect_err("mixing should fail");
        assert!(err.to_string().contains("[[devices]]"), "{err}");

        let err = MappingConfig::from_toml("phys = \"p\"\n\n[[devices]]\ndevice_name = \"b\"\n")
            .expect_err("mixing should fail");
        assert!(err.to_string().contains("[[devices]]"), "{err}");
    }

    #[test]
    fn devices_entry_requires_a_name() {
        let err = MappingConfig::from_toml("[[devices]]\nphys = \"usb-0000:00:14.0-1/input0\"\n")
            .expect_err("entry without device_name should fail");
        assert!(err.to_string().contains("device_name"), "{err}");
    }
}
