//! Linux AT-SPI2. The parent module gates this file on `tray` or `wayland`.

use std::{collections::HashMap, ops::Range, os::unix::fs::FileTypeExt};

use serde::{Serialize, de::DeserializeOwned};
use tokio::time::{timeout, timeout_at};
use zbus::{Address, Connection, OwnedObjectPath, OwnedVariant, connection::Builder};

use super::{
    Arc, BoxFuture, DesktopError, EntryEvidence, EntryReason, EntrySource, EntryState, Instant,
    Rect, STATELESS_TIMEOUT, SemanticNode, SemanticProvider, SemanticSnapshot, SnapshotBuilder,
    SnapshotLimits, SurfaceBindingRef, WindowIdentity,
};
use crate::{
    control::EntryEvidenceRef,
    desktop::x11,
    session::{self, Session},
};

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";

// AtspiRole and the first word of AtspiStateType in atspi-constants.h.
const PASSWORD_TEXT: u32 = 40;
const TEXT: u32 = 61;
const ENTRY: u32 = 79;
const INVALID: u32 = 1;
const ACTIVE: u32 = 1 << 1;
const DEFUNCT: u32 = 1 << 6;
const EDITABLE: u32 = 1 << 7;
const ENABLED: u32 = 1 << 8;
const FOCUSED: u32 = 1 << 12;
const STALE: u32 = 1 << 27;

struct AtSpi {
    clock_origin: Instant,
    address: Option<Address>,
    x11: bool,
}

pub(super) fn provider(clock_origin: Instant) -> Option<Arc<dyn SemanticProvider>> {
    use zbus::address::{Transport, transport::UnixSocket};

    // Don't block Session construction on a handshake or service activation.
    let address = std::env::var("AT_SPI_BUS_ADDRESS")
        .ok()
        .map(|s| s.parse::<Address>())
        .transpose()
        .ok()?;
    let endpoint = address.clone().or_else(|| Address::session().ok())?;
    if let Transport::Unix(unix) = endpoint.transport()
        && let UnixSocket::File(path) = unix.path()
        && !path.metadata().ok()?.file_type().is_socket()
    {
        return None;
    }
    Some(Arc::new(AtSpi {
        clock_origin,
        address,
        x11: match session::resolve() {
            session::Outcome::Ready { control, .. } => control.backend == Session::X11,
            _ => std::env::var_os("DISPLAY").is_some(),
        },
    }))
}

#[derive(Clone)]
struct Accessible {
    bus: Connection,
    destination: String,
    path: OwnedObjectPath,
}

impl Accessible {
    async fn call<T: DeserializeOwned + zbus::Type>(
        &self,
        interface: &str,
        method: &str,
        args: &(impl Serialize + zbus::DynamicType),
    ) -> zbus::Result<T> {
        self.bus
            .call_method(
                Some(self.destination.as_str()),
                self.path.as_str(),
                Some(interface),
                method,
                args,
            )
            .await?
            .body()
            .deserialize()
    }

    async fn property<T: TryFrom<OwnedVariant, Error = zbus::Error>>(
        &self,
        name: &str,
    ) -> zbus::Result<T> {
        self.call(
            "org.freedesktop.DBus.Properties",
            "Get",
            &(ACCESSIBLE, name),
        )
        .await
        .and_then(T::try_from)
    }

    async fn children(&self) -> zbus::Result<Range<i32>> {
        let count = self.property::<i32>("ChildCount").await?;
        if count < 0 {
            return Err(zbus::Error::InvalidReply);
        }
        Ok(0..count)
    }

    async fn child(&self, index: i32) -> zbus::Result<Self> {
        let (destination, path): (String, OwnedObjectPath) =
            self.call(ACCESSIBLE, "GetChildAtIndex", &index).await?;
        // An embedded application is outside the checked application identity.
        if destination.is_empty()
            || (self.destination != REGISTRY && destination != self.destination)
        {
            return Err(zbus::Error::InvalidReply);
        }
        Ok(Self {
            bus: self.bus.clone(),
            destination,
            path,
        })
    }

