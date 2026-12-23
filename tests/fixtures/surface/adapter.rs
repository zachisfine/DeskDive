//! A process-backed, deterministic external framebuffer. The child speaks the
//! adapter's actual length-prefixed MessagePack protocol on stdio. A separate
//! fixture-only plan file controls its virtual clock and injected failures;
//! nothing in that file is sent to Owner as an operation.
use super::WAIT;
use deskdive::{
    config::ExternalSurfaceSettings,
    control::{HeldInputState, HeldInputs, RefusalCode, StepRef},
    desktop::{
        Capabilities, CaptureRequest, DesktopBackend, DesktopError, InputEvent, Observation,
        Primitive, Receipt, Rect, ViewRegion,
    },
    host::SurfaceCapabilities,
    surface::{
        ApplicationDisposition, GestureSet, SurfaceBinding, SurfaceBindingRef, SurfaceGesture,
        SurfaceKind,
        external::{
            AdapterDesktop, AdapterMessage, AdapterSettlement, Dispatch, ExternalActuator,
            ExternalSurface, RuntimeMessage,
        },
        frame::{
            FrameAck, FrameFormat, FrameMetadata, FrameSequence, LocalFrame, MAX_METADATA_BYTES,
        },
    },
};
use futures::{future::BoxFuture, stream::BoxStream};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

pub const WIDTH: u32 = 1440;
pub const HEIGHT: u32 = 16;
// The external framebuffer has no focused text field to verify.
pub const HOLD_KEY: &str = "f2";
pub const BOUNDS: Rect = Rect {
    x: -240,
    y: -32,
    width: WIDTH,
    height: HEIGHT,
};

