# Event Processing Pipeline

This document details the exact pipeline from physical key events to synthesized
output as implemented in `src/remapper.rs`. It focuses on state transitions,
lookup rules, suppression, timing, and emission ordering.

## Core types and state

- `InputMapper` owns the physical device and a `Remapper`; the `Remapper` owns the output sink
  (`EventSink`, the uinput device in production) and a `RemapEngine` state.
- `RemapEngine` mutable fields:
  - `input_state: HashMap<KeyCode, TimeVal>` — physical keys currently pressed (with press time).
  - `output_keys: HashSet<KeyCode>` — keys currently pressed on the uinput device.
  - `mappings: Vec<Mapping>` — ordered list (`DualRole`, `Remap`, `ModeSwitch`).
  - `tapping: Option<KeyCode>` — DualRole tap candidate (single-key).
  - `suppressed_until_released: HashSet<KeyCode>` — inputs to ignore until physical release.
  - `active_remaps: Vec<ActiveRemap>` — engaged remaps or switches.
  - `active_mode: Option<String>` — current mode; defaults to `Some("default")`.

## Startup: keys that are already held

`create_mapper()` starts without any fixed delay, but it must not grab the device while keys are
physically down. The compositor saw those presses before evremap started, so grabbing would swallow
their releases and leave the physical keyboard's key state stuck there forever. A synthetic release
from evremap's virtual keyboard cannot fix that: compositors such as Hyprland merge key state
across keyboards and keep a key held while the physical keyboard still reports it down.

`grab_when_keys_released()` therefore runs before the grab:

1. `read_held_keys()` asks the kernel for the current key bitmap (`EVIOCGKEY`) of the device.
2. While the bitmap is non-empty, the device is left ungrabbed: the held keys and any events they
   produce keep passing through to the compositor normally. `wait_for_activity()` blocks until the
   next event, then the bitmap is checked again. If the set of held keys changes, an info message
   says which keys evremap is waiting for.
3. Once the bitmap is empty, `drain_pending_events()` discards events queued on the fd while the
   device was ungrabbed: the rest of the system already received them, so replaying them would
   duplicate input.
4. The device is grabbed and `EVIOCGKEY` is checked once more. If a key went down in the race
   window, the grab is released immediately so that key's release can still reach the compositor,
   and the wait loop resumes. Otherwise, events queued between the idle check and the grab are
   drained and the mapper enters its read loop.

Holding `SHIFT` while starting evremap therefore keeps `SHIFT` working and sends its release to the
compositor before evremap takes over; remapping starts as soon as it is released. If nothing is held
(the common case), the check succeeds immediately and the device is grabbed right away.

## Loop and dispatch

```rust
loop {
    let (status, ev) = input.next_event(ReadFlag::NORMAL | ReadFlag::BLOCKING)?;
    match status {
        ReadStatus::Success => {
            if let EventCode::EV_KEY(code) = ev.event_code {
                remapper.update_with_event(&ev, code)?;
            } else {
                remapper.output.write_event(&ev)?; // pass-through non-key
            }
        }
        ReadStatus::Sync => bail!("ReadStatus::Sync"),
    }
}
```

`update_with_event()` deserializes `KeyEventType` from the value and dispatches to `on_press`,
`on_release`, or `on_repeat` logic in-place.

## Press handling

- Insert `(code -> time)` into `input_state`.
- Drop any entries in `suppressed_until_released` no longer physically held in `input_state`.
- If `code` is in `suppressed_until_released`, swallow the press (no output), but keep state.
- `lookup_mapping_index(code)` under `active_mode` chooses the best matching mapping:
  - `DualRole { input == code }` wins immediately (exact match, if mode matches):
    - Push `ActiveRemap { kind=DualRole, inputs=[code], outputs=hold.., mode }`.
    - Set `tapping = Some(code)`.
    - `compute_and_apply_keys(time)`.
  - Else, among `Remap` whose `input` set contains `code` and is a subset of currently pressed
    physical keys, pick the largest chord; on ties, prefer `ModeSwitch` over `Remap`.
  - `ModeSwitch` candidate: if `scope` is `None` or equals `active_mode`, then:
    - Set `active_mode = Some(mode)`.
    - Push `ActiveRemap { kind=ModeSwitch, inputs, outputs=[], mode: Some(mode) }`.
    - Add all inputs of the switch to `suppressed_until_released`.
    - Clear pending `tapping`.
    - `compute_and_apply_keys(time)`.
