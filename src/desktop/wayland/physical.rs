use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::{DirEntryExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::desktop::{
    DesktopError, InputEvent, InputKind, InputSource, InterventionSource, MouseButton,
};
use futures::stream::{self, BoxStream, SelectAll, StreamExt};
use tokio::io::{Interest, unix::AsyncFd};
use tokio::time::Instant;

fn open_read_only(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
}

fn source(input: &Path, bus: &str, name: &str) -> Option<InterventionSource> {
    // uinput can copy a USB name, phys and bus ID. Require a matching kernel
    // transport in the canonical device ancestry, independent of those claims.
    let path = input.strip_prefix("/sys/devices").ok()?.to_str()?;
    let name = name.trim().to_ascii_lowercase();
    let echoes = [
        "virtual",
        "uinput",
        "synthetic",
        "echo",
        "loopback",
        "deskdive",
    ];
    if name.is_empty() || echoes.iter().any(|marker| name.contains(marker)) {
        return None;
    }
    let mut physical = false;
    for part in path.split('/') {
        if ["virtual", "virtio", "vhci_hcd", "dummy_hcd"]
            .iter()
            .any(|p| part.starts_with(p))
        {
            return None;
        }
        let numbered = |prefix: &str| {
            part.strip_prefix(prefix)
                .is_some_and(|id| id.parse::<u32>().is_ok())
        };
        physical |= match bus.trim() {
            "0003" => numbered("usb"),
            "0005" => part == "bluetooth",
            "0011" => part == "i8042",
            "0018" => numbered("i2c-"),
            "001c" => numbered("spi"),
            _ => return None,
        };
    }
    physical.then_some(InterventionSource::Evdev)
}

// Sysfs prints native unsigned longs most significant word first.
struct Bitmap {
    words: Vec<u64>,
    width: u32,
}

impl Bitmap {
    fn parse(text: &str, width: u32) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid evdev bitmap");
        let mut words = Vec::new();
        for word in text.split_whitespace().rev() {
            if word.len() > (width / 4) as usize || !word.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid());
            }
            words.push(u64::from_str_radix(word, 16).map_err(|_| invalid())?);
        }
        if words.is_empty() {
            return Err(invalid());
        }
        Ok(Self { words, width })
    }

    fn has(&self, bit: u32) -> bool {
        self.words
            .get((bit / self.width) as usize)
            .is_some_and(|word| word & (1 << (bit % self.width)) != 0)
    }
}

// linux/input-event-codes.h
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;
const KEY_ESC: u16 = 1;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_TOOL_FINGER: u32 = 0x145;
const BTN_TOUCH: u16 = 0x14a;
const INPUT_PROP_DIRECT: u32 = 1;
const INPUT_PROP_BUTTONPAD: u32 = 2;

fn clickpad(events: &Bitmap, keys: &Bitmap, properties: &Bitmap) -> bool {
    events.has(EV_KEY.into())
        && events.has(EV_ABS.into())
        && keys.has(BTN_TOUCH.into())
        && keys.has(BTN_LEFT.into())
        && (keys.has(BTN_TOOL_FINGER) || properties.has(INPUT_PROP_BUTTONPAD))
        && !properties.has(INPUT_PROP_DIRECT)
}

struct Device {
    file: File,
    group: String,
    escape: bool,
    buttons_only: bool,
}