pub fn regions(three: bool) -> Vec<ViewRegion> {
    let mut tiles = vec![
        ViewRegion {
            id: "left".into(),
            x: 0,
            y: 0,
            w: 720,
            h: HEIGHT,
            source_width: 1280,
            source_height: 96,
        },
        ViewRegion {
            id: "right".into(),
            x: 720,
            y: 0,
            w: 720,
            h: if three { HEIGHT / 2 } else { HEIGHT },
            source_width: 1920,
            source_height: 144,
        },
    ];
    if three {
        tiles.push(ViewRegion {
            id: "lower".into(),
            x: 720,
            y: HEIGHT / 2,
            w: 720,
            h: HEIGHT / 2,
            source_width: 960,
            source_height: 80,
        });
    }
    tiles
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fault {
    #[default]
    Normal,
    DelayedReply,
    DroppedReply,
    DuplicateReply,
    ReorderedReply,
    PendingPress,
    Held,
    Releasing,
    FailedRelease,
    Disconnect,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Plan {
    pub now_ms: u64,
    pub format: FrameFormat,
    pub three_regions: bool,
    pub layout_revision: u64,
    pub repeat_base: Option<u64>,
    pub fault: Fault,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            now_ms: 0,
            format: FrameFormat::Rgb3,
            three_regions: false,
            layout_revision: 1,
            repeat_base: None,
            fault: Fault::Normal,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Entry {
    pub event: String,
    pub now_ms: u64,
    pub step: Option<StepRef>,
    pub pid: u32,
}

/// The test executable supplies the helper without a new build target or any
/// optional interpreter dependency. Redirect libtest chatter away from stdio;
/// the child writes binary protocol records to its redirected stderr.
pub fn worker_command(directory: &Path, case: &str) -> (String, Vec<String>) {
    let exe_path = std::env::current_exe().unwrap();
    let dir = directory.to_string_lossy().into_owned();
    #[cfg(unix)]
    {
        let exe = exe_path.to_string_lossy().into_owned();
        (
            "/bin/sh".into(),
            vec![
                "-c".into(),
                "DESKDIVE_FIXTURE_DIR=\"$2\" DESKDIVE_FIXTURE_CASE=\"$3\" exec \"$1\" --exact fixtures::adapter::wire_worker --ignored --nocapture 2>&1 1>/dev/null".into(),
                "fixture".into(),
                exe,
                dir,
                case.into(),
            ],
        )
    }
    #[cfg(windows)]
    {
        let exe_dir = exe_path.parent().unwrap().to_string_lossy().into_owned();
        let exe_name = exe_path.file_name().unwrap().to_string_lossy().into_owned();
        let cmd = std::env::var_os("ComSpec")
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_else(|| "cmd.exe".into());
        (
            cmd,
            vec![
                "/D".into(),
                "/C".into(),
                format!(
                    "set DESKDIVE_FIXTURE_DIR={dir}&&set DESKDIVE_FIXTURE_CASE={case}&&cd /d {exe_dir}&&.\\{exe_name} --exact fixtures::adapter::wire_worker --ignored --nocapture 2>&1 1>NUL"
                ),
            ],
        )
    }
}

pub struct WireAdapter {
    pub desktop: Arc<ExternalProbe>,
    pub settings: ExternalSurfaceSettings,
    dir: tempfile::TempDir,
}

impl WireAdapter {
    pub async fn launch(plan: Plan, allow_control: bool, allow_text: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        write_plan(dir.path(), &plan);
        let (program, args) = worker_command(dir.path(), "adapter");
        let settings = ExternalSurfaceSettings {
            program,
            args,
            allow_control,
            allow_text,
        };
        let target = File::create(dir.path().join("target.lock")).unwrap();
        let backend = AdapterDesktop::launch(&settings, 250, target)
            .await
            .expect("real adapter handshake");
        let desktop = Arc::new(ExternalProbe {
            backend,
            native_attempts: AtomicUsize::new(0),
        });
        Self {
            desktop,
            settings,
            dir,
        }
    }

    pub fn plan(&self, plan: &Plan) {
        write_plan(self.dir.path(), plan);
    }

    pub fn entries(&self) -> Vec<Entry> {
        entries(self.dir.path())
    }

    pub fn count(&self, event: &str) -> usize {
        self.entries().iter().filter(|e| e.event == event).count()
    }

    pub async fn wait(&self, event: &str) {
        tokio::time::timeout(WAIT, async {
            while self.count(event) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            let entries: Vec<_> = self
                .entries()
                .into_iter()
                .filter(|e| e.event != "heartbeat")
                .collect();
            panic!(
                "adapter event {event:?} missing; live={}, journal={entries:?}",
                self.desktop.capabilities().capture
            )
        });
    }
}

fn write_plan(dir: &Path, plan: &Plan) {
    let temporary = dir.join("plan.tmp");
    std::fs::write(&temporary, serde_json::to_vec(plan).unwrap()).unwrap();
    std::fs::rename(temporary, dir.join("plan.json")).unwrap();
}

pub fn entries(dir: &Path) -> Vec<Entry> {
    std::fs::read_to_string(dir.join("journal.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn log(dir: &Path, event: &str, now_ms: u64, step: Option<StepRef>) {
    let entry = Entry {
        event: event.into(),
        now_ms,
        step,
        pid: std::process::id(),
    };
    let mut bytes = serde_json::to_vec(&entry).unwrap();
    bytes.push(b'\n');
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join("journal.jsonl"))
        .unwrap()
        .write_all(&bytes)
        .unwrap();
}

/// Monitor the actual backend's native entry point. The only actuator supplied
/// to Owner is AdapterDesktop's ExternalActuator, with no native OS access.
pub struct ExternalProbe {
    backend: Arc<AdapterDesktop>,
    native_attempts: AtomicUsize,
}
impl ExternalProbe {
    pub fn native_attempts(&self) -> usize {
        self.native_attempts.load(Ordering::SeqCst)
    }
}
impl DesktopBackend for ExternalProbe {
    fn binding(&self) -> SurfaceBinding {
        self.backend.binding()
    }
    fn external(&self) -> Option<(&ExternalSurface, &dyn ExternalActuator)> {
        self.backend.external()
    }
    fn source_revision(&self, id: u64) -> u64 {
        self.backend.source_revision(id)
    }
    fn layout_revision(&self, id: u64) -> Option<u64> {
        self.backend.layout_revision(id)
    }
    fn capabilities(&self) -> Capabilities {
        self.backend.capabilities()
    }
    fn external_intervention(&self) -> bool {
        self.backend.external_intervention()
    }
    fn supports_hold(&self) -> bool {
        self.backend.supports_hold()
    }
    fn observe(&self, req: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.backend.observe(req)
    }
    fn observe_passive(
        &self,
        req: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.backend.observe_passive(req)
    }
    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.native_attempts.fetch_add(1, Ordering::SeqCst);
        self.backend.apply(id, primitive, cancel)
    }
    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.backend.events()
    }
    fn adapter_events(&self) -> BoxStream<'static, AdapterMessage> {
        self.backend.adapter_events()
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.backend.release_all_inputs()
    }
    fn open_url<'a>(
        &'a self,
        _: &'a str,
        _: CancellationToken,
    ) -> BoxFuture<'a, Result<deskdive::control::DispatchDisposition, DesktopError>> {
        self.native_attempts.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(DesktopError::Preflight(RefusalCode::InputUnavailable)) })
    }
}

