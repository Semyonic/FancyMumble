//! Which audio devices exist, what they are called and which one to use.
//!
//! Listing, opening and watching devices all go through here, so a name shown
//! in the settings always leads to the device it was shown for.
//!
//! Describing a device is slow (up to 45 ms each on macOS, about 350 ms for a
//! handful of virtual devices) while asking for its ID takes microseconds.
//! Descriptions are therefore cached until the set of device IDs changes.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Device, DeviceDescription};
use rodio::microphone::{available_inputs, Input};

use super::{OpenedOutput, OutputRoute};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Input,
    Output,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeviceInfo {
    /// Stays the same when the device is unplugged and plugged in again.
    id: String,
    /// Unique within its direction.  Shown to the user and saved in the settings.
    pub name: String,
    /// What earlier versions saved.  On Windows just "Speakers" or
    /// "Microphone", which several devices can share.
    pub short_name: String,
}

/// A device can report no channels yet when it has only just appeared, so the
/// first scan after a change is repeated once after this time.
const SETTLE_TIME: Duration = Duration::from_secs(3);

struct Scan {
    ids: Vec<String>,
    inputs: Vec<DeviceInfo>,
    outputs: Vec<DeviceInfo>,
    /// rodio only opens microphones from its own list, which takes as long to
    /// build as a scan.  Filled when a microphone is first selected by name.
    rodio_inputs: Option<Vec<(String, Input)>>,
    scanned_at: Instant,
    settled: bool,
}

static SCAN: Mutex<Option<Scan>> = Mutex::new(None);

impl Scan {
    fn is_current(&self, ids: &[String], now: Instant) -> bool {
        self.ids == ids && (self.settled || now.duration_since(self.scanned_at) < SETTLE_TIME)
    }

    fn devices(&self, direction: Direction) -> &[DeviceInfo] {
        match direction {
            Direction::Input => &self.inputs,
            Direction::Output => &self.outputs,
        }
    }
}

/// Run `f` on an up-to-date scan.  Callers wait for a running scan instead of
/// starting their own.
fn with_scan<R>(refresh: bool, f: impl FnOnce(&mut Scan) -> R) -> R {
    let mut slot = SCAN.lock().unwrap_or_else(PoisonError::into_inner);
    let found = connected();
    let ids: Vec<String> = found.iter().map(|(id, _)| id.clone()).collect();
    let current = match slot.take() {
        Some(kept) if !refresh && kept.is_current(&ids, Instant::now()) => kept,
        previous => scan(found, ids, previous),
    };
    f(slot.insert(current))
}

fn scan(found: Vec<(String, Device)>, ids: Vec<String>, previous: Option<Scan>) -> Scan {
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    for (id, device) in found {
        let Ok(description) = device.description() else {
            continue;
        };
        // ALSA's sink for nothing; rodio does not open it as a microphone.
        if description.driver() == Some("null") {
            continue;
        }
        let info = DeviceInfo {
            id,
            name: full_name(&description).to_owned(),
            short_name: description.name().to_owned(),
        };
        if description.supports_input() {
            inputs.push(info.clone());
        }
        if description.supports_output() {
            outputs.push(info);
        }
    }
    let known = |direction| previous.as_ref().map_or(&[][..], |p| p.devices(direction));
    make_names_unique(&mut inputs, known(Direction::Input));
    make_names_unique(&mut outputs, known(Direction::Output));
    Scan {
        settled: previous
            .as_ref()
            .is_some_and(|p| p.ids == ids && (p.settled || p.scanned_at.elapsed() >= SETTLE_TIME)),
        rodio_inputs: None,
        ids,
        inputs,
        outputs,
        scanned_at: Instant::now(),
    }
}

/// WASAPI's short name is only the kind of device ("Speakers"); the first
/// extended line is the name Windows itself shows ("Speakers (Realtek(R) Audio)").
fn full_name(description: &DeviceDescription) -> &str {
    let long = description.extended().first().filter(|_| cfg!(windows));
    long.map_or_else(|| description.name(), String::as_str)
}

/// Number devices that share a name.
///
/// A device keeps its name while it is connected, so that plugging in a second
/// one of the same kind does not redirect what the user has selected.  New
/// ones are numbered by ID, not in the order the OS happens to list them.
fn make_names_unique(devices: &mut [DeviceInfo], known: &[DeviceInfo]) {
    let mut taken = HashSet::new();
    let mut new = Vec::new();
    for (i, device) in devices.iter_mut().enumerate() {
        match known.iter().find(|k| k.id == device.id && k.short_name == device.short_name) {
            Some(same) => {
                device.name.clone_from(&same.name);
                let _ = taken.insert(same.name.clone());
            }
            None => new.push(i),
        }
    }
    new.sort_by(|&a, &b| devices[a].id.cmp(&devices[b].id));
    for i in new {
        let plain = devices[i].name.clone();
        let mut number = 1;
        while !taken.insert(devices[i].name.clone()) {
            number += 1;
            devices[i].name = format!("{plain} ({number})");
        }
    }
}

