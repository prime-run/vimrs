use crate::mapping::*;
use anyhow::*;
use evdev_rs::{Device, DeviceWrapper, GrabMode, InputEvent, ReadFlag, TimeVal, UInputDevice};
use std::collections::{HashMap, HashSet};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::Duration;

#[derive(Clone, Copy, Debug)]
enum KeyEventType {
    Release,
    Press,
    Repeat,
    Unknown(i32),
}

impl KeyEventType {
    fn from_value(value: i32) -> Self {
        match value {
            0 => KeyEventType::Release,
            1 => KeyEventType::Press,
            2 => KeyEventType::Repeat,
            _ => KeyEventType::Unknown(value),
        }
    }

    fn value(&self) -> i32 {
        match self {
            Self::Release => 0,
            Self::Press => 1,
            Self::Repeat => 2,
            Self::Unknown(n) => *n,
        }
    }
}

fn timeval_diff(newer: &TimeVal, older: &TimeVal) -> Duration {
    const MICROS_PER_SECOND: libc::time_t = 1000000;
    let secs = newer.tv_sec - older.tv_sec;
    let usecs = newer.tv_usec - older.tv_usec;

    let (secs, usecs) =
        if usecs < 0 { (secs - 1, usecs + MICROS_PER_SECOND) } else { (secs, usecs) };

    Duration::from_micros(((secs * MICROS_PER_SECOND) + usecs) as u64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveKind {
    Remap,
    ModeSwitch,
    DualRole,
}

#[derive(Debug, Clone)]
struct ActiveRemap {
    inputs: HashSet<KeyCode>,
    outputs: HashSet<KeyCode>,
    outputs_vec: Vec<KeyCode>,
    kind: ActiveKind,
    mode: Option<String>,
}

struct RemapEngine {
    input_state: HashMap<KeyCode, TimeVal>,
    mappings: Vec<Mapping>,
    tapping: Option<KeyCode>,
    output_keys: HashSet<KeyCode>,
    suppressed_until_released: HashSet<KeyCode>,
    active_remaps: Vec<ActiveRemap>,
    active_mode: Option<String>,
}

impl RemapEngine {
    fn new(mappings: Vec<Mapping>) -> Self {
        Self {
            input_state: HashMap::new(),
            output_keys: HashSet::new(),
            tapping: None,
            suppressed_until_released: HashSet::new(),
            active_remaps: Vec::new(),
            active_mode: Some("default".to_string()),
            mappings,
        }
    }

    fn compute_keys(&self) -> HashSet<KeyCode> {
        let mut keys: HashSet<KeyCode> = self
            .input_state
            .keys()
            .cloned()
            .collect();
        for s in &self.suppressed_until_released {
            keys.remove(s);
        }

        for map in &self.mappings {
            if let Mapping::DualRole { input, hold, mode, .. } = map {
                let mode_ok = match (mode.as_ref(), self.active_mode.as_ref()) {
                    (None, _) => true,
                    (Some(_m), None) => false,
                    (Some(m), Some(active)) => m == active,
                };
                if mode_ok && keys.contains(input) {
                    keys.remove(input);
                    for h in hold {
                        keys.insert(*h);
                    }
                }
            }
        }

        for ar in &self.active_remaps {
            if ar.kind == ActiveKind::Remap {
                let mode_ok = match (ar.mode.as_ref(), self.active_mode.as_ref()) {
                    (None, _) => true,
                    (Some(_m), None) => false,
                    (Some(m), Some(active)) => m == active,
                };
                if mode_ok {
                    for i in &ar.inputs {
                        keys.remove(i);
                    }
                    for o in &ar.outputs {
                        keys.insert(*o);
                    }
                }
            }
        }

        keys
    }

    fn lookup_dual_role_index(&self, code: KeyCode) -> Option<usize> {
        for (idx, map) in self.mappings.iter().enumerate() {
            if let Mapping::DualRole { input, mode, .. } = map {
                let mode_ok = match (mode.as_ref(), self.active_mode.as_ref()) {
                    (None, _) => true,
                    (Some(_m), None) => false,
                    (Some(m), Some(active)) => m == active,
                };
                if mode_ok && *input == code {
                    return Some(idx);
                }
            }
        }
        None
    }

    fn lookup_mapping_index(&self, code: KeyCode) -> Option<usize> {
        let mut best_idx: Option<usize> = None;
        let mut best_len: usize = 0;
        let mut best_pri: u8 = 0;
        for (idx, map) in self.mappings.iter().enumerate() {
            match map {
                Mapping::DualRole { input, mode, .. } => {
                    let mode_ok = match (mode.as_ref(), self.active_mode.as_ref()) {
                        (None, _) => true,
                        (Some(_m), None) => false,
                        (Some(m), Some(active)) => m == active,
                    };
                    if mode_ok && *input == code {
                        return Some(idx);
                    }
                },
                Mapping::Remap { input, mode, .. } => {
                    let mut code_matched = false;
                    let mut all_matched = true;
                    for i in input {
                        if *i == code {
                            code_matched = true;
                        } else if !self.input_state.contains_key(i) {
                            all_matched = false;
                            break;
                        }
                    }
                    let mode_ok = match (mode.as_ref(), self.active_mode.as_ref()) {
                        (None, _) => true,
                        (Some(_m), None) => false,
                        (Some(m), Some(active)) => m == active,
                    };
                    if code_matched && all_matched && mode_ok {
                        let cand_len = input.len();
                        let cand_pri = 0u8;
                        if best_idx.is_none()
                            || cand_len > best_len
                            || (cand_len == best_len && cand_pri > best_pri)
                        {
                            best_idx = Some(idx);
                            best_len = cand_len;
                            best_pri = cand_pri;
                        }
                    }
                },
                Mapping::ModeSwitch { input, scope, .. } => {
                    let mut code_matched = false;
                    let mut all_matched = true;
                    for i in input {
                        if *i == code {
                            code_matched = true;
                        } else if !self.input_state.contains_key(i) {
                            all_matched = false;
                            break;
                        }
                    }
                    let scope_ok = match (scope.as_ref(), self.active_mode.as_ref()) {
                        (None, _) => true,
                        (Some(_s), None) => false,
                        (Some(s), Some(active)) => s == active,
                    };
                    if scope_ok && code_matched && all_matched {
                        let cand_len = input.len();
                        let cand_pri = 1u8;
                        if best_idx.is_none()
                            || cand_len > best_len
                            || (cand_len == best_len && cand_pri > best_pri)
                        {
                            best_idx = Some(idx);
                            best_len = cand_len;
                            best_pri = cand_pri;
                        }
                    }
                },
            }
        }
        best_idx
    }

    fn cancel_pending_tap(&mut self) {
        self.tapping.take();
    }

    fn prune_suppressed_keys(&mut self) {
        self.suppressed_until_released
            .retain(|k| self.input_state.contains_key(k));
    }
}

pub struct InputMapper {
    input: Device,
    remapper: Remapper,
}

/// Destination for the events synthesized by [`Remapper`].
///
/// Production code writes to the virtual uinput device; tests record the events instead so the
/// remapping logic can be exercised without any input device.
pub trait EventSink {
    fn write_event(&mut self, event: &InputEvent) -> io::Result<()>;
}

impl EventSink for UInputDevice {
    fn write_event(&mut self, event: &InputEvent) -> io::Result<()> {
        UInputDevice::write_event(self, event)
    }
}

#[cfg(test)]
impl EventSink for Vec<InputEvent> {
    fn write_event(&mut self, event: &InputEvent) -> io::Result<()> {
        self.push(event.clone());
        std::io::Result::Ok(())
    }
}

/// Applies the mappings to key events and emits the resulting changes to `S`.
pub struct Remapper<S: EventSink = UInputDevice> {
    output: S,
    state: RemapEngine,
}

fn enable_key_code(input: &mut Device, key: KeyCode) -> Result<()> {
    input
        .enable(EventCode::EV_KEY(key))
        .context(format!("enable key {key:?}"))?;
    Ok(())
}

/// Size of the kernel's per-device key state bitmap: `KEY_MAX` bits.
const KEY_STATE_BYTES: usize = (KeyCode::KEY_MAX as usize) / 8 + 1;

/// `EVIOCGKEY(len)`, i.e. `_IOC(READ, 'E', 0x18, len)` in the generic Linux ioctl layout.
const fn eviocgkey(len: usize) -> libc::Ioctl {
    const IOC_READ: u32 = 2;
    const EVIOCGTYPE: u32 = 0x45;
    const EVIOCGKEY_NR: u32 = 0x18;
    ((IOC_READ << 30) | ((len as u32) << 16) | (EVIOCGTYPE << 8) | EVIOCGKEY_NR) as libc::Ioctl
}

/// Reads the keys that are currently held down on `input`, straight from the kernel's own
/// key state for the device.
fn read_held_keys(input: &Device) -> Result<Vec<KeyCode>> {
    let mut bits = [0u8; KEY_STATE_BYTES];
    // SAFETY: EVIOCGKEY only ever writes up to KEY_STATE_BYTES into the buffer we pass in.
    let rc =
        unsafe { libc::ioctl(input.as_raw_fd(), eviocgkey(KEY_STATE_BYTES), bits.as_mut_ptr()) };
    if rc < 0 {
        return Err(io::Error::last_os_error()).context("EVIOCGKEY failed");
    }
    Ok(held_keys_from_bits(&bits))
}

fn held_keys_from_bits(bits: &[u8]) -> Vec<KeyCode> {
    (0..bits.len() * 8)
        .filter(|&i| bits[i / 8] & (1 << (i % 8)) != 0)
        .filter_map(|i| evdev_rs::enums::int_to_ev_key(i as u32))
        .filter(|key| *key != KeyCode::KEY_RESERVED)
        .collect()
}

/// Reads and discards every event already queued on `input`.
///
/// The file descriptor is blocking, so `next_event` must only be called after
/// `has_event_pending` confirmed that there is something to read.
fn drain_pending_events(input: &Device) -> Result<usize> {
    let mut drained = 0;
    while input.has_event_pending() {
        let (_status, _event) = input.next_event(ReadFlag::NORMAL | ReadFlag::BLOCKING)?;
        drained += 1;
    }
    Ok(drained)
}

/// Operations needed to wait until a physical device can safely be grabbed.
trait StartupInput {
    fn held_keys(&mut self) -> Result<Vec<KeyCode>>;
    fn wait_for_activity(&mut self) -> Result<()>;
    fn discard_pending_events(&mut self) -> Result<()>;
    fn grab_exclusive(&mut self) -> Result<()>;
    fn ungrab_exclusive(&mut self) -> Result<()>;
}

impl StartupInput for Device {
    fn held_keys(&mut self) -> Result<Vec<KeyCode>> {
        read_held_keys(self)
    }

    fn wait_for_activity(&mut self) -> Result<()> {
        // While the device is not grabbed every event is also delivered to the rest of the
        // system, so we only use the event as a wake-up to look at the key state again.
        self.next_event(ReadFlag::NORMAL | ReadFlag::BLOCKING)?;
        Ok(())
    }

    fn discard_pending_events(&mut self) -> Result<()> {
        drain_pending_events(self)?;
        Ok(())
    }

    fn grab_exclusive(&mut self) -> Result<()> {
        self.grab(GrabMode::Grab)?;
        Ok(())
    }

    fn ungrab_exclusive(&mut self) -> Result<()> {
        self.grab(GrabMode::Ungrab)?;
        Ok(())
    }
}

/// Waits until no key is physically held before grabbing the device.
///
/// Grabbing while a key is down leaves that key stuck in the rest of the system: the
/// compositor saw the press before evremap started and never sees the matching release from
/// the physical device, while a synthetic release from our virtual device cannot clear the
/// physical device's state (for example Hyprland merges key state across keyboards and keeps
/// a key held as long as the physical keyboard still reports it down).
///
/// While keys are held the device stays ungrabbed, so those keys keep working normally and
/// their releases reach the compositor. `EVIOCGKEY` tells us when everything is up; events
/// that were already delivered to the system are then discarded, the device is grabbed, and
/// the key state is checked once more to close the race with a key pressed during the grab.
fn grab_when_keys_released(input: &mut impl StartupInput) -> Result<()> {
    let mut announced: Vec<KeyCode> = Vec::new();

    loop {
        let held = match input.held_keys() {
            std::result::Result::Ok(held) => held,
            Err(err) => {
                log::warn!(
                    "Could not read the key state of the input device: {err:#}. Cannot tell \
                     whether keys are held at startup; grabbing the device now."
                );
                input.discard_pending_events()?;
                input.grab_exclusive()?;
                return Ok(());
            },
        };

        if !held.is_empty() {
            if held != announced {
                log::info!(
                    "Waiting for {} key(s) to be released before taking over the device: {held:?}",
                    held.len()
                );
                announced = held;
            }
            input.wait_for_activity()?;
            continue;
        }

        if !announced.is_empty() {
            log::info!("All held keys released, taking over the device");
            announced.clear();
        }

        // Events queued so far were already delivered to the system while we were not
        // grabbing; replaying them would duplicate input.
        input.discard_pending_events()?;
        input.grab_exclusive()?;

        // A key could have gone down between the check and the grab. If so, give the device
        // back so the release still reaches the rest of the system, and wait again.
        match input.held_keys() {
            std::result::Result::Ok(held) if !held.is_empty() => {
                log::debug!("Key(s) went down while grabbing: {held:?}; releasing grab to wait");
                input.ungrab_exclusive()?;
                continue;
            },
            Err(err) => {
                log::warn!("Could not verify the key state after grabbing: {err:#}. Continuing.");
            },
            std::result::Result::Ok(_) => {},
        }

        // Discard events queued between the idle check and the grab; the rest of the system
        // already received them while the device was still ungrabbed.
        input.discard_pending_events()?;
        return Ok(());
    }
}

impl InputMapper {
    pub fn create_mapper<P: AsRef<Path>>(path: P, mappings: Vec<Mapping>) -> Result<Self> {
        let path = path.as_ref();
        let f = std::fs::File::open(path).context(format!("opening {}", path.display()))?;
        let mut input = Device::new_from_file(f)
            .with_context(|| format!("failed to create new Device from file {}", path.display()))?;

        input.set_name(&format!("evremap Virtual input for {}", path.display()));

        for map in &mappings {
            match map {
                Mapping::DualRole { tap, hold, .. } => {
                    for t in tap {
                        enable_key_code(&mut input, *t)?;
                    }
                    for h in hold {
                        enable_key_code(&mut input, *h)?;
                    }
                },
                Mapping::Remap { output, .. } => {
                    for o in output {
                        enable_key_code(&mut input, *o)?;
                    }
                },
                Mapping::ModeSwitch { .. } => {},
            }
        }

        // Do not grab while keys are held: the compositor saw their press before evremap
        // started and would never see the release from the grabbed device. Keep passing them
        // through until they are released, then take the device over.
        grab_when_keys_released(&mut input)
            .with_context(|| format!("preparing to grab {}", path.display()))?;

        let output = UInputDevice::create_from_device(&input)
            .context(format!("creating UInputDevice from {}", path.display()))?;

        let remapper = Remapper::new(output, mappings);
        Ok(Self { input, remapper })
    }

    pub fn run_mapper(&mut self) -> Result<()> {
        log::info!("Going into read loop");
        loop {
            let (status, event) = self
                .input
                .next_event(ReadFlag::NORMAL | ReadFlag::BLOCKING)?;
            match status {
                evdev_rs::ReadStatus::Success => {
                    if let EventCode::EV_KEY(ref key) = event.event_code {
                        log::trace!("IN {event:?}");
                        self.remapper
                            .update_with_event(&event, *key)?;
                    } else {
                        log::trace!("PASSTHRU {event:?}");
                        self.remapper
                            .output
                            .write_event(&event)?;
                    }
                },
                evdev_rs::ReadStatus::Sync => bail!("ReadStatus::Sync!"),
            }
        }
    }
}

impl<S: EventSink> Remapper<S> {
    fn new(output: S, mappings: Vec<Mapping>) -> Self {
        Self { output, state: RemapEngine::new(mappings) }
    }

    fn compute_and_apply_keys(&mut self, time: &TimeVal) -> Result<()> {
        let desired_keys = self.state.compute_keys();
        let mut to_release: Vec<KeyCode> = self
            .state
            .output_keys
            .difference(&desired_keys)
            .cloned()
            .collect();

        let mut to_press: Vec<KeyCode> = desired_keys
            .difference(&self.state.output_keys)
            .cloned()
            .collect();

        if !to_release.is_empty() {
            to_release.sort_by_key(|k| is_modifier(*k));
            self.emit_keys(&to_release, time, KeyEventType::Release)?;
        }
        if !to_press.is_empty() {
            to_press.sort_by_key(|k| !is_modifier(*k));
            self.emit_keys(&to_press, time, KeyEventType::Press)?;
        }
        Ok(())
    }

    fn emit_repeat_for_active_remap(&mut self, code: KeyCode, time: &TimeVal) -> Result<bool> {
        let mut dual_idx: Option<usize> = None;
        let mut best_remap_idx: Option<usize> = None;
        let mut best_len: usize = 0;
        for (idx, ar) in self
            .state
            .active_remaps
            .iter()
            .enumerate()
        {
            if matches!(ar.kind, ActiveKind::ModeSwitch) {
                continue;
            }
            let mode_ok = match (ar.mode.as_ref(), self.state.active_mode.as_ref()) {
                (None, _) => true,
                (Some(_m), None) => false,
                (Some(m), Some(active)) => m == active,
            };
            if mode_ok && ar.inputs.contains(&code) {
                match ar.kind {
                    ActiveKind::DualRole => {
                        dual_idx = Some(idx);
                        break;
                    },
                    ActiveKind::Remap => {
                        let cand_len = ar.inputs.len();
                        if best_remap_idx.is_none() || cand_len > best_len {
                            best_remap_idx = Some(idx);
                            best_len = cand_len;
                        }
                    },
                    ActiveKind::ModeSwitch => {},
                }
            }
        }
        if let Some(idx) = dual_idx.or(best_remap_idx) {
            let len = self.state.active_remaps[idx]
                .outputs_vec
                .len();
            for i in 0..len {
                let k = self.state.active_remaps[idx].outputs_vec[i];
                let event = make_event(k, time, KeyEventType::Repeat);
                self.write_event(&event)?;
            }
            self.generate_sync_event(time)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn update_with_event(&mut self, event: &InputEvent, code: KeyCode) -> Result<()> {
        let event_type = KeyEventType::from_value(event.value);
        match event_type {
            KeyEventType::Release => {
                let pressed_at = match self.state.input_state.remove(&code) {
                    None => {
                        self.write_event_and_sync(event)?;
                        return Ok(());
                    },
                    Some(p) => p,
                };

                self.state.prune_suppressed_keys();

                let mut ended_inputs: Vec<HashSet<KeyCode>> = vec![];
                for ar in &self.state.active_remaps {
                    if ar.inputs.contains(&code) {
                        ended_inputs.push(ar.inputs.clone());
                    }
                }
                if !ended_inputs.is_empty() {
                    self.state
                        .active_remaps
                        .retain(|ar| !ar.inputs.contains(&code));
                    for inputs in ended_inputs {
                        for k in inputs {
                            if k != code
                                && self.state.input_state.contains_key(&k)
                                && !is_modifier(k)
                            {
                                self.state
                                    .suppressed_until_released
                                    .insert(k);
                            }
                        }
                    }
                }

                self.compute_and_apply_keys(&event.time)?;

                let mut tap_keys: Option<Vec<KeyCode>> = None;
                if let Some(idx) = self.state.lookup_dual_role_index(code)
                    && let Mapping::DualRole { tap, .. } = &self.state.mappings[idx]
                {
                    tap_keys = Some(tap.clone());
                }
                if let Some(tap_vec) = tap_keys
                    && let Some(tapping) = self.state.tapping.take()
                    && tapping == code
                    && timeval_diff(&event.time, &pressed_at) <= Duration::from_millis(200)
                {
                    self.emit_keys(&tap_vec, &event.time, KeyEventType::Press)?;
                    self.emit_keys(&tap_vec, &event.time, KeyEventType::Release)?;
                }
            },

            KeyEventType::Press => {
                self.state
                    .input_state
                    .insert(code, event.time);
                self.state.prune_suppressed_keys();

                match self.state.lookup_mapping_index(code) {
                    Some(idx) => match &self.state.mappings[idx] {
                        Mapping::DualRole { .. } => {
                            let (inputs_set, outputs_set, outputs_vec, mode_clone) = {
                                if let Mapping::DualRole { hold, mode, .. } =
                                    &self.state.mappings[idx]
                                {
                                    let mut s: HashSet<KeyCode> = HashSet::new();
                                    s.insert(code);
                                    let vec = hold.clone();
                                    let set: HashSet<KeyCode> = hold.iter().cloned().collect();
                                    (s, set, vec, mode.clone())
                                } else {
                                    unreachable!()
                                }
                            };

                            if !self
                                .state
                                .active_remaps
                                .iter()
                                .any(|ar| ar.inputs == inputs_set)
                            {
                                self.state
                                    .active_remaps
                                    .push(ActiveRemap {
                                        inputs: inputs_set,
                                        outputs: outputs_set,
                                        outputs_vec,
                                        kind: ActiveKind::DualRole,
                                        mode: mode_clone,
                                    });
                            }

                            self.compute_and_apply_keys(&event.time)?;
                            self.state.tapping.replace(code);
                        },
                        Mapping::Remap { .. } => {
                            let (input_set, output_set, output_vec, mode_clone) = {
                                if let Mapping::Remap { input, output, mode, .. } =
                                    &self.state.mappings[idx]
                                {
                                    (
                                        input.clone(),
                                        output.clone(),
                                        output
                                            .iter()
                                            .cloned()
                                            .collect::<Vec<KeyCode>>(),
                                        mode.clone(),
                                    )
                                } else {
                                    unreachable!()
                                }
                            };

                            if !self
                                .state
                                .active_remaps
                                .iter()
                                .any(|ar| ar.inputs == input_set)
                            {
                                self.state
                                    .active_remaps
                                    .push(ActiveRemap {
                                        inputs: input_set,
                                        outputs: output_set,
                                        outputs_vec: output_vec,
                                        kind: ActiveKind::Remap,
                                        mode: mode_clone,
                                    });
                            }
                            self.compute_and_apply_keys(&event.time)?;
                            self.state.tapping.replace(code);
                        },
                        Mapping::ModeSwitch { .. } => {
                            let (inputs_vec, inputs_set, mode_new) = {
                                if let Mapping::ModeSwitch { input, mode, .. } =
                                    &self.state.mappings[idx]
                                {
                                    let s: HashSet<KeyCode> = input.clone();
                                    let v: Vec<KeyCode> = s.iter().cloned().collect();
                                    (v, s, mode.clone())
                                } else {
                                    unreachable!()
                                }
                            };

                            for k in &inputs_vec {
                                self.state
                                    .suppressed_until_released
                                    .insert(*k);
                            }

                            self.state.active_mode = Some(mode_new);

                            if !self
                                .state
                                .active_remaps
                                .iter()
                                .any(|ar| ar.inputs == inputs_set)
                            {
                                self.state
                                    .active_remaps
                                    .push(ActiveRemap {
                                        inputs: inputs_set,
                                        outputs: HashSet::new(),
                                        outputs_vec: Vec::new(),
                                        kind: ActiveKind::ModeSwitch,
                                        mode: None,
                                    });
                            }

                            self.compute_and_apply_keys(&event.time)?;
                            self.state.cancel_pending_tap();
                        },
                    },
                    None => {
                        self.state.cancel_pending_tap();
                        self.compute_and_apply_keys(&event.time)?;
                    },
                }
            },
            KeyEventType::Repeat => {
                if self.emit_repeat_for_active_remap(code, &event.time)? {
                } else {
                    match self.state.lookup_mapping_index(code) {
                        Some(idx) => {
                            let mut to_emit: Option<Vec<KeyCode>> = None;
                            match &self.state.mappings[idx] {
                                Mapping::DualRole { hold, .. } => {
                                    to_emit = Some(hold.clone());
                                },
                                Mapping::Remap { output, .. } => {
                                    to_emit = Some(output.iter().cloned().collect());
                                },
                                Mapping::ModeSwitch { .. } => {},
                            }
                            if let Some(vec) = to_emit {
                                self.emit_keys(&vec, &event.time, KeyEventType::Repeat)?;
                            }
                        },
                        None => {
                            if self
                                .state
                                .suppressed_until_released
                                .contains(&code)
                            {
                            } else {
                                self.state.cancel_pending_tap();
                                self.write_event_and_sync(event)?;
                            }
                        },
                    }
                }
            },
            KeyEventType::Unknown(_) => {
                self.write_event_and_sync(event)?;
            },
        }

        Ok(())
    }

    fn emit_keys(
        &mut self,
        key: &[KeyCode],
        time: &TimeVal,
        event_type: KeyEventType,
    ) -> Result<()> {
        for k in key {
            let event = make_event(*k, time, event_type);
            self.write_event(&event)?;
        }
        self.generate_sync_event(time)?;
        Ok(())
    }

    fn write_event_and_sync(&mut self, event: &InputEvent) -> Result<()> {
        self.write_event(event)?;
        self.generate_sync_event(&event.time)?;
        Ok(())
    }

    fn write_event(&mut self, event: &InputEvent) -> Result<()> {
        log::trace!("OUT: {event:?}");
        self.output.write_event(event)?;
        if let EventCode::EV_KEY(ref key) = event.event_code {
            let event_type = KeyEventType::from_value(event.value);
            match event_type {
                KeyEventType::Press | KeyEventType::Repeat => {
                    self.state.output_keys.insert(*key);
                },
                KeyEventType::Release => {
                    self.state.output_keys.remove(key);
                },
                _ => {},
            }
        }
        Ok(())
    }

    fn generate_sync_event(&mut self, time: &TimeVal) -> Result<()> {
        self.output
            .write_event(&InputEvent::new(
                time,
                &EventCode::EV_SYN(evdev_rs::enums::EV_SYN::SYN_REPORT),
                0,
            ))?;
        Ok(())
    }
}

fn make_event(key: KeyCode, time: &TimeVal, event_type: KeyEventType) -> InputEvent {
    InputEvent::new(time, &EventCode::EV_KEY(key), event_type.value())
}

#[inline(always)]
fn is_modifier(key: KeyCode) -> bool {
    matches!(
        key,
        KeyCode::KEY_FN
            | KeyCode::KEY_LEFTALT
            | KeyCode::KEY_RIGHTALT
            | KeyCode::KEY_LEFTMETA
            | KeyCode::KEY_RIGHTMETA
            | KeyCode::KEY_LEFTCTRL
            | KeyCode::KEY_RIGHTCTRL
            | KeyCode::KEY_LEFTSHIFT
            | KeyCode::KEY_RIGHTSHIFT
    )
}

#[cfg(test)]
mod tests {
    extern crate test;
    use super::*;
    use evdev_rs::enums::EV_KEY::*;
    use std::collections::{HashSet, VecDeque};

    // TODO: load from config file!
    // its getting too messy
    #[test]
    fn basic_remap() {
        let mappings = vec![Mapping::Remap {
            input: [KEY_A].iter().cloned().collect(),
            output: [KEY_X].iter().cloned().collect(),
            mode: None,
        }];
        let mut s = RemapEngine::new(mappings);
        s.input_state
            .insert(KEY_A, TimeVal::new(0, 0));
        s.active_remaps.push(ActiveRemap {
            inputs: [KEY_A].iter().cloned().collect(),
            outputs: [KEY_X].iter().cloned().collect(),
            outputs_vec: vec![KEY_X],
            kind: ActiveKind::Remap,
            mode: None,
        });

        let keys = s.compute_keys();
        let mut expected = HashSet::new();
        expected.insert(KEY_X);

        assert_eq!(keys, expected);
    }

    #[test]
    fn test_remap_edge() {
        let mappings = vec![
            Mapping::Remap {
                input: [KEY_LEFTALT, KEY_F]
                    .iter()
                    .cloned()
                    .collect(),
                output: [KEY_MINUS].iter().cloned().collect(),
                mode: Some("default".to_string()),
            },
            Mapping::Remap {
                input: [KEY_LEFTALT, KEY_LEFTBRACE]
                    .iter()
                    .cloned()
                    .collect(),
                output: [KEY_LEFTSHIFT, KEY_9]
                    .iter()
                    .cloned()
                    .collect(),
                mode: Some("default".to_string()),
            },
        ];

        let mut s = RemapEngine::new(mappings);

        s.input_state
            .insert(KEY_LEFTALT, TimeVal::new(0, 0));

        s.input_state
            .insert(KEY_F, TimeVal::new(0, 1));
        s.active_remaps.push(ActiveRemap {
            inputs: [KEY_LEFTALT, KEY_F]
                .iter()
                .cloned()
                .collect(),
            outputs: [KEY_MINUS].iter().cloned().collect(),
            outputs_vec: vec![KEY_MINUS],
            kind: ActiveKind::Remap,
            mode: Some("default".to_string()),
        });

        let keys_after_f = s.compute_keys();
        let mut expected_after_f = HashSet::new();
        expected_after_f.insert(KEY_MINUS);
        println!("after_f out={:?} exp={:?}", keys_after_f, expected_after_f);
        assert_eq!(keys_after_f, expected_after_f);

        s.input_state
            .insert(KEY_LEFTBRACE, TimeVal::new(0, 2));
        s.active_remaps.push(ActiveRemap {
            inputs: [KEY_LEFTALT, KEY_LEFTBRACE]
                .iter()
                .cloned()
                .collect(),
            outputs: [KEY_LEFTSHIFT, KEY_9]
                .iter()
                .cloned()
                .collect(),
            outputs_vec: vec![KEY_LEFTSHIFT, KEY_9],
            kind: ActiveKind::Remap,
            mode: Some("default".to_string()),
        });

        let keys_after_leftbrace = s.compute_keys();
        let mut expected_after_leftbrace = HashSet::new();
        expected_after_leftbrace.insert(KEY_MINUS);
        expected_after_leftbrace.insert(KEY_LEFTSHIFT);
        expected_after_leftbrace.insert(KEY_9);
        assert_eq!(keys_after_leftbrace, expected_after_leftbrace);
    }

    #[test]
    fn test_modifier() {
        let mut keys: Vec<KeyCode> = vec![
            KEY_A,
            KEY_LEFTSHIFT,
            KEY_B,
            KEY_RIGHTCTRL,
            KEY_C,
            KEY_LEFTALT,
        ];

        keys.sort_by_key(|k| !is_modifier(*k));
        assert!(
            keys[0..3]
                .iter()
                .all(|k| is_modifier(*k))
        );
        assert!(
            keys[3..6]
                .iter()
                .all(|k| !is_modifier(*k))
        );

        keys.sort_by_key(|k| is_modifier(*k));
        assert!(
            keys[0..3]
                .iter()
                .all(|k| !is_modifier(*k))
        );
        assert!(
            keys[3..6]
                .iter()
                .all(|k| is_modifier(*k))
        );
    }

    #[bench]
    fn bench_modifier_sorting(b: &mut test::Bencher) {
        let keys: Vec<KeyCode> = (0..100)
            .map(|i| {
                if i % 5 == 0 {
                    KEY_LEFTSHIFT
                } else if i % 3 == 0 {
                    KEY_RIGHTCTRL
                } else {
                    evdev_rs::enums::int_to_ev_key(i).unwrap_or(KEY_A)
                }
            })
            .collect();

        b.iter(|| {
            let mut work_keys = keys.clone();
            work_keys.sort_by_key(|k| !is_modifier(*k));
            test::black_box(work_keys);
        });
    }

    #[test]
    fn noop_remap_suppresses_key() {
        let mappings = vec![Mapping::Remap {
            input: [KEY_A].iter().cloned().collect(),
            output: [].iter().cloned().collect(),
            mode: Some("gaming".to_string()),
        }];

        let mut s = RemapEngine::new(mappings);
        s.active_mode = Some("gaming".to_string());

        s.input_state.insert(KEY_A, TimeVal::new(0, 0));
        s.active_remaps.push(ActiveRemap {
            inputs: [KEY_A].iter().cloned().collect(),
            outputs: [].iter().cloned().collect(),
            outputs_vec: vec![],
            kind: ActiveKind::Remap,
            mode: Some("gaming".to_string()),
        });

        let keys = s.compute_keys();
        assert!(keys.is_empty(), "no-op remap should suppress KEY_A");
    }

    // --- startup with keys already held ---

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum HardwareEvent {
        Release(KeyCode),
    }

    /// A fake physical keyboard plus the compositor that is reading it.
    ///
    /// The compositor only receives hardware events while the device is not grabbed, so a key
    /// that is down when evremap grabs it stays down there forever (the same way Hyprland keeps
    /// merging the physical keyboard's stuck state even after a release from the virtual one).
    struct FakeStartupInput {
        held: Vec<KeyCode>,
        compositor_down: HashSet<KeyCode>,
        pending: VecDeque<HardwareEvent>,
        grabbed: bool,
        press_on_first_grab: Option<KeyCode>,
        grab_count: usize,
        actions: Vec<&'static str>,
    }

    impl FakeStartupInput {
        fn new(held: &[KeyCode], pending: Vec<HardwareEvent>) -> Self {
            Self {
                held: held.to_vec(),
                compositor_down: held.iter().copied().collect(),
                pending: pending.into(),
                grabbed: false,
                press_on_first_grab: None,
                grab_count: 0,
                actions: Vec::new(),
            }
        }
    }

    impl StartupInput for FakeStartupInput {
        fn held_keys(&mut self) -> Result<Vec<KeyCode>> {
            self.actions.push("held");
            Ok(self.held.clone())
        }

        fn wait_for_activity(&mut self) -> Result<()> {
            self.actions.push("wait");
            let event = self
                .pending
                .pop_front()
                .ok_or_else(|| anyhow!("no hardware event queued"))?;
            match event {
                HardwareEvent::Release(key) => {
                    self.held.retain(|k| *k != key);
                    if !self.grabbed {
                        self.compositor_down.remove(&key);
                    }
                },
            }
            Ok(())
        }

        fn discard_pending_events(&mut self) -> Result<()> {
            self.actions.push("discard");
            Ok(())
        }

        fn grab_exclusive(&mut self) -> Result<()> {
            self.actions.push("grab");
            self.grabbed = true;
            self.grab_count += 1;
            if self.grab_count == 1
                && let Some(key) = self.press_on_first_grab.take()
                && !self.held.contains(&key)
            {
                // Pressed after the grab, so the compositor never saw the press.
                self.held.push(key);
            }
            Ok(())
        }

        fn ungrab_exclusive(&mut self) -> Result<()> {
            self.actions.push("ungrab");
            self.grabbed = false;
            Ok(())
        }
    }

    fn recorder(mappings: Vec<Mapping>) -> Remapper<Vec<InputEvent>> {
        Remapper::new(Vec::new(), mappings)
    }

    /// The `(key, value)` pairs the remapper emitted, ignoring `SYN_REPORT` frames.
    fn key_events(sink: &[InputEvent]) -> Vec<(KeyCode, i32)> {
        sink.iter()
            .filter_map(|e| match e.event_code {
                EventCode::EV_KEY(key) => Some((key, e.value)),
                _ => None,
            })
            .collect()
    }

    fn key_event(key: KeyCode, value: i32, usec: i64) -> InputEvent {
        InputEvent::new(&TimeVal::new(0, usec as _), &EventCode::EV_KEY(key), value)
    }

    #[test]
    fn held_keys_are_decoded_from_the_kernel_bitmap() {
        // Value taken from `<linux/input.h>`: EVIOCGKEY(96) == 0x80604518.
        assert_eq!(eviocgkey(KEY_STATE_BYTES), 0x8060_4518);
        assert_eq!(KEY_STATE_BYTES, 96);

        // One byte per 8 key codes, little endian bit order: bit 30 = KEY_A, bit 58 = KEY_CAPSLOCK.
        let mut bits = [0u8; KEY_STATE_BYTES];
        bits[30 / 8] |= 1 << (30 % 8);
        bits[58 / 8] |= 1 << (58 % 8);

        let held = held_keys_from_bits(&bits);
        assert_eq!(held, vec![KEY_A, KEY_CAPSLOCK]);

        // Nothing held (the common case), including a bogus KEY_RESERVED bit.
        bits = [0u8; KEY_STATE_BYTES];
        bits[0] |= 1;
        assert!(held_keys_from_bits(&bits).is_empty());
    }

    #[test]
    fn held_shift_is_released_before_the_device_is_grabbed() {
        // Regression test for starting evremap while Shift is held: the compositor saw the
        // physical press before evremap started, so grabbing the device right away leaves that
        // keyboard's Shift stuck down and a release from the virtual keyboard cannot clear it
        // (Hyprland merges key state across keyboards). evremap must keep passing the key
        // through until it is released, then grab.
        let mut input =
            FakeStartupInput::new(&[KEY_LEFTSHIFT], vec![HardwareEvent::Release(KEY_LEFTSHIFT)]);

        grab_when_keys_released(&mut input).expect("grab ok");

        assert!(input.grabbed);
        assert_eq!(input.grab_count, 1);
        assert!(input.held.is_empty());
        assert!(
            input.compositor_down.is_empty(),
            "Shift must be released in the compositor before the grab, or it stays stuck"
        );
        let waited = input
            .actions
            .iter()
            .position(|a| *a == "wait")
            .expect("must wait for release");
        let grabbed = input
            .actions
            .iter()
            .position(|a| *a == "grab")
            .expect("must grab afterwards");
        assert!(waited < grabbed, "grab must not happen while Shift is held: {:?}", input.actions);
        assert!(!input.actions.contains(&"ungrab"));
    }

    #[test]
    fn waits_for_all_held_keys_to_be_released() {
        let mut input = FakeStartupInput::new(&[KEY_LEFTSHIFT, KEY_A], vec![
            HardwareEvent::Release(KEY_A),
            HardwareEvent::Release(KEY_LEFTSHIFT),
        ]);

        grab_when_keys_released(&mut input).expect("grab ok");

        assert!(input.grabbed);
        assert_eq!(input.grab_count, 1);
        assert!(input.held.is_empty());
        assert!(input.compositor_down.is_empty());
        assert_eq!(
            input
                .actions
                .iter()
                .filter(|a| **a == "wait")
                .count(),
            2,
            "must wait until every held key is up"
        );
    }

    #[test]
    fn grabs_immediately_when_no_key_is_held() {
        let mut input = FakeStartupInput::new(&[], vec![]);

        grab_when_keys_released(&mut input).expect("grab ok");

        assert!(input.grabbed);
        assert_eq!(input.grab_count, 1);
        assert!(!input.actions.contains(&"wait"));
        assert!(!input.actions.contains(&"ungrab"));
    }

    #[test]
    fn releases_the_grab_if_a_key_goes_down_during_the_grab() {
        let mut input = FakeStartupInput::new(&[], vec![HardwareEvent::Release(KEY_LEFTSHIFT)]);
        input.press_on_first_grab = Some(KEY_LEFTSHIFT);

        grab_when_keys_released(&mut input).expect("grab ok");

        assert!(input.grabbed);
        assert_eq!(input.grab_count, 2, "the race must be retried after ungrabbing");
        assert!(input.held.is_empty());
        assert!(input.compositor_down.is_empty(), "no key may stay stuck");
        let actions = &input.actions;
        let first_grab = actions
            .iter()
            .position(|a| *a == "grab")
            .unwrap();
        let ungrab = actions
            .iter()
            .position(|a| *a == "ungrab")
            .expect("must ungrab");
        let waited = actions
            .iter()
            .position(|a| *a == "wait")
            .expect("must wait");
        let second_grab = actions
            .iter()
            .rposition(|a| *a == "grab")
            .unwrap();
        assert!(
            first_grab < ungrab && ungrab < waited && waited < second_grab,
            "unexpected order: {actions:?}"
        );
    }

    #[test]
    fn passthrough_shift_is_forwarded_normally() {
        let mut r = recorder(vec![]);
        r.update_with_event(&key_event(KEY_LEFTSHIFT, 1, 100), KEY_LEFTSHIFT)
            .expect("press ok");
        r.update_with_event(&key_event(KEY_LEFTSHIFT, 0, 1_000_000), KEY_LEFTSHIFT)
            .expect("release ok");

        assert_eq!(key_events(&r.output), vec![(KEY_LEFTSHIFT, 1), (KEY_LEFTSHIFT, 0)]);
        assert!(r.state.input_state.is_empty());
        assert!(r.state.output_keys.is_empty());
    }

    #[test]
    fn recorded_remap_press_and_release() {
        let mut r = recorder(vec![Mapping::Remap {
            input: [KEY_A].iter().cloned().collect(),
            output: [KEY_X].iter().cloned().collect(),
            mode: None,
        }]);
        r.update_with_event(&key_event(KEY_A, 1, 100), KEY_A)
            .expect("press ok");
        r.update_with_event(&key_event(KEY_A, 0, 1_000_000), KEY_A)
            .expect("release ok");

        assert_eq!(key_events(&r.output), vec![(KEY_X, 1), (KEY_X, 0)]);
        assert!(r.state.output_keys.is_empty());
    }

    // #[test]
    // fn default_escape_modeswitch_recognized() {
    //     let mappings = vec![Mapping::ModeSwitch {
    //         input: [KEY_LEFTCTRL, KEY_BACKSLASH].iter().cloned().collect(),
    //         mode: "default".to_string(),
    //         scope: None,
    //     }];

    //     let mut s = RemapEngine::new(mappings);
    //     s.active_mode = Some("gaming".to_string());

    //     s.input_state.insert(KEY_LEFTCTRL, TimeVal::new(0, 0));
    //     let idx = s.lookup_mapping_index(KEY_BACKSLASH).expect("modeswitch should match");
    //     match &s.mappings[idx] {
    //         Mapping::ModeSwitch { mode, scope, input } => {
    //             assert_eq!(mode, "default");
    //             assert!(scope.is_none());
    //             assert!(input.contains(&KEY_LEFTCTRL) && input.contains(&KEY_BACKSLASH));
    //         }
    //         _ => panic!("expected ModeSwitch mapping"),
    //     }
    // }
}