fn evdev(path: &Path) -> io::Result<Option<Device>> {
    let node = path.symlink_metadata()?;
    if !node.file_type().is_char_device() || libc::major(node.rdev()) != 13 {
        return Ok(None);
    }
    let sys = fs::canonicalize(format!("/sys/dev/char/13:{}", libc::minor(node.rdev())))?;
    if sys.file_name() != path.file_name() {
        return Ok(None);
    }
    let input = sys
        .parent()
        .ok_or_else(|| io::Error::other("missing evdev parent"))?;
    let attr = |name| fs::read_to_string(input.join(name));
    if source(input, &attr("id/bustype")?, &attr("name")?).is_none() {
        return Ok(None);
    }
    let bitmap = |name| Bitmap::parse(&attr(name)?, libc::c_ulong::BITS);
    let keys = bitmap("capabilities/key")?;
    let escape = keys.has(KEY_ESC.into());
    // Preserve relative motion and wheels on composite interfaces. Only an
    // otherwise ineligible node needs proof of a physical clickpad.
    let buttons_only = !escape && {
        let rel = bitmap("capabilities/rel")?;
        ![0, 1, 6, 8].into_iter().any(|axis| rel.has(axis))
    };
    if buttons_only && !clickpad(&bitmap("capabilities/ev")?, &keys, &bitmap("properties")?) {
        return Ok(None);
    }
    // Composite HID interfaces share a physical port but differ in /inputN.
    let phys = attr("phys")?;
    let group = phys.trim().split("/input").next().unwrap();
    if group.is_empty() {
        return Ok(None);
    }
    let file = open_read_only(path)?;
    let opened = file.metadata()?;
    if opened.ino() != node.ino() || opened.rdev() != node.rdev() {
        return Err(io::Error::other("evdev node replaced during open"));
    }
    // EVIOCSCLOCKID changes only this reader's timestamp clock. No grab or
    // device state change. Never mix the default realtime clock into intervals.
    let request = libc::_IOW::<libc::c_int>(b'E'.into(), 0xa0);
    // SAFETY: the fd is live and the pointer addresses the required clock ID.
    if unsafe { libc::ioctl(file.as_raw_fd(), request, &libc::CLOCK_MONOTONIC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(Device {
        file,
        group: group.to_owned(),
        escape,
        buttons_only,
    }))
}

struct Sample {
    time: Duration,
    code: u16,
    event: InputEvent,
}

/// One state per physical device. A release re-arms the key immediately,
/// even when the next press falls in the very same millisecond.
#[derive(Default)]
struct Dedup {
    edges: HashMap<u16, (Duration, bool)>,
    axes: HashMap<u16, (Duration, RawFd, InputKind)>,
}

impl Dedup {
    fn accept(&mut self, feed: RawFd, sample: Sample) -> Option<InputEvent> {
        let Sample { time, code, event } = sample;
        match &event.kind {
            InputKind::Button { pressed, .. } | InputKind::Key { pressed, .. } => {
                if let Some((last, down)) = self.edges.get(&code)
                    && (time < *last || down == pressed)
                {
                    return None;
                }
                self.edges.insert(code, (time, *pressed));
            }
            kind => {
                if let Some((last, other, previous)) = self.axes.get(&code)
                    && time == *last
                    && feed != *other
                    && kind == previous
                {
                    return None;
                }
                self.axes.insert(code, (time, feed, kind.clone()));
            }
        }
        Some(event)
    }
}

fn read_sample(
    mut reader: impl Read,
    buttons_only: bool,
    motion: &mut (f64, f64),
) -> io::Result<Option<Sample>> {
    let mut bytes = [0; size_of::<libc::input_event>()];
    if reader.read(&mut bytes)? != bytes.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "incomplete evdev record",
        ));
    }
    // Takeover uses local receipt time. Only inter-event gaps use the kernel clock.
    let at = Instant::now();
    // Linux input_event uses two native words even on 32-bit time64 systems.
    const WORD: usize = size_of::<libc::c_long>();
    let (clock, fields) = bytes.split_at(2 * WORD);
    let sec = libc::c_long::from_ne_bytes(clock[..WORD].try_into().unwrap());
    let usec = libc::c_long::from_ne_bytes(clock[WORD..].try_into().unwrap());
    let ty = u16::from_ne_bytes(fields[..2].try_into().unwrap());
    let code = u16::from_ne_bytes(fields[2..4].try_into().unwrap());
    let value = i32::from_ne_bytes(fields[4..].try_into().unwrap());
    if sec < 0 || !(0..1_000_000).contains(&usec) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid evdev timestamp",
        ));
    }
    let time = Duration::new(sec as u64, usec as u32 * 1000);
    // linux/input-event-codes.h. Never pass through typed text or a trusted hit.
    let kind = match (ty, code, value) {
        (EV_SYN, SYN_DROPPED, _) => return Err(io::Error::other("evdev SYN_DROPPED")),
        (EV_KEY, _, 2) => return Ok(None), // kernel autorepeat
        (EV_KEY, BTN_LEFT..=BTN_MIDDLE, 0 | 1) => InputKind::Button {
            button: match code {
                BTN_LEFT => MouseButton::Left,
                BTN_RIGHT => MouseButton::Right,
                _ => MouseButton::Middle,
            },
            pressed: value == 1,
            on_overlay: false,
        },
        _ if buttons_only => return Ok(None),
        // Composite interfaces can also emit BTN_TOUCH and BTN_TOOL_*.
        (EV_KEY, BTN_TOUCH | 0x140..=0x148 | 0x14d..=0x14f, _) => return Ok(None),
        (EV_KEY, _, 0 | 1) => InputKind::Key {
            key: match code {
                KEY_ESC => "Escape",
                66 => "F8",
                _ => "Key",
            }
            .into(),
            pressed: value == 1,
        },
        (EV_REL, _, 0) => return Ok(None),
        (EV_REL, 0, dx) => {
            motion.0 += f64::from(dx);
            return Ok(None);
        }
        (EV_REL, 1, dy) => {
            motion.1 += f64::from(dy);
            return Ok(None);
        }
        (EV_SYN, SYN_REPORT, _) if *motion != (0., 0.) => {
            // SYN_REPORT timestamps the complete vector for mirrored-feed deduplication.
            let (dx, dy) = std::mem::take(motion);
            InputKind::Motion { dx, dy }
        }
        (EV_REL, 6 | 8, delta) => InputKind::Scroll { delta },
        _ => return Ok(None),
    };
    Ok(Some(Sample {
        time,
        code,
        event: InputEvent {
            source: InputSource::Physical,
            at,
            server_time_ms: Some(time.as_millis() as u32),
            kind,
        },
    }))
}

