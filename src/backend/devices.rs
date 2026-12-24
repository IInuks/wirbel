//! Which input devices are worth opening, read from sysfs.
//!
//! The kernel takes 20 to 70 ms to close an input device. A sound card has one for each of its
//! jacks, and libinput opens them all only to close them again: about a second at the start and
//! after every switch of the virtual terminal.

use std::{
    fs,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
};

use smithay::reexports::input::LibinputInterface;

const EV_SYN: usize = 0x00;
const EV_SW: usize = 0x05;
const EV_SND: usize = 0x12;

/// Headphone, microphone, line out, jack, video out and line in: plugs of a sound card.
const JACKS: [usize; 6] = [0x02, 0x04, 0x06, 0x07, 0x08, 0x0d];

/// The numbers of the bits that are set in a file of `capabilities`: words of 64 bits in
/// hexadecimal, the highest first.
fn bits(text: &str) -> Option<Vec<usize>> {
    let mut set = Vec::new();
    for (index, word) in text.split_whitespace().rev().enumerate() {
        let word = u64::from_str_radix(word, 16).ok()?;
        set.extend(
            (0..64)
                .filter(|bit| word & (1 << bit) != 0)
                .map(|bit| index * 64 + bit),
        );
    }
    Some(set)
}

/// What the device at `path`, a `/dev/input/event*`, can send: `ev`, `key`, `sw` and so on.
fn capabilities(path: &Path, kind: &str) -> Option<Vec<usize>> {
    let name = path.file_name()?.to_str()?;
    if path.parent()? != Path::new("/dev/input") || !name.starts_with("event") {
        return None;
    }
    let file: PathBuf = ["/sys/class/input", name, "device/capabilities", kind]
        .iter()
        .collect();
    bits(&fs::read_to_string(file).ok()?)
}

/// Whether these are the events of a jack or a beeper and nothing else.
fn only_sound(events: &[usize], switches: &[usize]) -> bool {
    let sound = |event: &usize| [EV_SYN, EV_SW, EV_SND].contains(event);
    events.iter().any(|event| *event != EV_SYN)
        && events.iter().all(sound)
        && switches.iter().all(|switch| JACKS.contains(switch))
}

/// Whether libinput has no use for the device. `false` when that cannot be told.
fn is_useless(path: &Path) -> bool {
    match (capabilities(path, "ev"), capabilities(path, "sw")) {
        (Some(events), Some(switches)) => only_sound(&events, &switches),
        _ => false,
    }
}

/// Whether the device surely has no such key. `false` when that cannot be told.
pub fn lacks_key(path: &Path, key: u16) -> bool {
    capabilities(path, "key").is_some_and(|keys| !keys.contains(&usize::from(key)))
}

/// Opens devices for libinput through `I`, but not the ones it would close right away.
pub struct UsefulDevices<I>(pub I);

impl<I: LibinputInterface> LibinputInterface for UsefulDevices<I> {
    fn open_restricted(&mut self, path: &Path, flags: i32) -> Result<OwnedFd, i32> {
        if is_useless(path) {
            tracing::debug!(path = %path.display(), "not an input device of ours");
            return Err(-libc::ENODEV);
        }
        self.0.open_restricted(path, flags)
    }

    fn close_restricted(&mut self, fd: OwnedFd) {
        self.0.close_restricted(fd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn useless(ev: &str, sw: &str) -> bool {
        only_sound(&bits(ev).unwrap(), &bits(sw).unwrap())
    }

    #[test]
    fn jacks_and_beepers_are_skipped_and_nothing_else() {
        assert!(useless("21", "140"), "HDMI");
        assert!(useless("21", "2000"), "line in");
        assert!(useless("40001", "0"), "PC speaker");
        assert!(!useless("21", "1"), "the lid of a laptop");
        assert!(!useless("21", "2"), "tablet mode");
        assert!(!useless("21", "15"), "a lid with a jack");
        assert!(!useless("120013", "0"), "keyboard");
        assert!(!useless("33", "4"), "a headset with keys");
        assert!(!useless("17", "0"), "mouse");
        assert!(!useless("b", "0"), "touchpad");
        assert!(!useless("1", "0"), "says nothing");
    }

    #[test]
    fn bits_count_from_the_last_word() {
        assert_eq!(bits("1 0 4002").unwrap(), [1, 14, 128]);
        assert_eq!(bits("0\n").unwrap(), []);
        assert!(bits("x").is_none());
    }

    #[test]
    fn a_device_nobody_knows_is_opened() {
        assert!(!is_useless(Path::new("/dev/input/event99999")));
        assert!(!is_useless(Path::new("/tmp/event0")));
        assert!(!lacks_key(Path::new("/tmp/event0"), 14));
    }

    /// Reads the real devices: cargo test --lib -- --ignored --nocapture time_of_libinput
    #[test]
    #[ignore = "measures the machine it runs on"]
    fn time_of_libinput() {
        use smithay::reexports::input::{Event, Libinput, event::DeviceEvent};
        use std::{fs::File, fs::OpenOptions, os::unix::fs::OpenOptionsExt, time::Instant};

        struct Direct;
        impl LibinputInterface for Direct {
            fn open_restricted(&mut self, path: &Path, flags: i32) -> Result<OwnedFd, i32> {
                let mut options = OpenOptions::new();
                options.read(true).custom_flags(flags);
                let file = options.open(path);
                file.map(Into::into)
                    .map_err(|err| -err.raw_os_error().unwrap_or(1))
            }
            fn close_restricted(&mut self, fd: OwnedFd) {
                drop(File::from(fd));
            }
        }
        fn run(interface: impl LibinputInterface + 'static) -> Vec<String> {
            let start = Instant::now();
            let mut libinput = Libinput::new_with_udev(interface);
            libinput.udev_assign_seat("seat0").unwrap();
            println!("{} ms", start.elapsed().as_millis());
            libinput.dispatch().unwrap();
            let mut names: Vec<String> = libinput
                .filter_map(|event| match event {
                    Event::Device(DeviceEvent::Added(event)) => {
                        use smithay::reexports::input::event::EventTrait;
                        Some(event.device().sysname().to_string())
                    }
                    _ => None,
                })
                .collect();
            names.sort();
            names
        }
        for _ in 0..3 {
            let all = run(Direct);
            let useful = run(UsefulDevices(Direct));
            println!("{} devices", all.len());
            assert_eq!(all, useful, "libinput gets the same devices");
        }
    }
}