    async fn state(&self) -> zbus::Result<u32> {
        let words: Vec<u32> = self.call(ACCESSIBLE, "GetState", &()).await?;
        match words.first() {
            Some(&flags) if flags & (INVALID | DEFUNCT | STALE) == 0 => Ok(flags),
            _ => Err(zbus::Error::InvalidReply),
        }
    }

    async fn protection(&self) -> zbus::Result<(u32, bool)> {
        let role = self.call(ACCESSIBLE, "GetRole", &()).await?;
        if role == PASSWORD_TEXT {
            return Ok((role, true));
        }
        // AT-SPI has no PROTECTED state bit. Some bridges expose protection
        // as an object attribute. SENSITIVE just means interactive.
        let attrs: HashMap<String, String> = self.call(ACCESSIBLE, "GetAttributes", &()).await?;
        if attrs
            .get("text-input-type")
            .is_some_and(|v| v.eq_ignore_ascii_case("password"))
        {
            return Ok((role, true));
        }
        match attrs.get("protected").map(String::as_str) {
            None => Ok((role, false)),
            Some(v) if v == "1" || v.eq_ignore_ascii_case("true") => Ok((role, true)),
            Some(v) if v == "0" || v.eq_ignore_ascii_case("false") => Ok((role, false)),
            _ => Err(zbus::Error::InvalidReply),
        }
    }

    // The bus identifies the application process, not a particular top-level
    // window. Require matching screen coordinates as well as the X11 PID.
    async fn x11_window(&self, excluded: &[String]) -> zbus::Result<WindowIdentity> {
        let pid: u32 = self
            .bus
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixProcessID",
                &self.destination,
            )
            .await?
            .body()
            .deserialize()?;
        let bounds = self.bounds().await.ok_or(zbus::Error::InvalidReply)?;
        let (window, native) = x11::foreground(excluded)
            .await
            .ok_or(zbus::Error::InvalidReply)?;
        if window.process_id != Some(pid) || native != bounds {
            return Err(zbus::Error::InvalidReply);
        }
        Ok(window)
    }

    async fn bounds(&self) -> Option<Rect> {
        // Component is optional. Only request screen coordinates.
        let (x, y, width, height): (i32, i32, i32, i32) = self
            .call("org.a11y.atspi.Component", "GetExtents", &0u32)
            .await
            .ok()?;
        (x != i32::MIN && y != i32::MIN && width > 0 && height > 0).then_some(Rect {
            x,
            y,
            width: width as u32,
            height: height as u32,
        })
    }
}

// Fetch one reference at a time. GetChildren can materialize an entire
// unbounded array even if the caller only has room for one more node.
struct Walk {
    root: Option<Accessible>,
    parents: Vec<(Accessible, u32, Range<i32>)>,
}

impl Walk {
    fn new(root: Accessible) -> Self {
        Self {
            root: Some(root),
            parents: Vec::new(),
        }
    }

    async fn next(&mut self) -> zbus::Result<Option<(Accessible, Option<u32>)>> {
        if let Some(root) = self.root.take() {
            return Ok(Some((root, None)));
        }
        while let Some((parent, id, children)) = self.parents.last_mut() {
            if let Some(index) = children.next() {
                return Ok(Some((parent.child(index).await?, Some(*id))));
            }
            self.parents.pop();
        }
        Ok(None)
    }

    async fn descend(&mut self, node: Accessible, id: u32) -> zbus::Result<()> {
        let children = node.children().await?;
        self.parents.push((node, id, children));
        Ok(())
    }
}

impl AtSpi {
    // Each operation opens its own connection. A cancelled traversal drops
    // all outstanding work without sharing a queue with the entry probe.
    async fn connect(&self) -> zbus::Result<Connection> {
        let address = match &self.address {
            Some(address) => address.clone(),
            None => Connection::session()
                .await?
                .call_method(
                    Some("org.a11y.Bus"),
                    "/org/a11y/bus",
                    Some("org.a11y.Bus"),
                    "GetAddress",
                    &(),
                )
                .await?
                .body()
                .deserialize::<&str>()?
                .parse()?,
        };
        Builder::address(address).build().await
    }