fn find<'a>(devices: &'a [DeviceInfo], name: &str) -> Option<&'a DeviceInfo> {
    devices
        .iter()
        .find(|d| d.name == name)
        .or_else(|| devices.iter().find(|d| d.short_name == name))
}

#[cfg(not(windows))]
fn device_id(device: &Device) -> Option<String> {
    device.id().ok().map(|id| id.to_string())
}

/// cpal's own `Device::id` leaks its string on Windows (0.17.3), and the IDs
/// are asked for every second.
#[cfg(windows)]
#[allow(unsafe_code, reason = "the string has to be freed by hand")]
fn device_id(device: &Device) -> Option<String> {
    let cpal::platform::DeviceInner::Wasapi(endpoint) = device.as_inner();
    // SAFETY: `GetId` returns a NUL-terminated string that belongs to the
    // caller.  It is copied before it is freed, and freed exactly once.
    unsafe {
        let id = endpoint.immdevice().GetId().ok()?;
        let copy = id.to_string().ok();
        windows_sys::Win32::System::Com::CoTaskMemFree(id.0.cast::<std::ffi::c_void>());
        copy
    }
}

fn connected() -> Vec<(String, Device)> {
    cpal::default_host()
        .devices()
        .map(|devices| devices.filter_map(|d| Some((device_id(&d)?, d))).collect())
        .unwrap_or_default()
}

fn default_device(direction: Direction) -> Option<Device> {
    let host = cpal::default_host();
    match direction {
        Direction::Input => host.default_input_device(),
        Direction::Output => host.default_output_device(),
    }
}

fn default_id(direction: Direction) -> Option<String> {
    default_device(direction).as_ref().and_then(device_id)
}

/// ID of the selected device, or `None` when nothing is selected or the
/// selected device is not connected.
fn selected_id(direction: Direction, selected: Option<&str>) -> Option<String> {
    let name = selected?;
    with_scan(false, |scan| find(scan.devices(direction), name).map(|d| d.id.clone()))
}

/// ID of the device to use: the selected one while it is connected, otherwise
/// the system default.
fn target_id(direction: Direction, selected: Option<&str>) -> Option<String> {
    selected_id(direction, selected).or_else(|| default_id(direction))
}

/// All devices of one direction and whether each is the system default.
pub(crate) fn list(direction: Direction, refresh: bool) -> Vec<(DeviceInfo, bool)> {
    let default = default_id(direction);
    with_scan(refresh, |scan| scan.devices(direction).to_vec())
        .into_iter()
        .map(|info| {
            let is_default = default.as_ref() == Some(&info.id);
            (info, is_default)
        })
        .collect()
}

/// The microphone that should be in use right now.
pub(crate) fn input_target(selected: Option<&str>) -> Option<String> {
    target_id(Direction::Input, selected)
}

/// The output that should be in use right now.
pub(crate) fn output_route(selected: Option<&str>) -> Option<OutputRoute> {
    Some(OutputRoute {
        target: target_id(Direction::Output, selected)?,
        default: default_id(Direction::Output),
    })
}

/// The device to open, its ID and whether it is the system default.
fn device_to_open(direction: Direction, selected: Option<&str>) -> Option<(Device, String, bool)> {
    let selected = selected_id(direction, selected);
    let default = default_device(direction).and_then(|d| Some((device_id(&d)?, d)));
    if let Some(id) = selected.filter(|id| default.as_ref().is_none_or(|(default, _)| default != id)) {
        if let Some((id, device)) = connected().into_iter().find(|(found, _)| *found == id) {
            return Some((device, id, false));
        }
    }
    default.map(|(id, device)| (device, id, true))
}

pub(crate) fn input_to_open(selected: Option<&str>) -> Option<Device> {
    device_to_open(Direction::Input, selected).map(|(device, ..)| device)
}

pub(crate) fn output_to_open(selected: Option<&str>) -> Option<(Device, OpenedOutput)> {
    let (device, id, is_default) = device_to_open(Direction::Output, selected)?;
    let opened = OpenedOutput {
        device: id,
        // cpal opens whatever is the default right now with CoreAudio's
        // "default output" unit, even when it was chosen by name.
        moves_with_default: is_default && cfg!(target_os = "macos"),
    };
    Some((device, opened))
}

