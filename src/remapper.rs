use crate::mapping::*;
use anyhow::*;
use evdev_rs::{Device, DeviceWrapper, GrabMode, InputEvent, ReadFlag, TimeVal, UInputDevice};
use std::cmp::Ordering;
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

    fn is_dual_role_input(&self, code: &KeyCode) -> bool {
        self.mappings
            .iter()
            .any(|m| matches!(m, Mapping::DualRole { input, .. } if input == code))
    }

    /// Ordering for replaying keys that were already held when the device was grabbed.
    ///
    /// The real press order is unknown, so keys that typically start a chord (modifiers and
    /// dual-role inputs) go first, everything else follows in key code order. That way a held
    /// chord such as `ALT+F` still matches its mapping, which needs the modifier to be down
    /// before the other key is replayed.
    fn replay_order(&self, a: &KeyCode, b: &KeyCode) -> Ordering {
        let rank = |key: &KeyCode| {
            if is_modifier(*key) || self.is_dual_role_input(key) { 0 } else { 1 }
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.cmp(b))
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
    /// Set while replaying keys that were already held when the device was grabbed.
    ///
    /// The engine is updated as usual, but nothing reaches the sink: those presses happened
    /// before evremap took over, so only the final reconciled state should be emitted (see
    /// [`Remapper::adopt_held_keys`]).
    replaying: bool,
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

fn now_timeval() -> TimeVal {
    let mut tv = libc::timeval { tv_sec: 0, tv_usec: 0 };
    // SAFETY: `gettimeofday` only writes into the `timeval` we pass in.
    unsafe {
        libc::gettimeofday(&mut tv, std::ptr::null_mut());
    }
    TimeVal::from_raw(&tv)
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

        let output = UInputDevice::create_from_device(&input)
            .context(format!("creating UInputDevice from {}", path.display()))?;

        input
            .grab(GrabMode::Grab)
            .context(format!("grabbing exclusive access on {}", path.display()))?;

        // Everything queued so far was already delivered to the rest of the system by the real
        // device; replaying it would duplicate input. Drop it, then look at what is physically
        // held *right now* and take those keys over instead of asking the user to release them.
        drain_pending_events(&input)
            .context(format!("draining pending events from {}", path.display()))?;
        let held = read_held_keys(&input).unwrap_or_else(|err| {
            log::warn!(
                "could not read the key state of {}: {err:#}. Keys held at startup will not be \
                 adopted.",
                path.display()
            );
            Vec::new()
        });

        let mut remapper = Remapper::new(output, mappings);
        remapper.adopt_held_keys(&held)?;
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
        Self { output, state: RemapEngine::new(mappings), replaying: false }
    }

    /// Takes over keys that were already held on the physical device when it was grabbed, so
    /// that the remapper starts from the real key state instead of waiting for the user to
    /// release everything first.
    ///
    /// The held keys are replayed through the regular press handling with output suppressed,
    /// which leaves the engine exactly as if they had been pressed after startup: chords match,
    /// dual-role keys count as held rather than tapped and the kernel's autorepeat for them is
    /// processed like any other repeat. Afterwards the physical keys that a mapping swallowed
    /// are released (their press happened before evremap took over, so the rest of the system
    /// may still consider them down) and the resulting outputs are pressed once.
    pub fn adopt_held_keys(&mut self, held: &[KeyCode]) -> Result<()> {
        if held.is_empty() {
            return Ok(());
        }
        let time = now_timeval();
        let mut order = held.to_vec();
        order.sort_by(|a, b| self.state.replay_order(a, b));

        self.replaying = true;
        let replayed = order.iter().try_for_each(|key| {
            let event = make_event(*key, &time, KeyEventType::Press);
            self.update_with_event(&event, *key)
        });
        self.replaying = false;
        replayed?;

        // The keys went down before evremap started, so releasing one within the tap window
        // is still just the end of a hold, not a tap.
        self.state.cancel_pending_tap();

        let desired = self.state.compute_keys();
        let consumed: Vec<KeyCode> = order
            .iter()
            .copied()
            .filter(|key| !desired.contains(key))
            .collect();
        for key in &consumed {
            let event = make_event(*key, &time, KeyEventType::Release);
            self.write_event(&event)?;
        }
        if !consumed.is_empty() {
            self.generate_sync_event(&time)?;
        }

        self.compute_and_apply_keys(&time)?;
        log::info!("Adopted {} key(s) that were already held: {order:?}", order.len());
        Ok(())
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
        if self.replaying {
            return Ok(());
        }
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
        if self.replaying {
            return Ok(());
        }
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
    use std::collections::HashSet;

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

    // --- keys that are already held when the device is grabbed ---

    fn remap(inputs: &[KeyCode], outputs: &[KeyCode]) -> Mapping {
        Mapping::Remap {
            input: inputs.iter().cloned().collect(),
            output: outputs.iter().cloned().collect(),
            mode: None,
        }
    }

    fn dual_role(input: KeyCode, hold: KeyCode, tap: KeyCode) -> Mapping {
        Mapping::DualRole { input, hold: vec![hold], tap: vec![tap], mode: None }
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

    /// The last `n` key events the remapper emitted.
    fn tail(sink: &[InputEvent], n: usize) -> Vec<(KeyCode, i32)> {
        let all = key_events(sink);
        let start = all.len().saturating_sub(n);
        all[start..].to_vec()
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
    fn adopting_nothing_emits_nothing() {
        let mut r = recorder(vec![remap(&[KEY_A], &[KEY_X])]);
        r.adopt_held_keys(&[])
            .expect("adopt ok");
        assert!(r.output.is_empty());
        assert!(r.state.input_state.is_empty());
    }

    #[test]
    fn adopted_passthrough_key_is_tracked_and_released() {
        let mut r = recorder(vec![]);
        r.adopt_held_keys(&[KEY_LEFTSHIFT])
            .expect("adopt ok");
        assert_eq!(key_events(&r.output), vec![(KEY_LEFTSHIFT, 1)]);
        assert!(
            r.state
                .input_state
                .contains_key(&KEY_LEFTSHIFT)
        );

        r.update_with_event(&key_event(KEY_LEFTSHIFT, 0, 1_000_000), KEY_LEFTSHIFT)
            .expect("release ok");
        assert_eq!(
            key_events(&r.output),
            vec![(KEY_LEFTSHIFT, 1), (KEY_LEFTSHIFT, 0)],
            "the release must undo the press we emitted"
        );
        assert!(r.state.input_state.is_empty());
        assert!(r.state.output_keys.is_empty());
    }

    #[test]
    fn adopted_dual_role_key_is_a_hold_not_a_tap() {
        let mut r = recorder(vec![dual_role(
            KEY_CAPSLOCK,
            KEY_LEFTCTRL,
            KEY_ESC,
        )]);
        r.adopt_held_keys(&[KEY_CAPSLOCK])
            .expect("adopt ok");

        // Caps was pressed before evremap started, so it must not be seen as down by the rest of
        // the system anymore; what the user is effectively holding is its hold output.
        assert_eq!(key_events(&r.output), vec![(KEY_CAPSLOCK, 0), (KEY_LEFTCTRL, 1)]);

        // Release within the tap window: still a hold, so no ESC.
        let release = InputEvent::new(&now_timeval(), &EventCode::EV_KEY(KEY_CAPSLOCK), 0);
        r.update_with_event(&release, KEY_CAPSLOCK)
            .expect("release ok");
        assert_eq!(key_events(&r.output), vec![
            (KEY_CAPSLOCK, 0),
            (KEY_LEFTCTRL, 1),
            (KEY_LEFTCTRL, 0)
        ]);
        assert!(r.state.output_keys.is_empty(), "nothing may stay pressed");
    }

    #[test]
    fn adopted_chord_applies_its_mapping() {
        let mut r = recorder(vec![remap(&[KEY_LEFTALT, KEY_F], &[KEY_MINUS])]);
        // Reported in the "wrong" order: the kernel only gives us a bitmap, not the press order.
        r.adopt_held_keys(&[KEY_F, KEY_LEFTALT])
            .expect("adopt ok");
        assert_eq!(key_events(&r.output), vec![(KEY_LEFTALT, 0), (KEY_F, 0), (KEY_MINUS, 1)]);

        r.update_with_event(&key_event(KEY_F, 0, 1_000_000), KEY_F)
            .expect("release ok");
        // ALT is still physically held, so it comes back up as itself.
        assert_eq!(tail(&r.output, 2), &[(KEY_MINUS, 0), (KEY_LEFTALT, 1)]);

        r.update_with_event(&key_event(KEY_LEFTALT, 0, 2_000_000), KEY_LEFTALT)
            .expect("release ok");
        assert_eq!(tail(&r.output, 1), &[(KEY_LEFTALT, 0)]);
        assert!(r.state.output_keys.is_empty());
    }

    #[test]
    fn adopted_modifier_counts_for_chords_pressed_later() {
        // ALT was already down when evremap started; the chord key is pressed afterwards.
        let mut r = recorder(vec![remap(&[KEY_LEFTALT, KEY_UP], &[KEY_PAGEUP])]);
        r.adopt_held_keys(&[KEY_LEFTALT])
            .expect("adopt ok");
        assert_eq!(key_events(&r.output), vec![(KEY_LEFTALT, 1)]);

        r.update_with_event(&key_event(KEY_UP, 1, 1_000_000), KEY_UP)
            .expect("press ok");
        assert_eq!(
            tail(&r.output, 2),
            &[(KEY_LEFTALT, 0), (KEY_PAGEUP, 1)],
            "ALT+UP must be remapped even though ALT went down before startup"
        );

        r.update_with_event(&key_event(KEY_UP, 0, 1_100_000), KEY_UP)
            .expect("release ok");
        r.update_with_event(&key_event(KEY_LEFTALT, 0, 1_200_000), KEY_LEFTALT)
            .expect("release ok");
        assert!(r.state.output_keys.is_empty(), "nothing may stay pressed");
        assert_eq!(tail(&r.output, 1), &[(KEY_LEFTALT, 0)]);
    }

    #[test]
    fn adopted_remapped_key_survives_kernel_autorepeat() {
        // Regression test for the stuck keys that used to be avoided with a startup delay:
        // the kernel keeps repeating a held key, and a repeat for a key the engine does not
        // know about made it emit repeats (and later releases) of the wrong keys.
        let mut r = recorder(vec![remap(&[KEY_A], &[KEY_X])]);
        r.adopt_held_keys(&[KEY_A])
            .expect("adopt ok");
        assert_eq!(key_events(&r.output), vec![(KEY_A, 0), (KEY_X, 1)]);

        for i in 1..3 {
            r.update_with_event(&key_event(KEY_A, 2, i * 33_000), KEY_A)
                .expect("repeat ok");
        }
        assert_eq!(tail(&r.output, 2), &[(KEY_X, 2), (KEY_X, 2)]);

        r.update_with_event(&key_event(KEY_A, 0, 100_000), KEY_A)
            .expect("release ok");
        assert_eq!(tail(&r.output, 1), &[(KEY_X, 0)]);
        assert!(r.state.output_keys.is_empty(), "X must not stay pressed");

        // And the next real press of A works normally instead of being swallowed.
        r.update_with_event(&key_event(KEY_A, 1, 200_000), KEY_A)
            .expect("press ok");
        assert_eq!(tail(&r.output, 2), &[(KEY_X, 0), (KEY_X, 1)]);
    }

    #[test]
    fn adopted_mode_switch_chord_switches_mode() {
        let mut r = recorder(vec![Mapping::ModeSwitch {
            input: [KEY_LEFTCTRL, KEY_BACKSLASH]
                .iter()
                .cloned()
                .collect(),
            mode: "nav".to_string(),
            scope: None,
        }]);
        r.adopt_held_keys(&[KEY_BACKSLASH, KEY_LEFTCTRL])
            .expect("adopt ok");
        assert_eq!(r.state.active_mode.as_deref(), Some("nav"));
        assert!(r.state.output_keys.is_empty(), "switch inputs produce no output");

        r.update_with_event(&key_event(KEY_BACKSLASH, 0, 1_000_000), KEY_BACKSLASH)
            .expect("release ok");
        r.update_with_event(&key_event(KEY_LEFTCTRL, 0, 1_100_000), KEY_LEFTCTRL)
            .expect("release ok");
        assert!(r.state.output_keys.is_empty());
        assert!(r.state.input_state.is_empty());
    }

    #[test]
    fn replay_order_puts_chord_starters_first() {
        let s = RemapEngine::new(vec![
            dual_role(KEY_CAPSLOCK, KEY_LEFTCTRL, KEY_ESC),
            remap(&[KEY_LEFTALT, KEY_J], &[KEY_DOWN]),
        ]);
        let mut held = vec![KEY_J, KEY_CAPSLOCK, KEY_LEFTALT];
        held.sort_by(|a, b| s.replay_order(a, b));
        assert_eq!(held, vec![KEY_LEFTALT, KEY_CAPSLOCK, KEY_J]);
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