fn register(file: File) -> io::Result<AsyncFd<File>> {
    // SAFETY: AsyncFd exclusively owns this File for its entire registration.
    Ok(unsafe { AsyncFd::register_with_interest(file, Interest::READABLE) }?)
}

fn watch(dir: &Path) -> io::Result<AsyncFd<File>> {
    let path = CString::new(dir.as_os_str().as_encoded_bytes())?;
    // SAFETY: inotify_init1 returns a new fd on success.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: this is the sole owner of the successful result above.
    let file = unsafe { File::from_raw_fd(fd) };
    let mask = libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF;
    // SAFETY: path is NUL-terminated and file keeps fd open.
    if unsafe { libc::inotify_add_watch(fd, path.as_ptr(), mask) } < 0 {
        return Err(io::Error::last_os_error());
    }
    register(file)
}

fn changed(mut file: &File) -> io::Result<()> {
    let mut buf = [0; 4096];
    let n = file.read(&mut buf)?;
    let mut data = &buf[..n];
    while let Some((header, rest)) =
        data.split_first_chunk::<{ size_of::<libc::inotify_event>() }>()
    {
        // SAFETY: one complete header of integer fields, possibly unaligned.
        let notice = unsafe {
            header
                .as_ptr()
                .cast::<libc::inotify_event>()
                .read_unaligned()
        };
        if notice.mask
            & (libc::IN_IGNORED | libc::IN_Q_OVERFLOW | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF)
            != 0
        {
            return Err(io::Error::other("evdev directory watch lost"));
        }
        data = rest
            .get(notice.len as usize..)
            .ok_or_else(|| io::Error::other("short inotify record"))?;
    }
    if n == 0 || !data.is_empty() {
        return Err(io::Error::other("incomplete evdev directory notification"));
    }
    Ok(())
}

type OpenDevice = fn(&Path) -> io::Result<Option<Device>>;
type Feed = BoxStream<'static, io::Result<(Arc<str>, RawFd, Option<Sample>)>>;

struct Monitor {
    dir: PathBuf,
    watch: AsyncFd<File>,
    open: OpenDevice,
    active: HashMap<PathBuf, u64>,
    feeds: SelectAll<Feed>,
    groups: HashMap<Arc<str>, Dedup>,
}

