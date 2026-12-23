//! The worker owns the sink and its lock. Publishers never wait for either.
use std::{
    fs::{self, File, TryLockError},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

use super::{
    LogFormat,
    record::{LINE_BYTES, Record},
    redact,
};
use crate::private_fs;

const CAPACITY: usize = 256;
const REPORT_INTERVAL: Duration = Duration::from_secs(10);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
// Leave scheduling headroom inside the 250 ms process shutdown budget.
const DRAIN: Duration = Duration::from_millis(200);

#[derive(Default)]
struct State {
    closing: AtomicBool,
    dropped_count: AtomicU64,
    omitted_fields: AtomicU64,
    finished: Mutex<bool>,
    completion: Condvar,
}

#[derive(Clone)]
pub(super) struct Queue {
    sender: SyncSender<Option<Record>>,
    state: Arc<State>,
}

impl Queue {
    pub fn closed(&self) -> bool {
        self.state.closing.load(Ordering::Acquire)
    }

    pub fn omitted(&self, count: u32) {
        if count != 0 {
            self.state
                .omitted_fields
                .fetch_add(count.into(), Ordering::Relaxed);
        }
    }

    pub fn publish(&self, record: Record) {
        self.omitted(record.fields.omitted);
        if self.sender.try_send(Some(record)).is_err() {
            self.state.dropped_count.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub(super) struct Worker(Queue);

impl Drop for Worker {
    fn drop(&mut self) {
        let state = &self.0.state;
        state.closing.store(true, Ordering::Release);
        // Wake an idle receiver. A full queue already guarantees a wakeup.
        let _ = self.0.sender.try_send(None);
        let finished = state.finished.lock().unwrap();
        let _ = state
            .completion
            .wait_timeout_while(finished, DRAIN, |done| !*done);
    }
}

pub(super) fn start(
    path: Option<&Path>,
    limit: u64,
    format: LogFormat,
) -> io::Result<(Queue, Worker)> {
    match path {
        Some(path) if limit > 0 => spawn(RotatingFile::open(path, limit)?, format),
        _ => spawn(io::stderr(), format),
    }
}

fn spawn(sink: impl Write + Send + 'static, format: LogFormat) -> io::Result<(Queue, Worker)> {
    let (sender, receiver) = mpsc::sync_channel(CAPACITY);
    let state = Arc::new(State::default());
    let queue = Queue {
        sender,
        state: state.clone(),
    };
    // Intentionally detach. A blocked OS write cannot hold up execution cleanup.
    thread::Builder::new()
        .name("deskdive-log".into())
        .spawn(move || {
            lower_priority();
            run(sink, format, receiver, &state);
            // The file and sibling lock have both been released before notification.
            *state.finished.lock().unwrap() = true;
            state.completion.notify_one();
        })?;
    Ok((queue.clone(), Worker(queue)))
}

fn lower_priority() {
    #[cfg(target_os = "linux")]
    // SAFETY: On Linux PRIO_PROCESS with who=0 controls the calling thread.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
    #[cfg(target_os = "macos")]
    // SAFETY: The calling pthread accepts a background class and relative priority 0.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0);
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        // SAFETY: The pseudo-handle is valid for this thread and needs no CloseHandle.
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
    }
}

fn run(mut sink: impl Write, format: LogFormat, receiver: Receiver<Option<Record>>, state: &State) {
    let home = std::env::home_dir()
        .and_then(|p| p.into_os_string().into_string().ok())
        .unwrap_or_default();
    let mut output = Output {
        sink: &mut sink,
        format,
        home: home.trim_end_matches(['/', '\\']),
        retry_at: None,
    };
    let mut next_report = Instant::now() + REPORT_INTERVAL;
    loop {
        let timeout = if state.closing.load(Ordering::Acquire) {
            Duration::ZERO
        } else {
            next_report.saturating_duration_since(Instant::now())
        };
        match receiver.recv_timeout(timeout) {
            Ok(Some(record)) => {
                if !output.write(&record, state) {
                    state.dropped_count.fetch_add(1, Ordering::Relaxed);
                }
            }
            Ok(None) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout)
                if timeout.is_zero() && state.closing.load(Ordering::Acquire) =>
            {
                break;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        if Instant::now() >= next_report {
            output.report(state);
            next_report = Instant::now() + REPORT_INTERVAL;
        }
    }
    output.report(state);
    let _ = sink.flush();
}

struct Output<'a> {
    sink: &'a mut dyn Write,
    format: LogFormat,
    home: &'a str,
    retry_at: Option<Instant>,
}

impl Output<'_> {
    fn write(&mut self, record: &Record, state: &State) -> bool {
        if self
            .retry_at
            .is_some_and(|deadline| Instant::now() < deadline)
        {
            return false;
        }
        let (line, omitted) = redact::render(record, self.format, self.home);
        if omitted > 0 {
            state.omitted_fields.fetch_add(omitted, Ordering::Relaxed);
        }
        if self.sink.write_all(&line).is_err() {
            self.retry_at = Some(Instant::now() + RETRY_INTERVAL);
            return false;
        }
        self.retry_at = None;
        true
    }

    fn report(&mut self, state: &State) {
        for (name, counter) in [
            ("log_dropped", &state.dropped_count),
            ("omitted_fields", &state.omitted_fields),
        ] {
            let n = counter.swap(0, Ordering::Relaxed);
            if n != 0 && !self.write(&Record::summary(name, n), state) {
                counter.fetch_add(n, Ordering::Relaxed);
            }
        }
    }
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

struct RotatingFile {
    path: PathBuf,
    limit: u64,
    len: u64,
    active: Option<File>,
    _lock: File,
}

impl RotatingFile {
    fn open(path: &Path, limit: u64) -> io::Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
            && private_fs::reject_link(parent)?.is_none()
        {
            private_fs::create_private_dir(parent)?;
        }
        let lock = private_fs::append_private_upgrading(&sibling(path, ".lock"))?;
        lock.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => io::Error::from(io::ErrorKind::AddrInUse),
            TryLockError::Error(e) => e,
        })?;
        let mut file = Self {
            path: path.to_owned(),
            limit,
            len: 0,
            active: None,
            _lock: lock,
        };
        file.reopen()?;
        Ok(file)
    }

    fn reopen(&mut self) -> io::Result<()> {
        let mut active = private_fs::append_private_upgrading(&self.path)?;
        self.len = active.metadata()?.len();
        if self.len > 0 {
            let mut last = [0];
            active.seek(SeekFrom::End(-1))?;
            active.read_exact(&mut last)?;
            // A prior crash may have left a partial frame. Never concatenate it with a new one.
            if last[0] != b'\n' {
                self.len = self.limit;
            }
        }
        self.active = Some(active);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.flush()?;
        drop(self.active.take());
        let previous = sibling(&self.path, ".1");
        // Validate both directory entries again before replacing the old generation.
        open_existing(&previous)?;
        private_fs::open_private_upgrading(&self.path)?;
        fs::rename(&self.path, previous)?;
        self.active = Some(private_fs::create_private(&self.path)?);
        self.len = 0;
        Ok(())
    }
}

