//! Each mode gets its own real process-global subscriber and private sinks.
use deskdive::logging::{self, Guard, LogFormat, LogOverrides, LoggingSettings, ProcessRole};
use serde_json::Value;
use std::{
    fs, io,
    path::Path,
    process::{Output, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const ROLE: &str = "DESKDIVE_C3_WORKER";
const LIMIT: u64 = 16_384;
const EVENTS: u64 = 100_000;

pub fn worker() -> Option<String> {
    std::env::var(ROLE).ok()
}

pub async fn child(test: &str, role: &str, deadline: Duration) -> Output {
    // Keep the steady-state queue independent of host disk writeback.
    // The storage probes and the real crash queue retain disk-backed roots.
    let matrix = matches!(role, "warn" | "trace");
    let dir = if matrix && cfg!(target_os = "linux") && Path::new("/dev/shm").is_dir() {
        tempfile::tempdir_in("/dev/shm").unwrap()
    } else {
        tempfile::tempdir().unwrap()
    };
    let task = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(ROLE, role)
        .env("TMPDIR", dir.path())
        .env("HOME", dir.path())
        .env("USERPROFILE", dir.path())
        .env_remove("RUST_LOG")
        .env_remove("DESKDIVE_SESSION")
        .env_remove("DESKDIVE_DAEMON_BOOTSTRAP")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(deadline, task)
        .await
        .expect("stress subprocess timeout")
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        if role == "exit" {
            out.status.code() == Some(37)
        } else {
            out.status.success() && stdout.contains("1 passed")
        },
        "{role}: {}\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    for line in stdout.lines() {
        if let Some((_, report)) = line.split_once("C3 ") {
            println!("{report}");
        }
    }
    out
}

pub fn install(level: &str, file: &Path, max_file_bytes: u64) -> Guard {
    let hook = std::panic::take_hook();
    let guard = logging::install(
        &LoggingSettings {
            level: level.into(),
            format: LogFormat::Jsonl,
            max_file_bytes,
            file: None,
        },
        &LogOverrides {
            file: Some(file.to_owned()),
            ..Default::default()
        },
        ProcessRole::Daemon,
    )
    .unwrap();
    std::panic::set_hook(hook);
    guard
}

pub fn drain(guard: Guard) -> u128 {
    let start = Instant::now();
    guard.shutdown();
    let elapsed = start.elapsed();
    assert!(
        elapsed <= Duration::from_millis(1000),
        "log drain {elapsed:?}"
    );
    elapsed.as_micros()
}

// Shutdown has a bounded wait and can detach a worker in an OS write.
// Acquire the writer's own lock before inspecting final files. The parent
// enforces the separate storage deadline even if this lock never clears.
fn finish_storage(guard: Guard, path: &Path) -> u128 {
    let drain_us = drain(guard);
    let start = Instant::now();
    let lock = fs::File::open(path.with_extension("lock")).unwrap();
    lock.lock().unwrap();
    println!(
        "C3 storage_after_shutdown_us={}",
        start.elapsed().as_micros()
    );
    drain_us
}

#[cfg(target_os = "linux")]
pub fn rss_kib(pid: u32) -> u64 {
    proc_kib(pid, "VmRSS:")
}

#[cfg(target_os = "linux")]
fn proc_kib(pid: u32, field: &str) -> u64 {
    fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix(field))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

fn emit(i: u64) {
    tracing::trace!(name:"stress", target:"deskdive::logging", index=i, phase="flood");
}

pub fn current_rss() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        Some(rss_kib(std::process::id()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

pub fn assert_saturation(path: &Path, position: usize) {
    // The first record anchors the sample across rotation. Require loss
    // specifically in the last queue's worth just before physical takeover.
    let mut first = None;
    let mut at_edge = 0;
    for line in logging::tail(path, 8192).unwrap() {
        if !line.contains("\"backpressure\"") {
            continue;
        }
        let record: Value = serde_json::from_str(&line).unwrap();
        if record["fields"]["position"] == position {
            let index = record["fields"]["index"].as_u64().unwrap();
            first.get_or_insert(index);
            if index >= 4096 - 256 {
                at_edge += 1;
            }
        }
    }
    assert_eq!(first, Some(0), "lost the start of the saturation sample");
    assert!(at_edge < 256, "queue was draining at producer speed");
}

pub fn check_drops(stderr: &[u8]) {
    let mut accepted = 0;
    let mut dropped = 0;
    for line in std::str::from_utf8(stderr).unwrap().lines() {
        let v: Value = serde_json::from_str(line).unwrap();
        match v["name"].as_str().unwrap() {
            "stress" => {
                let index = v["fields"]["index"].as_u64().unwrap();
                if accepted < 256 {
                    assert_eq!(index, accepted);
                } else {
                    assert!(
                        (256..EVENTS).contains(&index),
                        "unexpected 257th index {index}"
                    );
                }
                accepted += 1;
            }
            "log_dropped" => dropped += v["fields"]["count"].as_u64().unwrap(),
            other => panic!("unexpected log {other}"),
        }
    }
    // 256 queued plus at most one already taken by the blocked worker.
    assert!(
        (256..=257).contains(&accepted),
        "expected 256..=257 accepted, got accepted={accepted} dropped={dropped}"
    );
    assert!(dropped > 0);
    assert_eq!(accepted + dropped, EVENTS);
    println!("flood events={EVENTS} accepted={accepted} dropped={dropped}");
}

fn sizes(path: &Path) -> [u64; 2] {
    [path.to_owned(), path.with_extension("1")].map(|name| match fs::metadata(name) {
        Ok(meta) => {
            assert!(meta.len() <= LIMIT);
            meta.len()
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => panic!("{e}"),
    })
}

fn tail(path: &Path) -> usize {
    let lines = logging::tail(path, 200).unwrap();
    assert!(lines.len() <= 200);
    let mut prev = None;
    for line in &lines {
        let event: Value = serde_json::from_str(line).expect("torn record");
        if event["name"] == "log_dropped" {
            continue;
        }
        assert_eq!(event["name"], "stress");
        let index = event["fields"]["index"].as_u64().unwrap();
        assert!(prev.is_none_or(|p| p < index));
        prev = Some(index);
    }
    lines.len()
}

pub fn logging_case(role: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("active");
    let diskless = matches!(role, "flood" | "exit");
    let guard = install("trace", &path, if diskless { 0 } else { LIMIT });
    #[cfg(target_os = "linux")]
    let baseline = rss_kib(std::process::id());
    let before = Instant::now();
    match role {
        "flood" => {
            let stall = io::stderr().lock();
            let (tx, rx) = mpsc::channel();
            let producer = thread::spawn(move || {
                for i in 0..EVENTS {
                    emit(i);
                }
                tx.send(()).unwrap();
            });
            // The worker cannot make progress before this acknowledgment.
            rx.recv_timeout(Duration::from_secs(5))
                .expect("producer waited for the sink");
            producer.join().unwrap();
            let publish_us = before.elapsed().as_micros();
            drop(stall);
            let drain_us = drain(guard);
            if drain_us >= 190_000 {
                // On contended VMs, shutdown may detach before the low-priority
                // worker finishes flushing the 256 queued lines and drop summary.
                thread::sleep(Duration::from_secs(2));
            }
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
            println!("C3 stalled publish_us={publish_us} drain_us={drain_us} files=0");
        }
        "exit" => {
            let stall = io::stderr().lock();
            emit(0);
            let drain_us = drain(guard);
            drop(stall);
            println!("C3 blocked_shutdown_us={drain_us} exit=37");
            std::process::exit(37);
        }
        "rotate" => {
            let done = AtomicBool::new(false);
            let (ready, rotated) = mpsc::channel();
            let (reads, mut peak) = thread::scope(|scope| {
                let reader = scope.spawn(|| {
                    let mut observed = false;
                    let mut reads = 0;
                    let mut peak = [0; 2];
                    while !done.load(Ordering::Acquire)
                        && before.elapsed() < Duration::from_secs(10)
                    {
                        let bytes = sizes(&path);
                        for n in 0..2 {
                            peak[n] = peak[n].max(bytes[n]);
                        }
                        if tail(&path) > 0 {
                            reads += 1;
                            if bytes[1] > 0 && !observed {
                                ready.send(()).unwrap();
                                observed = true;
                            }
                        }
                        thread::yield_now();
                    }
                    (reads, peak)
                });
                for i in 0..EVENTS {
                    if i == EVENTS / 2 {
                        rotated
                            .recv_timeout(Duration::from_secs(5))
                            .expect("no concurrent rotation");
                    }
                    emit(i);
                }
                let publish_us = before.elapsed().as_micros();
                let drain_us = finish_storage(guard, &path);
                done.store(true, Ordering::Release);
                println!("C3 rotating publish_us={publish_us} drain_us={drain_us}");
                reader.join().unwrap()
            });
            let final_bytes = sizes(&path);
            for n in 0..2 {
                peak[n] = peak[n].max(final_bytes[n]);
            }
            assert!(reads > 0 && peak[1] > 0 && final_bytes.iter().all(|&n| n > 0));
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
            assert!(!path.with_extension("2").exists());
            assert!(tail(&path) > 0);
            let mut dropped = 0;
            for name in [&path, &path.with_extension("1")] {
                let raw = fs::read(name).unwrap();
                assert_eq!(raw.last(), Some(&b'\n'));
                for line in std::str::from_utf8(&raw).unwrap().lines() {
                    let record = serde_json::from_str::<Value>(line).unwrap();
                    if record["name"] == "log_dropped" {
                        dropped += record["fields"]["count"].as_u64().unwrap();
                    }
                }
            }
            println!(
                "C3 rotation reads={reads} peak_bytes={peak:?} final_bytes={final_bytes:?} limit={LIMIT} reported_drops={dropped}"
            );
        }
        "rename" => {
            // Keep the file writable but deny rename in the containing directory.
            // Privileged users can bypass directory mode bits. In that case
            // prevent replacement by occupying the destination with a directory.
            let previous = path.with_extension("1");
            let permissions = dir.path().metadata().unwrap().permissions();
            #[cfg(unix)]
            let denied = {
                use std::os::unix::fs::PermissionsExt;
                let probe = dir.path().join("probe");
                fs::write(&probe, []).unwrap();
                fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
                match fs::rename(&probe, dir.path().join("renamed")) {
                    Ok(()) => false,
                    Err(e) => {
                        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
                        true
                    }
                }
            };
            #[cfg(not(unix))]
            let denied = false;
            if !denied {
                fs::create_dir(&previous).unwrap();
            }
            for i in 0..EVENTS {
                emit(i);
            }
            let drain_us = finish_storage(guard, &path);
            fs::set_permissions(dir.path(), permissions).unwrap();
            let bytes = fs::metadata(&path).unwrap().len();
            assert!((LIMIT - 512..=LIMIT).contains(&bytes));
            assert!(if denied {
                !previous.exists()
            } else {
                previous.is_dir()
            });
            println!("C3 rename_failure denied={denied} bytes={bytes} drain_us={drain_us}");
        }
        _ => unreachable!(),
    }
    #[cfg(target_os = "linux")]
    println!(
        "C3 {role} baseline_kib={baseline} peak_rss_kib={}",
        proc_kib(std::process::id(), "VmHWM:")
    );
}