pub fn frame(
    binding: SurfaceBindingRef,
    sequence: u64,
    source_revision: u64,
    plan: &Plan,
) -> LocalFrame {
    let format = plan.format;
    let pixels = (WIDTH * HEIGHT) as usize;
    // Grayscale luma with a fixed seam and a small revision marker, encoded
    // independently in RGB, BT.601 I420 and JPEG. All samples are synthetic.
    let luma = |i: usize| -> u8 {
        if i % (WIDTH as usize) < 720 {
            64 + (source_revision % 32) as u8
        } else {
            192
        }
    };
    let payload = match format {
        FrameFormat::Rgb3 => (0..pixels).flat_map(|i| [luma(i); 3]).collect(),
        FrameFormat::I420 => (0..pixels)
            .map(|i| ((u16::from(luma(i)) * 219 + 127) / 255 + 16) as u8)
            .chain(std::iter::repeat_n(128, pixels / 2))
            .collect(),
        FrameFormat::Jpeg => {
            let rgb: Vec<u8> = (0..pixels).flat_map(|i| [luma(i); 3]).collect();
            let mut bytes = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 92)
                .encode(&rgb, WIDTH, HEIGHT, image::ExtendedColorType::Rgb8)
                .unwrap();
            bytes
        }
        FrameFormat::Rept => vec![],
    };
    LocalFrame {
        format,
        payload: payload.into(),
        metadata: FrameMetadata {
            binding,
            frame: FrameSequence {
                stream_generation: 1,
                sequence,
            },
            bounds: BOUNDS,
            width: WIDTH,
            height: HEIGHT,
            layout_revision: plan.layout_revision,
            source_revision,
            repeat_base: (format == FrameFormat::Rept).then(|| FrameSequence {
                stream_generation: 1,
                sequence: plan.repeat_base.unwrap_or(0),
            }),
        },
    }
}

/// Independent encoding of the real frame record (including its four-byte REPT
/// tag), so invalid bases reach the production decoder rather than being
/// filtered out by the same validator on the sending side.
pub fn frame_record(frame: &LocalFrame) -> Vec<u8> {
    let metadata = rmp_serde::to_vec_named(&frame.metadata).unwrap();
    let tag = match frame.format {
        FrameFormat::Rgb3 => b"RGB3",
        FrameFormat::I420 => b"I420",
        FrameFormat::Jpeg => b"JPEG",
        FrameFormat::Rept => b"REPT",
    };
    let len = (2 + metadata.len() + tag.len() + frame.payload.len()) as u32;
    let mut bytes = Vec::with_capacity(len as usize + 4);
    bytes.extend(len.to_be_bytes());
    bytes.extend((metadata.len() as u16).to_be_bytes());
    bytes.extend(metadata);
    bytes.extend(tag);
    bytes.extend(&*frame.payload);
    bytes
}