impl Write for RotatingFile {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        if line.len() as u64 > self.limit {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if self.active.is_none() {
            self.reopen()?;
        }
        if self.len > self.limit - line.len() as u64 {
            self.rotate()?;
        }
        if let Err(err) = self.active.as_mut().unwrap().write_all(line) {
            // Recheck the actual length after a possible partial write.
            self.active = None;
            return Err(err);
        }
        self.len += line.len() as u64;
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.active.as_mut().map_or(Ok(()), Write::flush)
    }
}

fn open_existing(path: &Path) -> io::Result<Option<File>> {
    match private_fs::open_private_upgrading(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
type FileIdentity = (u64, u64);
#[cfg(windows)]
type FileIdentity = (u32, u32, u32);

fn file_identity(file: &File) -> io::Result<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        Ok((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `file` owns a valid handle for the duration of this call.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    }
}

/// Read the newest complete frames in chronological order, without taking a writer lock.
pub fn tail(path: &Path, limit: usize) -> io::Result<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    tail_from(path, open_existing(path)?, limit)
}

fn tail_from(path: &Path, mut active: Option<File>, limit: usize) -> io::Result<Vec<String>> {
    let mut lines = Vec::new();
    for attempt in 0..2 {
        lines.clear();
        let initial = active.as_ref().map(file_identity).transpose()?;
        if let Some(file) = active.take() {
            read_backwards(file, limit, &mut lines)?;
        }
        // Pin the previous generation before rechecking the active name. If two
        // rotations race the read, keep only the second active snapshot to avoid duplicates.
        let previous = if lines.len() < limit {
            open_existing(&sibling(path, ".1"))
        } else {
            Ok(None)
        };
        let current = open_existing(path)?;
        let after = current.as_ref().map(file_identity).transpose()?;
        if initial == after {
            if let Some(file) = previous? {
                read_backwards(file, limit, &mut lines)?;
            }
            break;
        }
        if attempt == 0 {
            active = current;
        }
    }
    lines.reverse();
    Ok(lines)
}

fn read_backwards(mut file: File, limit: usize, lines: &mut Vec<String>) -> io::Result<()> {
    let mut end = file.metadata()?.len();
    let mut block = [0; 8192];
    let mut reversed = Vec::new();
    let mut complete = false;
    while end != 0 {
        let n = end.min(block.len() as u64) as usize;
        end -= n as u64;
        file.seek(SeekFrom::Start(end))?;
        file.read_exact(&mut block[..n])?;
        for &byte in block[..n].iter().rev() {
            if byte == b'\n' {
                if complete {
                    push_line(&mut reversed, lines);
                    if lines.len() == limit {
                        return Ok(());
                    }
                }
                complete = true;
            } else if complete && reversed.len() < LINE_BYTES {
                reversed.push(byte);
            }
        }
    }
    if complete {
        push_line(&mut reversed, lines);
    }
    Ok(())
}

fn push_line(reversed: &mut Vec<u8>, lines: &mut Vec<String>) {
    if reversed.len() < LINE_BYTES {
        reversed.reverse();
        if reversed.last() == Some(&b'\r') {
            reversed.pop();
        }
        if let Ok(s) = str::from_utf8(reversed) {
            lines.push(s.to_owned());
        }
    }
    reversed.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::Guard;

    #[test]
    fn rotation_keeps_exactly_two_private_generations_and_lock() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("run").join("daemon.log");
        let mut file = RotatingFile::open(&path, 4096)?;
        assert!(
            matches!(RotatingFile::open(&path, 4096), Err(e) if e.kind() == io::ErrorKind::AddrInUse)
        );
        for i in 0..5 {
            writeln!(file, "{i}{}", "x".repeat(2046))?;
        }
        let prev = sibling(&path, ".1");
        assert_eq!(prev.metadata()?.len(), 4096);
        assert_eq!(path.metadata()?.len(), 2048);
        assert!(!sibling(&path, ".2").exists());
        for p in [&path, &prev, &sibling(&path, ".lock")] {
            private_fs::verify_private(&private_fs::open_private(p)?, true)?;
        }
        // Tail remains available while the writer owns the lock.
        assert_eq!(
            tail(&path, 200)?
                .iter()
                .map(|s| s.as_bytes()[0])
                .collect::<Vec<_>>(),
            b"234"
        );
        assert_eq!(tail(&path, 2)?[0].as_bytes()[0], b'3');
        drop(file);
        RotatingFile::open(&path, 4096)?.write_all(b"last\n")?;
        assert_eq!(tail(&path, 1)?, ["last"]);
        Ok(())
    }

    #[test]
    fn failed_rotation_stops_growth_and_retries_on_schedule() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("active");
        let previous = sibling(&path, ".1");
        let mut file = RotatingFile::open(&path, 4096)?;
        file.write_all(format!("{}\n", "x".repeat(4095)).as_bytes())?;
        fs::create_dir(&previous)?;
        let state = State::default();
        let mut output = Output {
            sink: &mut file,
            format: LogFormat::Text,
            home: "",
            retry_at: None,
        };
        state.dropped_count.store(2, Ordering::Relaxed);
        output.report(&state);
        assert_eq!(path.metadata()?.len(), 4096);
        fs::remove_dir(&previous)?;
        output.report(&state);
        assert_eq!(state.dropped_count.load(Ordering::Relaxed), 2);
        assert_eq!(path.metadata()?.len(), 4096);
        output.retry_at = Some(Instant::now());
        output.report(&state);
        assert_eq!(state.dropped_count.load(Ordering::Relaxed), 0);
        assert_eq!(previous.metadata()?.len(), 4096);
        assert!(tail(&path, 1)?[0].ends_with("log_dropped count=2"));
        Ok(())
    }

    #[test]
    fn tail_skips_partials_in_both_generations_and_reads_across_blocks() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("missing");
        assert!(tail(&path, 200)?.is_empty());
        assert_eq!(dir.path().read_dir()?.count(), 0);
        private_fs::create_private(&sibling(&path, ".1"))?
            .write_all(b"old\nprevious\r\nunfinished")?;
        assert_eq!(tail(&path, 1)?, ["previous"]);
        let mut active = private_fs::create_private(&path)?;
        let mut expected = vec!["previous".to_string()];
        for i in 0..4 {
            let text = format!("{i}{}", "漢".repeat(1300));
            writeln!(active, "{text}")?;
            expected.push(text);
        }
        active.write_all(b"partial")?;
        assert_eq!(tail(&path, 5)?, expected);
        assert!(tail(&path, 0)?.is_empty());
        assert!(!sibling(&path, ".lock").exists());
        drop(active);
        RotatingFile::open(&path, 65536)?.write_all(b"recovered\n")?;
        assert_eq!(tail(&path, 2)?, [&expected[4], "recovered"]);
        Ok(())
    }

    #[test]
    fn tail_retries_when_the_open_active_handle_becomes_previous() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("daemon.log");
        let mut writer = RotatingFile::open(&path, 4096)?;
        writer.write_all(b"first\n")?;
        let before = open_existing(&path)?;
        writer.rotate()?;
        writer.write_all(b"second\n")?;
        assert_eq!(tail_from(&path, before, 200)?, ["first", "second"]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn links_and_public_files_are_refused() -> io::Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("target");
        private_fs::create_private(&target)?.write_all(b"original\n")?;
        let path = dir.path().join("log");
        symlink(&target, &path)?;
        assert!(tail(&path, 1).is_err());
        assert!(RotatingFile::open(&path, 4096).is_err());
        let other = dir.path().join("other");
        symlink(&target, sibling(&other, ".lock"))?;
        assert!(RotatingFile::open(&other, 4096).is_err());
        assert!(!other.exists());
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
        assert!(RotatingFile::open(&target, 4096).is_err());
        assert!(tail(&target, 1).is_err());
        assert_eq!(fs::read(target)?, b"original\n");
        Ok(())
    }

    struct Stalled {
        entered: Option<mpsc::Sender<()>>,
        resume: Receiver<()>,
        lines: mpsc::Sender<String>,
    }

    impl Write for Stalled {
        fn write(&mut self, line: &[u8]) -> io::Result<usize> {
            if let Some(entered) = self.entered.take() {
                assert_eq!(thread::current().name(), Some("deskdive-log"));
                entered.send(()).unwrap();
                self.resume.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            self.lines
                .send(str::from_utf8(line).unwrap().to_string())
                .unwrap();
            Ok(line.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn stalled_worker_drops_newest_and_shutdown_detaches_within_budget() -> io::Result<()> {
        let (entered, ready) = mpsc::channel();
        let (resume, gate) = mpsc::channel();
        let (lines, received) = mpsc::channel();
        let (queue, worker) = spawn(
            Stalled {
                entered: Some(entered),
                resume: gate,
                lines,
            },
            LogFormat::Text,
        )?;
        let guard = Guard {
            worker,
            warning: None,
        };
        queue.publish(Record::summary("started", 0));
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        for i in 1..=256 {
            queue.publish(Record::summary("accepted", i));
        }
        for i in 1..=5 {
            queue.publish(Record::summary("discarded", i));
        }
        queue.omitted(3);
        assert_eq!(queue.state.dropped_count.load(Ordering::Relaxed), 5);
        let start = Instant::now();
        guard.shutdown();
        let elapsed = start.elapsed();
        assert!(
            elapsed <= Duration::from_millis(1000),
            "drain took {elapsed:?}"
        );
        assert!(queue.closed());
        assert!(!*queue.state.finished.lock().unwrap());
        resume.send(()).unwrap();
        let (finished, _) = queue
            .state
            .completion
            .wait_timeout_while(
                queue.state.finished.lock().unwrap(),
                Duration::from_secs(2),
                |done| !*done,
            )
            .unwrap();
        assert!(*finished);
        let output: Vec<_> = received.try_iter().collect();
        assert_eq!(output.len(), 259);
        assert!(output[256].ends_with("accepted count=256\n"));
        assert!(output[257].ends_with("log_dropped count=5\n"));
        assert!(output[258].ends_with("omitted_fields count=3\n"));
        Ok(())
    }
}