/// Call once the stream is open: cpal looks up the default after us, and it
/// can have changed in between.
pub(crate) fn confirm_opened(mut opened: OpenedOutput) -> OpenedOutput {
    opened.moves_with_default |=
        cfg!(target_os = "macos") && default_id(Direction::Output).as_ref() == Some(&opened.device);
    opened
}

/// The selected microphone for rodio, or `None` to open the system default.
/// Fails when the device is connected but rodio does not list it (yet).
pub(crate) fn rodio_input_to_open(selected: Option<&str>) -> Result<Option<Input>, String> {
    let Some(id) = selected_id(Direction::Input, selected) else {
        return Ok(None);
    };
    if default_id(Direction::Input).as_ref() == Some(&id) {
        return Ok(None);
    }
    let input = with_scan(false, |scan| {
        scan.rodio_inputs
            .get_or_insert_with(|| {
                available_inputs()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|input| Some((device_id(&input.clone().into_inner())?, input)))
                    .collect()
            })
            .iter()
            .find(|(found, _)| *found == id)
            .map(|(_, input)| input.clone())
    });
    if input.is_none() {
        forget();
        return Err("the microphone is not ready yet".into());
    }
    Ok(input)
}

/// Scan again on the next use, after a device failed to open: one that was
/// replugged between two scans has the same ID but a new handle.
pub(crate) fn forget() {
    if let Some(ref mut scan) = *SCAN.lock().unwrap_or_else(PoisonError::into_inner) {
        scan.ids.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str, name: &str, short_name: &str) -> DeviceInfo {
        DeviceInfo { id: id.into(), name: name.into(), short_name: short_name.into() }
    }

    fn id_of(devices: &[DeviceInfo], name: &str) -> Option<String> {
        find(devices, name).map(|d| d.id.clone())
    }

    #[test]
    fn devices_with_the_same_name_can_be_told_apart() {
        let mut devices = [
            device("b", "Monitor", "Monitor"),
            device("a", "Monitor", "Monitor"),
            device("c", "Headset", "Headset"),
        ];
        make_names_unique(&mut devices, &[]);
        let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["Monitor (2)", "Monitor", "Headset"]);
        assert_eq!(id_of(&devices, "Monitor").as_deref(), Some("a"));
        assert_eq!(id_of(&devices, "Monitor (2)").as_deref(), Some("b"));
    }

    #[test]
    fn numbers_do_not_depend_on_the_order_of_the_list() {
        let mut one = [device("a", "Monitor", "Monitor"), device("b", "Monitor", "Monitor")];
        let mut other = [one[1].clone(), one[0].clone()];
        make_names_unique(&mut one, &[]);
        make_names_unique(&mut other, &[]);
        assert_eq!(id_of(&one, "Monitor (2)"), id_of(&other, "Monitor (2)"));
    }

    #[test]
    fn a_connected_device_keeps_its_name_when_its_twin_comes_and_goes() {
        let mut alone = [device("b", "Monitor", "Monitor")];
        make_names_unique(&mut alone, &[]);
        assert_eq!(id_of(&alone, "Monitor").as_deref(), Some("b"));

        let mut both = [device("a", "Monitor", "Monitor"), device("b", "Monitor", "Monitor")];
        make_names_unique(&mut both, &alone);
        assert_eq!(id_of(&both, "Monitor").as_deref(), Some("b"), "selection stays on b");
        assert_eq!(id_of(&both, "Monitor (2)").as_deref(), Some("a"));

        let mut only_a = [device("a", "Monitor", "Monitor")];
        make_names_unique(&mut only_a, &both);
        assert_eq!(id_of(&only_a, "Monitor (2)").as_deref(), Some("a"), "still selected");
    }

    #[test]
    fn a_name_saved_by_an_earlier_version_is_still_found() {
        let devices = [
            device("hdmi", "Speakers (HDMI)", "Speakers"),
            device("usb", "Speakers (USB)", "Speakers"),
        ];
        assert_eq!(id_of(&devices, "Speakers (USB)").as_deref(), Some("usb"));
        assert_eq!(id_of(&devices, "Speakers").as_deref(), Some("hdmi"));
        assert_eq!(id_of(&devices, "Headset"), None);
    }

    #[test]
    fn a_scan_is_repeated_once_after_a_change_and_then_kept() {
        let t0 = Instant::now();
        let ids = vec!["a".to_string()];
        let mut scan = Scan {
            ids: ids.clone(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            rodio_inputs: None,
            scanned_at: t0,
            settled: false,
        };
        assert!(scan.is_current(&ids, t0));
        assert!(!scan.is_current(&ids, t0 + SETTLE_TIME));
        scan.settled = true;
        assert!(scan.is_current(&ids, t0 + 100 * SETTLE_TIME));
        assert!(!scan.is_current(&["a".to_string(), "b".to_string()], t0));
    }
}