fn send(out: &mut impl Write, message: AdapterMessage) {
    let bytes = rmp_serde::to_vec_named(&message).unwrap();
    out.write_all(&(bytes.len() as u32).to_be_bytes()).unwrap();
    out.write_all(&bytes).unwrap();
    out.flush().unwrap();
}

fn receive(input: &mut impl Read) -> Option<RuntimeMessage> {
    let mut len = [0; 4];
    match input.read_exact(&mut len) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return None,
        Err(e) => panic!("adapter read: {e}"),
    }
    let len = u32::from_be_bytes(len) as usize;
    assert!(len <= MAX_METADATA_BYTES);
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes).unwrap();
    Some(rmp_serde::from_slice(&bytes).unwrap())
}

struct Pending {
    request: Dispatch,
    due_ms: u64,
    stage: Fault,
    cancelled: bool,
    down: bool,
}

struct Worker {
    dir: PathBuf,
    binding: Option<SurfaceBindingRef>,
    sequence: u64,
    source_revision: u64,
    base: Option<FrameSequence>,
    // Use the exact StepRef for journal correlation and deduplication.
    results: HashMap<String, AdapterSettlement>,
    pending: Option<Pending>,
}

impl Worker {
    fn note(&self, event: &str, now_ms: u64, step: Option<StepRef>) {
        log(&self.dir, event, now_ms, step);
    }

    fn finish(&mut self, out: &mut impl Write, p: Pending, plan: &Plan, held_inputs: HeldInputs) {
        let settlement = AdapterSettlement {
            step: p.request.step.clone(),
            state_revision: self.source_revision,
            application: if p.cancelled {
                ApplicationDisposition::Partial
            } else {
                ApplicationDisposition::Applied
            },
            held_inputs,
            feedback: None,
        };
        let key = serde_json::to_string(&settlement.step).unwrap();
        self.results.insert(key, settlement.clone());
        self.note("settled", plan.now_ms, Some(settlement.step.clone()));
        send(out, AdapterMessage::Settled(settlement.clone()));
        if plan.fault == Fault::DuplicateReply {
            send(out, AdapterMessage::Settled(settlement));
        }
    }

    fn edge_down(&mut self, p: &mut Pending, plan: &Plan) {
        if !p.down {
            p.down = true;
            self.source_revision += 1;
            self.note("effect", plan.now_ms, Some(p.request.step.clone()));
            if matches!(p.request.gesture, SurfaceGesture::Hold(_)) {
                self.note("down", plan.now_ms, Some(p.request.step.clone()));
            }
        }
    }

    fn release(&mut self, out: &mut impl Write, plan: &Plan, cancelled: bool) {
        let Some(mut p) = self.pending.take() else {
            return;
        };
        p.cancelled |= cancelled;
        if p.stage == Fault::PendingPress && plan.now_ms < p.due_ms {
            self.pending = Some(p);
            return;
        }
        if p.stage == Fault::Releasing && plan.now_ms < p.due_ms {
            self.note("release_pending", plan.now_ms, Some(p.request.step.clone()));
            self.pending = Some(p);
            return;
        }
        if plan.fault == Fault::FailedRelease {
            let held = HeldInputs {
                state: HeldInputState::ReleasePending,
                keys: vec![HOLD_KEY.into()],
                ..Default::default()
            };
            self.note("release_failed", plan.now_ms, Some(p.request.step.clone()));
            // Still physically held. Report failure without discarding it.
            send(
                out,
                AdapterMessage::Settled(AdapterSettlement {
                    step: p.request.step.clone(),
                    application: ApplicationDisposition::Partial,
                    state_revision: self.source_revision,
                    held_inputs: held,
                    feedback: None,
                }),
            );
            self.pending = Some(p);
            return;
        }
        if matches!(p.request.gesture, SurfaceGesture::Hold(_)) && p.down {
            self.note("up", plan.now_ms, Some(p.request.step.clone()));
        }
        self.finish(out, p, plan, HeldInputs::default());
    }