fn event_nodes(dir: &Path) -> io::Result<HashMap<PathBuf, u64>> {
    let mut nodes = HashMap::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(id) = name.as_encoded_bytes().strip_prefix(b"event")
            && !id.is_empty()
            && id.iter().all(u8::is_ascii_digit)
        {
            nodes.insert(entry.path(), entry.ino());
        }
    }
    Ok(nodes)
}

#[allow(dead_code)] // Included directly by tests/native_linux_suite.rs.
fn probe_in(dir: &Path, open: OpenDevice) -> io::Result<usize> {
    let mut count = 0usize;
    let mut has_escape = false;
    for path in event_nodes(dir)?.into_keys() {
        let Some(device) = open(&path)? else {
            continue;
        };
        count += 1;
        has_escape |= device.escape;
    }
    if !has_escape {
        return Err(io::Error::other("no verified evdev Escape key"));
    }
    Ok(count)
}

#[allow(dead_code)] // Included directly by tests/native_linux_suite.rs.
pub(super) fn probe() -> io::Result<usize> {
    probe_in(Path::new("/dev/input"), evdev)
}

impl Monitor {
    fn start(dir: &Path, open: OpenDevice) -> io::Result<Self> {
        let mut monitor = Self {
            dir: dir.into(),
            watch: watch(dir)?, // arm before the first snapshot
            open,
            active: HashMap::new(),
            feeds: SelectAll::new(),
            groups: HashMap::new(),
        };
        monitor.scan()?;
        Ok(monitor)
    }

    fn scan(&mut self) -> io::Result<()> {
        let nodes = event_nodes(&self.dir)?;
        // Even replacement at the same path requires new proof and resume.
        if self
            .active
            .iter()
            .any(|(path, ino)| nodes.get(path) != Some(ino))
        {
            return Err(io::Error::other("monitored evdev device removed"));
        }
        // Once the first scan succeeds, removing any feed is fatal above.
        let mut has_escape = !self.active.is_empty();
        for (path, ino) in nodes {
            if self.active.contains_key(&path) {
                continue;
            }
            let Some(device) = (self.open)(&path)? else {
                continue;
            };
            let file = register(device.file)?;
            let group = Arc::<str>::from(device.group);
            let buttons_only = device.buttons_only;
            has_escape |= device.escape;
            self.active.insert(path, ino);
            self.feeds.push(
                stream::try_unfold(
                    (file, group, (0., 0.)),
                    move |(file, group, mut motion)| async move {
                        let sample = file
                            .async_io(Interest::READABLE, |f| {
                                read_sample(f, buttons_only, &mut motion)
                            })
                            .await?;
                        let item = (group.clone(), file.as_raw_fd(), sample);
                        Ok(Some((item, (file, group, motion))))
                    },
                )
                .boxed(),
            );
        }
        if !has_escape {
            return Err(io::Error::other("no verified evdev Escape key"));
        }
        Ok(())
    }

    async fn next(&mut self) -> io::Result<InputEvent> {
        loop {
            tokio::select! {
                biased;
                result = self.watch.async_io(Interest::READABLE, changed) => {
                    result?;
                    self.scan()?;
                }
                item = self.feeds.next() => {
                    let (group, fd, sample) = item.ok_or_else(|| io::Error::other("evdev streams ended"))??;
                    if let Some(sample) = sample
                        && let Some(event) = self.groups.entry(group).or_default().accept(fd, sample)
                    {
                        return Ok(event);
                    }
                }
            }
        }
    }
}

fn monitor(dir: &Path, open: OpenDevice) -> Events {
    let monitor = Monitor::start(dir, open)
        .map_err(|e| DesktopError::Unavailable(format!("Wayland evdev: {e}")));
    // The first loss is terminal. Drop all fds before delivering the error so
    // the owner can revoke and release without a silent reconnect.
    stream::try_unfold(monitor, |state| async {
        let mut monitor = state?;
        let event = monitor
            .next()
            .await
            .map_err(|e| DesktopError::Backend(format!("Wayland evdev: {e}")))?;
        Ok(Some((event, Ok(monitor))))
    })
    .boxed()
}