- If no mapping matches:
  - Clear pending `tapping` (a non-dual-role press disqualifies a tap).
  - `compute_and_apply_keys(time)` to reflect physical press (subject to suppression and DualRole holds).

## Release handling

- Remove `code` from `input_state`.
- Prune `suppressed_until_released` for keys not physically held anymore.
- End any `active_remaps` whose inputs include `code`.
- If a `Remap` is ended while other chord members remain held, add those remaining non-modifier
  inputs to `suppressed_until_released` to prevent leakage of partial chords.
- `compute_and_apply_keys(time)`.
- DualRole tap check:
  - If `tapping == Some(code)` and `lookup_dual_role_index(code)` exists and the press duration
    `time - input_state_timestamp` is <= 200ms, emit the `tap` sequence immediately:
    - For each key `k` in `tap`: press `k`, sync, then release `k`, sync.
  - Clear `tapping` if it was `code`.

## Repeat handling

- If `code` is in `suppressed_until_released`, swallow the repeat.
- Try `emit_repeat_for_active_remap(code, time)`:
  - Identify the most specific active remap containing `code` and valid under `active_mode`.
  - If it’s DualRole, repeat the `hold` outputs.
  - If it’s Remap, repeat the `output` set.
  - ModeSwitch has no repeat.
- Otherwise fallback lookup:
  - `lookup_dual_role_index(code)` => repeat its `hold`.
  - Else `lookup_mapping_index(code)` => if Remap, repeat its `output`.
- Sync after repeats.

## Computing desired key set

```rust
fn compute_keys(&self) -> HashSet<KeyCode> {
    // 1) Start from physically held keys
    let mut keys = self.input_state.keys().cloned().collect::<HashSet<_>>();

    // 2) Remove suppressed
    for s in &self.suppressed_until_released { keys.remove(s); }

    // 3) DualRole: substitute holds for inputs under active mode
    for m in &self.mappings {
        if let Mapping::DualRole { input, hold, mode, .. } = m {
            let mode_ok = match (mode.as_ref(), self.active_mode.as_ref()) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(m), Some(a)) => m == a,
            };
            if mode_ok && keys.contains(input) {
                keys.remove(input);
                for h in hold { keys.insert(*h); }
            }
        }
    }

    // 4) Apply engaged Remaps under active mode (inputs removed, outputs added)
    for ar in &self.active_remaps {
        if ar.kind == ActiveKind::Remap {
            let mode_ok = match (ar.mode.as_ref(), self.active_mode.as_ref()) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(m), Some(a)) => m == a,
            };
            if mode_ok {
                for i in &ar.inputs { keys.remove(i); }
                for o in &ar.outputs { keys.insert(*o); }
            }
        }
    }

    keys
}
```

## Applying key diffs and ordering

- `compute_and_apply_keys(time)` compares desired keys vs `output_keys` and emits a minimal diff.
- Order matters due to modifiers:
  - Presses: modifiers first — `to_press.sort_by_key(|k| !is_modifier(*k))`.
  - Releases: modifiers last — `to_release.sort_by_key(|k| is_modifier(*k))`.
- Events are batched between `SYN_REPORT`s using `write_event_and_sync()`.

## Mode interactions

- `active_mode` gates DualRole substitutions and engaged Remap application.
- `ModeSwitch { scope }` can be global (`None`) or scoped to a specific mode.
- When a `ModeSwitch` chord engages, its input keys are added to `suppressed_until_released`.

## Suppression rules

- When a chord breaks (a member released) while other members remain held, the remaining
  physical inputs are added to `suppressed_until_released` until they are physically released.
- Suppression prevents unintended fallthrough presses or repeats.
- Suppressed keys swallow press/repeat; release is still processed to drop suppression.