    fn tick(&mut self, out: &mut impl Write, plan: &Plan) {
        let Some(mut p) = self.pending.take() else {
            return;
        };
        if plan.now_ms < p.due_ms {
            self.pending = Some(p);
            return;
        }
        if p.stage == Fault::PendingPress {
            self.edge_down(&mut p, plan);
        }
        let due =
            p.cancelled || p.stage != Fault::DroppedReply || plan.fault != Fault::DroppedReply;
        self.pending = Some(p);
        if due {
            self.release(out, plan, false);
        }
    }

    fn dispatch(&mut self, out: &mut impl Write, request: Dispatch, plan: &Plan) -> bool {
        assert_eq!(Some(request.binding), self.binding);
        self.note("dispatch", plan.now_ms, Some(request.step.clone()));
        let key = serde_json::to_string(&request.step).unwrap();
        if let Some(result) = self.results.get(&key) {
            send(out, AdapterMessage::Received(request.step));
            send(out, AdapterMessage::Settled(result.clone()));
            return true;
        }
        assert!(self.pending.is_none(), "one active dispatch per binding");
        if plan.fault != Fault::ReorderedReply {
            send(out, AdapterMessage::Received(request.step.clone()));
        }
        if plan.fault == Fault::DuplicateReply {
            send(out, AdapterMessage::Received(request.step.clone()));
        }
        let hold = matches!(&request.gesture, SurfaceGesture::Hold(_));
        let mut p = Pending {
            request,
            due_ms: plan.now_ms + 100,
            stage: plan.fault,
            cancelled: false,
            down: false,
        };
        if p.stage != Fault::PendingPress {
            self.edge_down(&mut p, plan);
        } else {
            self.note("press_pending", plan.now_ms, Some(p.request.step.clone()));
        }
        if plan.fault == Fault::Disconnect {
            // A local watchdog/teardown releases even with no runtime reply.
            self.note("disconnected", plan.now_ms, Some(p.request.step.clone()));
            if hold && p.down {
                self.note("up", plan.now_ms, Some(p.request.step));
            }
            return false;
        }
        if hold || matches!(plan.fault, Fault::DelayedReply | Fault::DroppedReply) {
            if hold
                && matches!(
                    plan.fault,
                    Fault::Held | Fault::Releasing | Fault::FailedRelease
                )
            {
                // A Hold settlement can report an applied down edge with held
                // keys still owned. The separate ReleaseAll settlement then
                // proves that those exact inputs were released.
                let held = HeldInputs {
                    keys: vec![HOLD_KEY.into()],
                    ..Default::default()
                };
                send(
                    out,
                    AdapterMessage::Settled(AdapterSettlement {
                        step: p.request.step.clone(),
                        application: ApplicationDisposition::Applied,
                        state_revision: self.source_revision,
                        held_inputs: held,
                        feedback: None,
                    }),
                );
                self.note("held", plan.now_ms, Some(p.request.step.clone()));
            }
            self.pending = Some(p);
        } else {
            let step = p.request.step.clone();
            self.finish(out, p, plan, HeldInputs::default());
            if plan.fault == Fault::ReorderedReply {
                send(out, AdapterMessage::Received(step));
            }
        }
        true
    }