    async fn active_window(&self, identify: bool) -> zbus::Result<(Accessible, WindowIdentity)> {
        let registry = Accessible {
            bus: self.connect().await?,
            destination: REGISTRY.into(),
            path: ROOT.try_into()?,
        };
        for i in registry.children().await? {
            let app = registry.child(i).await?;
            for j in app.children().await? {
                let window = app.child(j).await?;
                if window.state().await? & ACTIVE == 0 {
                    continue;
                }
                let identity = WindowIdentity {
                    id: format!("{}{}", window.destination, window.path),
                    // Only the registered application's name, never its window title.
                    app: if identify {
                        Some(app.property("Name").await?)
                    } else {
                        None
                    },
                    process_id: None,
                    lifetime: None,
                };
                return Ok((window, identity));
            }
        }
        Err(zbus::Error::InvalidReply)
    }

    async fn traverse(root: Accessible, builder: &mut SnapshotBuilder) -> zbus::Result<()> {
        let mut walk = Walk::new(root);
        let mut id = 0;
        while builder.can_continue() {
            let Some((node, parent)) = walk.next().await? else {
                break;
            };
            let flags = node.state().await?;
            if parent.is_none() && flags & ACTIVE == 0 {
                return Err(zbus::Error::InvalidReply);
            }
            let (_, protected) = node.protection().await?;
            let role = node.call(ACCESSIBLE, "GetRoleName", &()).await?;
            let name = if protected || flags & EDITABLE != 0 {
                None
            } else {
                Some(node.property::<String>("Name").await?).filter(|s| !s.is_empty())
            };
            id += 1;
            let item = SemanticNode {
                id,
                parent,
                role,
                protected,
                name,
                bounds: node.bounds().await,
            };
            let state = if protected {
                EntryState::Protected
            } else {
                EntryState::Unavailable
            };
            if builder.push(item, state) {
                walk.descend(node, id).await?;
            }
        }
        Ok(())
    }

    async fn probe(&self) -> zbus::Result<Option<(Option<WindowIdentity>, EntryState)>> {
        let (root, window) = self.active_window(false).await?;
        let mut walk = Walk::new(root.clone());
        while let Some((node, _)) = walk.next().await? {
            let flags = node.state().await?;
            let (role, protected) = node.protection().await?;
            if flags & FOCUSED != 0 {
                if protected {
                    // X11 already sampled the foreground. Waiting for another
                    // XID lookup could lose confirmed protection to the deadline.
                    let window = (!self.x11).then_some(window);
                    return Ok(Some((window, EntryState::Protected)));
                }
                // The top-level window can lose activation while a toolkit
                // still reports focus on its last editable child.
                const REQUIRED: u32 = FOCUSED | EDITABLE | ENABLED;
                if matches!(role, TEXT | ENTRY)
                    && flags & REQUIRED == REQUIRED
                    && root.state().await? & ACTIVE != 0
                    && node.state().await? & REQUIRED == REQUIRED
                {
                    let window = if self.x11 {
                        root.x11_window(&[]).await?
                    } else {
                        window
                    };
                    return Ok(Some((Some(window), EntryState::Clear)));
                }
                return Ok(None);
            }
            if !protected {
                walk.descend(node, 0).await?;
            }
        }
        Ok(None)
    }
}