tokio::task_local! {
    // At integration use WAYLAND_MONITOR.sync_scope(control.wayland_monitor, events).
    // Only stream construction is scoped. Missing settings never start a scan.
    pub(super) static WAYLAND_MONITOR: bool;
}

type Events = BoxStream<'static, Result<InputEvent, DesktopError>>;

fn when_enabled(start: impl FnOnce() -> Events) -> Events {
    if WAYLAND_MONITOR
        .try_with(|enabled| *enabled)
        .unwrap_or(false)
    {
        start()
    } else {
        stream::once(async { Err(DesktopError::Unavailable("Wayland monitor disabled".into())) })
            .boxed()
    }
}

#[allow(dead_code)] // Capture-only sessions do not start an intervention monitor.
pub(super) fn events() -> BoxStream<'static, Result<InputEvent, DesktopError>> {
    when_enabled(|| monitor(Path::new("/dev/input"), evdev))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_event(reader: impl Read) -> io::Result<Option<Sample>> {
        read_sample(reader, false, &mut (0., 0.))
    }

    pub(super) fn record(us: u64, ty: u16, code: u16, value: i32) -> Vec<u8> {
        let mut bytes = ((us / 1_000_000) as libc::c_long).to_ne_bytes().to_vec();
        bytes.extend(((us % 1_000_000) as libc::c_long).to_ne_bytes());
        bytes.extend(ty.to_ne_bytes());
        bytes.extend(code.to_ne_bytes());
        bytes.extend(value.to_ne_bytes());
        bytes
    }

    #[test]
    fn disabled_never_starts_directory_or_fd_io() {
        for enabled in [false, true] {
            let mut started = false;
            let _stream = WAYLAND_MONITOR.sync_scope(enabled, || {
                when_enabled(|| {
                    started = true;
                    stream::empty().boxed()
                })
            });
            assert_eq!(started, enabled);
        }
        drop(when_enabled(|| {
            panic!("the opt-in leaked out of its scope")
        }));
    }

    #[test]
    fn sysfs_bitmaps_follow_the_abi_and_reject_invalid_words() {
        for (width, raw) in [
            (32, "420 0 10000 0 0 0 0 0 0 0 2\n"),
            (64, "420\t10000 0 0 0 2\n"),
        ] {
            let keys = Bitmap::parse(raw, width).unwrap();
            for bit in [1, 0x110, 0x145, 0x14a] {
                assert!(keys.has(bit));
            }
            for bit in [0, 0x111, 0x146, 0x300] {
                assert!(!keys.has(bit));
            }
            for bad in ["", "  ", "xyz 2", "1 +2", "2 0x1", "10000000000000000"] {
                assert!(Bitmap::parse(bad, width).is_err());
            }
        }
        assert!(Bitmap::parse("100000000 2", 32).is_err());
        assert!(Bitmap::parse("100000000 2", 64).unwrap().has(96));
    }

    #[test]
    fn absolute_buttons_require_a_non_direct_clickpad() {
        let pad = |ev, keys, props| {
            let map = |s| Bitmap::parse(s, 64).unwrap();
            clickpad(&map(ev), &map(keys), &map(props))
        };
        let finger = "420 10000 0 0 0 0";
        let touch = "400 10000 0 0 0 0";
        assert!(pad("b", finger, "0"));
        assert!(pad("b", touch, "4"));
        assert!(!pad("b", finger, "6")); // direct input
        assert!(!pad("9", finger, "4")); // no EV_KEY
        assert!(!pad("3", finger, "4")); // no EV_ABS
        assert!(!pad("b", touch, "0"));
        assert!(!pad("b", "20 10000 0 0 0 0", "4")); // no touch
        assert!(!pad("b", "420 0 0 0 0 0", "4")); // no left button
    }

    #[test]
    fn physical_bus_and_sysfs_ancestry_must_agree_even_for_usb_named_echoes() {
        let usb = Path::new("/sys/devices/pci0000:00/usb1/1-2/1-2:1.0/input/input9");
        assert_eq!(
            source(usb, "0003", "USB Keyboard"),
            Some(InterventionSource::Evdev)
        );
        assert_eq!(source(usb, "0006", "USB Keyboard"), None);
        assert_eq!(source(usb, "", "USB Keyboard"), None);
        for name in ["Virtual Keyboard", "DeskDive Echo", "uinput", "Loopback"] {
            assert_eq!(source(usb, "0003", name), None);
        }
        for path in [
            "/sys/devices/virtual/input/input9",
            "/sys/devices/virtual/misc/uhid/usb1/input/input9",
            "/sys/devices/platform/vhci_hcd.0/usb1/input/input9",
            "/sys/devices/platform/dummy_hcd.0/usb1/input/input9",
            "/sys/devices/pci0000:00/virtio1/input/input9",
            "/tmp/usb1/input/input9",
        ] {
            assert_eq!(source(Path::new(path), "0003", "USB Keyboard"), None);
        }
    }

    #[test]
    fn opens_nonblocking_read_only_and_does_not_follow_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("event0");
        File::create(&file).unwrap();
        let fd = open_read_only(&file).unwrap();
        // SAFETY: Both queries take a live fd and no additional argument.
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        let fd_flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
        assert_eq!(flags & libc::O_ACCMODE, libc::O_RDONLY);
        assert_ne!(flags & libc::O_NONBLOCK, 0);
        assert_eq!(fd_flags, libc::FD_CLOEXEC);
        let alias = dir.path().join("event1");
        std::os::unix::fs::symlink(file, &alias).unwrap();
        assert!(open_read_only(&alias).is_err());
    }

    #[test]
    fn duplicate_interfaces_cannot_turn_one_escape_into_two_taps() {
        let mut keyboard = Dedup::default();
        let mut send = |feed, us, value| {
            let sample = read_event(record(us, 1, 1, value).as_slice())
                .unwrap()
                .unwrap();
            keyboard.accept(feed, sample).is_some()
        };
        assert!(send(4, 10_000, 1));
        assert!(!send(5, 10_100, 1));
        assert!(send(4, 11_000, 0));
        assert!(!send(5, 11_100, 0));
        assert!(send(4, 11_200, 1));
        assert!(!send(5, 11_100, 0)); // delayed copy of the first release
        assert!(send(4, 11_400, 0));
    }

    #[test]
    fn identical_motion_on_one_feed_is_real_but_a_mirrored_sample_is_not() {
        let mut mouse = Dedup::default();
        let report = || {
            let mut motion = (0., 0.);
            for (code, delta) in [(0, -1), (1, 2)] {
                assert!(
                    read_sample(record(100, 2, code, delta).as_slice(), false, &mut motion)
                        .unwrap()
                        .is_none()
                );
            }
            let sample = read_sample(record(100, 0, 0, 0).as_slice(), false, &mut motion)
                .unwrap()
                .unwrap();
            assert_eq!(sample.event.kind, InputKind::Motion { dx: -1., dy: 2. });
            assert_eq!(motion, (0., 0.));
            sample
        };
        assert!(mouse.accept(4, report()).is_some());
        assert!(mouse.accept(5, report()).is_none());
        assert!(mouse.accept(4, report()).is_some());
    }

    #[test]
    fn reports_pointer_and_f8_edges_without_exposing_typed_keys() {
        let kind = |ty, code, value| {
            read_event(record(1, ty, code, value).as_slice())
                .unwrap()
                .map(|s| s.event.kind)
        };
        assert_eq!(
            kind(1, 30, 1),
            Some(InputKind::Key {
                key: "Key".into(),
                pressed: true
            })
        );
        assert_eq!(
            kind(1, 66, 0),
            Some(InputKind::Key {
                key: "F8".into(),
                pressed: false
            })
        );
        assert_eq!(
            kind(1, 0x110, 1),
            Some(InputKind::Button {
                button: MouseButton::Left,
                pressed: true,
                on_overlay: false
            })
        );
        assert_eq!(kind(2, 0, -4), None);
        assert_eq!(kind(2, 1, 6), None);
        assert_eq!(kind(2, 8, -1), Some(InputKind::Scroll { delta: -1 }));
        assert_eq!(kind(0, 0, 0), None);
    }

    #[test]
    fn pure_ev_abs_multitouch_touchpad_is_ignored() {
        const EV_ABS: u16 = 3;
        let mut bytes = Vec::new();
        for (slot, x) in [(0, 120), (1, 360)] {
            bytes.extend(record(100, EV_ABS, 0x2f, slot)); // ABS_MT_SLOT
            bytes.extend(record(100, EV_ABS, 0x39, 10 + slot)); // ABS_MT_TRACKING_ID
            bytes.extend(record(100, EV_ABS, 0x35, x)); // ABS_MT_POSITION_X
            bytes.extend(record(100, EV_ABS, 0x36, 80)); // ABS_MT_POSITION_Y
        }
        // ABS_X and ABS_Y share their numeric codes with REL_X and REL_Y.
        bytes.extend(record(100, EV_ABS, 0, 120));
        bytes.extend(record(100, EV_ABS, 1, 80));
        let mut input = bytes.as_slice();
        while !input.is_empty() {
            assert!(read_event(&mut input).unwrap().is_none());
        }
    }

    #[test]
    fn eof_truncation_and_syn_dropped_are_monitor_loss() {
        for bytes in [vec![], vec![0; 5], record(0, 0, 3, 0)] {
            assert!(read_event(bytes.as_slice()).is_err());
        }
    }

    #[test]
    fn preserves_kernel_read_errors() {
        let dir = tempfile::tempdir().unwrap();
        let reader = File::open(dir.path()).unwrap();
        assert!(matches!(
            read_event(reader),
            Err(e) if e.raw_os_error() == Some(libc::EISDIR)
        ));
    }

    #[test]
    fn probe_in_counts_readable_devices_and_requires_escape_or_propagates_errors() {
        let dir = tempfile::tempdir().unwrap();
        File::create(dir.path().join("event0")).unwrap();
        File::create(dir.path().join("event1")).unwrap();
        File::create(dir.path().join("mouse0")).unwrap();

        let open = |path: &Path| {
            let file = File::open(path)?;
            Ok(Some(if path.ends_with("event0") {
                Device {
                    file,
                    group: "keyboard".into(),
                    escape: true,
                    buttons_only: false,
                }
            } else {
                Device {
                    file,
                    group: "clickpad".into(),
                    escape: false,
                    buttons_only: true,
                }
            }))
        };
        assert_eq!(probe_in(dir.path(), open).unwrap(), 2);

        fs::remove_file(dir.path().join("event0")).unwrap();
        let no_escape = probe_in(dir.path(), open).unwrap_err();
        assert!(
            no_escape
                .to_string()
                .contains("no verified evdev Escape key")
        );

        let denied = probe_in(dir.path(), |_| {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .unwrap_err();
        assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
    }

    #[tokio::test(start_paused = true)]
    async fn escape_edges_use_receipt_time_and_wrapping_kernel_intervals() {
        let t0 = u64::from(u32::MAX) * 1000 - 500;
        let mut bytes = record(t0, 1, 1, 1);
        bytes.extend(record(t0 + 20_000, 1, 1, 2));
        bytes.extend(record(t0 + 52_000, 1, 1, 0));
        let mut input = bytes.as_slice();
        let down = read_event(&mut input).unwrap().unwrap().event;
        assert_eq!(down.source, InputSource::Physical);
        assert_eq!(down.at, Instant::now());
        assert_eq!(
            down.kind,
            InputKind::Key {
                key: "Escape".into(),
                pressed: true
            }
        );
        assert!(read_event(&mut input).unwrap().is_none());
        tokio::time::advance(Duration::from_millis(220)).await;
        let up = read_event(&mut input).unwrap().unwrap().event;
        assert_eq!(
            up.kind,
            InputKind::Key {
                key: "Escape".into(),
                pressed: false
            }
        );
        assert_eq!(up.at - down.at, Duration::from_millis(220));
        assert_eq!(
            up.server_time_ms
                .unwrap()
                .wrapping_sub(down.server_time_ms.unwrap()),
            52
        );
    }
}