    fn run(&mut self, out: &mut impl Write) {
        let (tx, rx) = std::sync::mpsc::sync_channel(8);
        std::thread::spawn(move || {
            let mut input = io::stdin().lock();
            while let Some(message) = receive(&mut input) {
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        loop {
            let message = rx.recv_timeout(std::time::Duration::from_millis(2));
            let plan: Plan =
                serde_json::from_slice(&std::fs::read(self.dir.join("plan.json")).unwrap())
                    .unwrap();
            self.tick(out, &plan);
            let message = match message {
                Ok(message) => message,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            };
            match message {
                RuntimeMessage::Describe(binding) => {
                    self.binding = Some(binding);
                    self.note("describe", plan.now_ms, None);
                    send(
                        out,
                        AdapterMessage::Description(SurfaceCapabilities {
                            kind: SurfaceKind::ExternalControl,
                            binding_generation: binding.binding_generation,
                            gestures: GestureSet {
                                r#move: true,
                                click: true,
                                drag: true,
                                scroll: true,
                                key: true,
                                hold: true,
                                text: true,
                            },
                            max_hold_ms: 250,
                            frame_formats: vec![
                                FrameFormat::Rgb3,
                                FrameFormat::I420,
                                FrameFormat::Jpeg,
                                FrameFormat::Rept,
                            ],
                            regions: regions(plan.three_regions),
                        }),
                    );
                }
                RuntimeMessage::HealthChallenge(challenge) => {
                    self.note("heartbeat", plan.now_ms, None);
                    send(out, AdapterMessage::HealthResponse(challenge));
                }
                RuntimeMessage::Capture(binding) => {
                    assert_eq!(Some(binding), self.binding);
                    self.sequence += 1;
                    let mut capture = plan.clone();
                    if capture.format == FrameFormat::Rept && capture.repeat_base.is_none() {
                        capture.repeat_base = self.base.map(|b| b.sequence);
                    }
                    let f = frame(binding, self.sequence, self.source_revision, &capture);
                    self.note("capture", plan.now_ms, None);
                    send(out, AdapterMessage::Frame);
                    out.write_all(&frame_record(&f)).unwrap();
                    out.flush().unwrap();
                }
                RuntimeMessage::FrameAck(ack) => {
                    if let FrameAck::Delivered(sequence) = ack {
                        if plan.format != FrameFormat::Rept {
                            self.base = Some(sequence);
                        }
                        self.note("delivered", plan.now_ms, None);
                    } else {
                        self.note("skipped", plan.now_ms, None);
                    }
                }
                RuntimeMessage::Dispatch(request) => {
                    if !self.dispatch(out, request, &plan) {
                        return;
                    }
                }
                RuntimeMessage::Cancel { step, .. } => {
                    self.note("cancel", plan.now_ms, step);
                    self.release(out, &plan, true);
                }
                RuntimeMessage::ReleaseAll(_) => {
                    self.note("release", plan.now_ms, None);
                    self.release(out, &plan, true);
                }
                RuntimeMessage::Revoke(_) | RuntimeMessage::Close => return,
            }
        }
    }
}

/// Private subprocess entrypoint, selected explicitly by worker_command.
#[test]
#[ignore = "fixture subprocess entrypoint; launched by the acceptance gates"]
fn wire_worker() {
    let dir = PathBuf::from(std::env::var_os("DESKDIVE_FIXTURE_DIR").unwrap());
    let case = std::env::var("DESKDIVE_FIXTURE_CASE").unwrap();
    if case == "adapter" {
        let mut worker = Worker {
            dir,
            binding: None,
            sequence: 0,
            source_revision: 1,
            base: None,
            results: HashMap::new(),
            pending: None,
        };
        worker.run(&mut io::stderr().lock());
    } else {
        // Stateless policy/semantic helper modes exercise OsSupervisor's LF
        // framing and its teardown independently of an actual desktop.
        let mut request = String::new();
        std::io::BufRead::read_line(&mut io::stdin().lock(), &mut request).unwrap();
        log(&dir, "helper_entered", 0, None);
        match case.as_str() {
            "pass" | "require_review" | "deny" => {
                writeln!(io::stderr(), "{{\"verdict\":\"{case}\"}}").unwrap();
                io::stderr().flush().unwrap();
            }
            "hang" => std::thread::park(),
            _ => panic!("unknown helper fixture case {case}"),
        }
    }
}