impl SemanticProvider for AtSpi {
    fn snapshot<'a>(
        &'a self,
        binding: SurfaceBindingRef,
        topology_revision: u64,
        excluded_apps: &'a [String],
        limits: SnapshotLimits,
    ) -> BoxFuture<'a, Result<SemanticSnapshot, DesktopError>> {
        Box::pin(async move {
            // Leave time for the coordinator to revalidate a partial tree.
            let expires = Instant::now() + limits.timeout;
            let deadline = expires - limits.timeout / 10;
            let unavailable = || DesktopError::Unavailable("AT-SPI2 snapshot unavailable".into());
            let identify = async {
                let (root, mut window) = self.active_window(!excluded_apps.is_empty()).await?;
                if self.x11 {
                    if super::app_excluded(excluded_apps, || window.app.as_deref()) {
                        return Err(zbus::Error::InvalidReply);
                    }
                    window = root.x11_window(excluded_apps).await?;
                }
                Ok((root, window))
            };
            let Ok(Ok((root, window))) = timeout_at(deadline, identify).await else {
                return Err(unavailable());
            };
            let mut builder = SnapshotBuilder::new(
                binding,
                topology_revision,
                window,
                excluded_apps,
                limits,
                self.clock_origin,
            )?;
            let result = timeout_at(deadline, Self::traverse(root, &mut builder)).await;
            let mut sample = builder.finish();
            match result {
                Ok(Ok(())) => {}
                Err(_) if !sample.nodes.is_empty() => sample.truncated = true,
                _ => return Err(unavailable()),
            }
            if self.x11 {
                let current = timeout_at(expires, x11::foreground(excluded_apps)).await;
                let Ok(Some((window, bounds))) = current else {
                    return Err(unavailable());
                };
                if window != sample.window
                    || sample.nodes.first().and_then(|n| n.bounds) != Some(bounds)
                {
                    return Err(unavailable());
                }
            }
            Ok(sample)
        })
    }

    fn focused_entry(&self) -> BoxFuture<'_, Result<EntryEvidence, DesktopError>> {
        Box::pin(async move {
            let unavailable = |reason| (None, EntryState::Unavailable, Some(reason));
            let (window, state, reason) = match timeout(STATELESS_TIMEOUT, self.probe()).await {
                Ok(Ok(Some((window, state)))) => (window, state, None),
                Ok(Ok(None)) => unavailable(EntryReason::Unsupported),
                Ok(Err(_)) => unavailable(EntryReason::QueryFailed),
                Err(_) => unavailable(EntryReason::Timeout),
            };
            Ok(EntryEvidence {
                window,
                sample: EntryEvidenceRef {
                    sampled_mono_us: self.clock_origin.elapsed().as_micros() as u64,
                    source: EntrySource::AtSpi,
                    state,
                    reason,
                },
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BINDING: SurfaceBindingRef = SurfaceBindingRef {
        surface_id: 9,
        binding_generation: 2,
    };
    const LIMITS: SnapshotLimits = SnapshotLimits {
        nodes: 16,
        depth: 4,
        string_bytes: 128,
        timeout: STATELESS_TIMEOUT,
    };

    #[tokio::test]
    async fn missing_bus_is_unavailable_for_both_operations() {
        let provider = AtSpi {
            clock_origin: Instant::now(),
            address: Some("unix:path=/dev/null".parse().unwrap()),
            x11: false,
        };
        assert!(matches!(
            provider.snapshot(BINDING, 8, &[], LIMITS).await,
            Err(DesktopError::Unavailable(_))
        ));
        let evidence = provider.focused_entry().await.unwrap();
        assert_eq!(evidence.sample.state, EntryState::Unavailable);
        assert_eq!(evidence.sample.source, EntrySource::AtSpi);
        assert_eq!(evidence.sample.reason, Some(EntryReason::QueryFailed));
        assert!(evidence.window.is_none());
    }

    // Only tray enables zbus/service. Exercise the actual wire calls on a
    // private bus, without inspecting or changing the workstation's focus.
    #[cfg(feature = "tray")]
    mod bus {
        use super::*;
        use crate::desktop::semantic::SemanticCoordinator;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
        use tokio::{
            io::{AsyncBufReadExt, BufReader},
            process::Command,
            sync::Notify,
        };

        const CONTROLS: [&str; 4] = ["/password", "/masked", "/editable", "/label"];

        #[derive(Default)]
        struct State {
            focus: AtomicUsize,
            app_reads: AtomicUsize,
            window_reads: AtomicUsize,
            forbidden_reads: AtomicUsize,
            unidentified: AtomicBool,
            lose_focus: AtomicBool,
            stall: AtomicBool,
            stalled: Notify,
        }

        struct Item(&'static str, Arc<State>);

        impl Item {
            fn children(&self) -> &'static [&'static str] {
                match self.0 {
                    ROOT => &["/app"],
                    "/app" => &["/window"],
                    "/window" => &CONTROLS,
                    "/password" | "/masked" => {
                        self.1.forbidden_reads.fetch_add(1, Relaxed);
                        &["/secret"]
                    }
                    _ => &[],
                }
            }
        }

        #[zbus::interface(name = "org.a11y.atspi.Accessible")]
        impl Item {
            #[zbus(property)]
            fn child_count(&self) -> i32 {
                self.children().len() as i32
            }

            fn get_child_at_index(&self, index: i32) -> ((String, OwnedObjectPath),) {
                ((
                    "org.example.App".into(),
                    self.children()[index as usize].try_into().unwrap(),
                ),)
            }

            #[zbus(property)]
            fn name(&self) -> &str {
                match self.0 {
                    "/app" => {
                        self.1.app_reads.fetch_add(1, Relaxed);
                        if self.1.unidentified.load(Relaxed) {
                            " "
                        } else {
                            "Editor"
                        }
                    }
                    "/window" => {
                        self.1.window_reads.fetch_add(1, Relaxed);
                        "中文"
                    }
                    "/label" => "Done",
                    _ => {
                        self.1.forbidden_reads.fetch_add(1, Relaxed);
                        "secret"
                    }
                }
            }

            async fn get_state(&self) -> Vec<u32> {
                if self.0 == "/label" && self.1.stall.load(Relaxed) {
                    self.1.stalled.notify_one();
                    std::future::pending::<()>().await;
                }
                let flags = match self.0 {
                    "/window" => ACTIVE,
                    "/editable" => EDITABLE | ENABLED,
                    _ => 0,
                };
                let focused = CONTROLS.get(self.1.focus.load(Relaxed)) == Some(&self.0);
                vec![flags | if focused { FOCUSED } else { 0 }, 0]
            }

            fn get_role(&self) -> u32 {
                match self.0 {
                    "/window" => 23,
                    "/password" => PASSWORD_TEXT,
                    "/label" => 29,
                    _ => ENTRY,
                }
            }

            fn get_role_name(&self) -> &str {
                match self.0 {
                    "/window" => "frame",
                    "/password" => "password text",
                    "/label" => "label",
                    _ => "entry",
                }
            }

            fn get_attributes(&self) -> HashMap<&str, &str> {
                if self.0 == "/editable" && self.1.lose_focus.load(Relaxed) {
                    self.1.focus.store(0, Relaxed);
                }
                if self.0 == "/masked" {
                    HashMap::from([("protected", "true")])
                } else {
                    HashMap::new()
                }
            }
        }

        async fn fixture() -> Option<(tokio::process::Child, Connection, Arc<State>, AtSpi)> {
            let mut daemon = match Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
            {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                child => child.unwrap(),
            };
            let mut address = String::new();
            BufReader::new(daemon.stdout.take().unwrap())
                .read_line(&mut address)
                .await
                .unwrap();
            let state = Arc::new(State::default());
            let mut service = Builder::address(address.trim())
                .name(REGISTRY)
                .name("org.example.App");
            for path in [ROOT, "/app", "/window"].into_iter().chain(CONTROLS) {
                service = service.serve_at(path, Item(path, state.clone()));
            }
            let bus = service.build().await.unwrap();
            let provider = AtSpi {
                clock_origin: Instant::now(),
                address: Some(address.trim().parse().unwrap()),
                x11: false,
            };
            Some((daemon, bus, state, provider))
        }

        #[tokio::test]
        async fn protection_precedes_names_and_descent() {
            let Some((_daemon, _bus, state, provider)) = fixture().await else {
                return;
            };
            let sample = provider.snapshot(BINDING, 8, &[], LIMITS).await.unwrap();
            assert_eq!(sample.binding, BINDING);
            assert!(!sample.truncated);
            assert_eq!(sample.nodes.len(), 5);
            for node in &sample.nodes[1..=2] {
                assert!(node.protected && node.name.is_none());
                assert_eq!(node.parent, Some(sample.nodes[0].id));
            }
            assert!(sample.nodes[3].name.is_none());
            assert_eq!(sample.nodes[4].name.as_deref(), Some("Done"));
            assert!(!serde_json::to_string(&sample).unwrap().contains("secret"));
            assert_eq!(state.forbidden_reads.load(Relaxed), 0);
            assert_eq!(state.app_reads.load(Relaxed), 0);
        }

        #[tokio::test]
        async fn exclusions_are_checked_before_window_content() {
            let Some((_daemon, _bus, state, provider)) = fixture().await else {
                return;
            };
            let excluded = [" EDITOR ".into()];
            for unknown in [false, true] {
                state.unidentified.store(unknown, Relaxed);
                assert!(matches!(
                    provider.snapshot(BINDING, 8, &excluded, LIMITS).await,
                    Err(DesktopError::Unavailable(_))
                ));
            }
            assert_eq!(state.app_reads.load(Relaxed), 2);
            assert_eq!(state.window_reads.load(Relaxed), 0);
        }

        #[tokio::test]
        async fn node_depth_and_string_limits_truncate() {
            let Some((_daemon, _bus, _state, provider)) = fixture().await else {
                return;
            };
            for (limits, count) in [
                (SnapshotLimits { nodes: 2, ..LIMITS }, 2),
                (SnapshotLimits { depth: 0, ..LIMITS }, 1),
                (
                    SnapshotLimits {
                        string_bytes: 8,
                        ..LIMITS
                    },
                    1,
                ),
            ] {
                let sample = provider.snapshot(BINDING, 8, &[], limits).await.unwrap();
                assert!(sample.truncated);
                assert_eq!(sample.nodes.len(), count);
                if limits.string_bytes == 8 {
                    assert_eq!(sample.nodes[0].name.as_deref(), Some("中"));
                }
            }
        }

        #[tokio::test]
        async fn only_verified_editable_focus_is_clear() {
            let Some((_daemon, _bus, state, provider)) = fixture().await else {
                return;
            };
            use EntryState::*;
            for (index, expected) in [Protected, Protected, Clear, Unavailable, Unavailable]
                .into_iter()
                .enumerate()
            {
                state.focus.store(index, Relaxed);
                let entry = provider.focused_entry().await.unwrap();
                assert_eq!(entry.sample.state, expected);
                assert_eq!(entry.sample.reason.is_some(), expected == Unavailable);
            }
            state.focus.store(2, Relaxed);
            state.lose_focus.store(true, Relaxed);
            assert_eq!(
                provider.focused_entry().await.unwrap().sample.state,
                Unavailable
            );
            assert_eq!(state.window_reads.load(Relaxed), 0);
            assert_eq!(state.forbidden_reads.load(Relaxed), 0);
        }

        #[tokio::test]
        async fn stalled_snapshot_truncates_independently_of_entry_probe() {
            let Some((_daemon, _bus, state, provider)) = fixture().await else {
                return;
            };
            state.stall.store(true, Relaxed);
            let provider = SemanticCoordinator::new(Arc::new(provider));
            let mut snapshot = provider.snapshot(BINDING, 8, &[], LIMITS);
            tokio::select! {
                _ = state.stalled.notified() => {}
                result = &mut snapshot => panic!("unexpected completion: {result:?}"),
            }
            let entry = provider.focused_entry().await.unwrap();
            assert_eq!(entry.sample.state, EntryState::Protected);
            let sample = snapshot.await.unwrap();
            assert_eq!(sample.nodes.len(), 4);
            assert!(sample.truncated);
        }

        #[tokio::test]
        async fn hung_focus_query_is_unavailable() {
            let Some((_daemon, _bus, state, provider)) = fixture().await else {
                return;
            };
            state.focus.store(3, Relaxed);
            state.stall.store(true, Relaxed);
            let evidence = provider.focused_entry().await.unwrap();
            assert_eq!(evidence.sample.state, EntryState::Unavailable);
            assert_eq!(evidence.sample.reason, Some(EntryReason::Timeout));
        }
    }
}
