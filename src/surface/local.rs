//! Persistent local adapter and tap transport, separate from request IPC.
use super::{
    AdapterMessage, RuntimeMessage, SurfaceBindingRef,
    frame::{EncodedFrame, FrameAck, FrameBudget, FrameChannel, MAX_METADATA_BYTES, record_length},
    tap::{FrameTap, TapEvidence},
};
use crate::{
    daemon::{InstanceMetadata, ipc},
    host::{ClientId, ExternalHost, ExternalRequest},
};
use futures::future::BoxFuture;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionScope {
    Adapter,
    FrameTap,
    Controller,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct ConnectionBinding {
    pub instance_id: uuid::Uuid,
    pub session_id: String,
    pub registration_id: ClientId,
    pub surface: SurfaceBindingRef,
    pub connection_id: u64,
    pub scope: ConnectionScope,
}

/// Use a separate listener per scope. Accept only after checking the peer UID
/// in a 0700 directory with a 0600 socket, or a current-user-only named pipe.
/// The runtime issues ConnectionBinding after authentication, never the peer.
pub trait OwnerRestrictedListener: Send {
    type Stream: AsyncRead + AsyncWrite + Send + Unpin;
    fn accept(&mut self) -> BoxFuture<'_, io::Result<Self::Stream>>;
}

/// Each scope owns a distinct endpoint with the same OS access checks as IPC.
pub struct LocalListener {
    listener: ipc::Listener,
    scope: ConnectionScope,
}

impl LocalListener {
    pub fn endpoint(base: &Path, scope: ConnectionScope) -> PathBuf {
        let mut name = base.as_os_str().to_owned();
        name.push(match scope {
            ConnectionScope::Adapter => ".adapter",
            ConnectionScope::FrameTap => ".tap",
            ConnectionScope::Controller => ".controller",
        });
        #[cfg(unix)]
        return ipc::resolve_endpoint(name.into());
        #[cfg(windows)]
        name.into()
    }

    pub fn bind(
        base: &Path,
        scope: ConnectionScope,
        instance: &InstanceMetadata,
    ) -> io::Result<Self> {
        let listener = ipc::Listener::bind(Self::endpoint(base, scope), instance)?;
        Ok(Self { listener, scope })
    }

    pub async fn accept_bound(
        &mut self,
        binding: ConnectionBinding,
    ) -> io::Result<(LocalConnection, <Self as OwnerRestrictedListener>::Stream)> {
        if binding.scope != self.scope {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let stream = self.accept().await?;
        Ok((LocalConnection::new(binding), stream))
    }
}

impl OwnerRestrictedListener for LocalListener {
    #[cfg(unix)]
    type Stream = tokio::net::UnixStream;
    #[cfg(windows)]
    type Stream = tokio::net::windows::named_pipe::NamedPipeServer;

    fn accept(&mut self) -> BoxFuture<'_, io::Result<Self::Stream>> {
        Box::pin(self.listener.accept())
    }
}

/// Clones share revocation. Cancel before asynchronous cleanup or replacement.
/// A passive disconnect drops the tap alone. Controller loss cancels its work.
#[derive(Clone)]
pub struct LocalConnection {
    binding: ConnectionBinding,
    revoked: CancellationToken,
}

impl LocalConnection {
    pub fn new(binding: ConnectionBinding) -> Self {
        Self {
            binding,
            revoked: CancellationToken::new(),
        }
    }

    pub fn revoke(&self) {
        self.revoked.cancel();
    }

    pub fn binding(&self) -> &ConnectionBinding {
        &self.binding
    }

    pub async fn cancelled(&self) {
        self.revoked.cancelled().await;
    }

    pub fn accepts(&self, peer: &ConnectionBinding) -> bool {
        !self.revoked.is_cancelled() && self.binding == *peer
    }

    fn require(&self, scope: ConnectionScope) -> io::Result<()> {
        if self.binding.scope != scope || self.revoked.is_cancelled() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    async fn io<T>(&self, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        tokio::select! {
            biased;
            _ = self.cancelled() => Err(io::ErrorKind::ConnectionAborted.into()),
            result = work => result.inspect_err(|_| self.revoke()),
        }
    }

    /// This socket proves controller liveness only. Requests use short-lived
    /// IPC. A replaced connection cannot retire its successor's registration.
    pub async fn watch_controller(
        &self,
        mut stream: impl AsyncRead + Unpin,
        owner: &dyn ExternalHost,
    ) -> io::Result<()> {
        self.require(ConnectionScope::Controller)?;
        let mut byte = [0];
        let read = tokio::select! {
            biased;
            _ = self.cancelled() => return Ok(()),
            read = stream.read(&mut byte) => read,
        };
        self.revoke();
        owner
            .request(ExternalRequest::RetireClient {
                client: self.binding.registration_id,
            })
            .await
            .map_err(io::Error::other)?;
        if read? != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    /// Reader and writer can run on independent halves of the adapter stream.
    pub async fn send_adapter(
        &self,
        writer: &mut (impl AsyncWrite + Unpin),
        message: &RuntimeMessage,
    ) -> io::Result<()> {
        self.require(ConnectionScope::Adapter)?;
        self.io(write_message(writer, message)).await
    }

    /// A Frame header is followed by a binary record. Report replaced
    /// successors to the adapter separately from the current frame's ACK.
    pub async fn receive_adapter(
        &self,
        reader: &mut (impl AsyncRead + Unpin),
        channel: &mut FrameChannel,
        budget: &FrameBudget,
    ) -> io::Result<(AdapterMessage, Option<FrameAck>)> {
        self.require(ConnectionScope::Adapter)?;
        self.io(async {
            let message = read_message(reader).await?;
            if message != AdapterMessage::Frame {
                return Ok((message, None));
            }
            let mut prefix = [0; 4];
            reader.read_exact(&mut prefix).await?;
            let len = record_length(prefix).map_err(invalid_data)? + 4;
            let _charge = budget.reserve(len).map_err(invalid_data)?;
            let mut bytes = vec![0; len];
            bytes[..4].copy_from_slice(&prefix);
            reader.read_exact(&mut bytes[4..]).await?;
            let skipped = channel.decode(&bytes).map_err(invalid_data)?;
            if !channel
                .mailbox()
                .successor
                .as_ref()
                .is_some_and(|f| f.metadata.binding == self.binding.surface)
            {
                channel.retire();
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok((message, skipped))
        })
        .await
    }
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

// Persistent control messages and tap ACKs are one bounded, length-prefixed
// MessagePack value. EncodedFrame already includes its own length prefix.
pub(crate) async fn write_message(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &impl Serialize,
) -> io::Result<()> {
    let bytes = rmp_serde::to_vec_named(message).map_err(invalid_data)?;
    if bytes.len() > MAX_METADATA_BYTES {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    writer.write_u32(bytes.len() as u32).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await
}

async fn read_message<T: DeserializeOwned>(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<T> {
    let len = reader.read_u32().await? as usize;
    if !(1..=MAX_METADATA_BYTES).contains(&len) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    let mut decoder = rmp_serde::Deserializer::new(io::Cursor::new(bytes));
    let message = T::deserialize(&mut decoder).map_err(invalid_data)?;
    if decoder.position() != len as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(message)
}

/// One owner-authenticated FrameTap connection. Keep the EncodedFrame budget
/// reservation through the write. Race I/O against revocation, then return
/// the ACK only to FrameTap::acknowledge for this same binding.
pub trait TapTransport: Send {
    fn connection(&self) -> &LocalConnection;
    fn send(&mut self, record: EncodedFrame) -> BoxFuture<'_, io::Result<()>>;
    fn receive_ack(&mut self) -> BoxFuture<'_, io::Result<FrameAck>>;
}

/// One subscriber owns the stream. Neither slow writes nor missing ACKs hold
/// the tap mutex, so the producer can replace the successor or revoke sharing.
pub struct TapStream<S> {
    connection: LocalConnection,
    stream: S,
    tap: Arc<Mutex<FrameTap>>,
}

impl<S> TapStream<S> {
    pub fn new(
        connection: LocalConnection,
        stream: S,
        tap: Arc<Mutex<FrameTap>>,
    ) -> io::Result<Self> {
        connection.require(ConnectionScope::FrameTap)?;
        Ok(Self {
            connection,
            stream,
            tap,
        })
    }

    fn disconnect(&self) {
        self.connection.revoke();
        self.tap
            .lock()
            .unwrap()
            .disconnect(self.connection.binding());
    }
}

impl<S> Drop for TapStream<S> {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> TapStream<S> {
    /// The producer calls notify_one after enqueue. Sample evidence only when
    /// ready to send and observe EOF even while the desktop is idle.
    pub async fn run(
        mut self,
        ready: &tokio::sync::Notify,
        mut evidence: impl FnMut() -> TapEvidence,
    ) -> io::Result<()> {
        let mut byte = [0];
        loop {
            tokio::select! {
                biased;
                _ = self.connection.cancelled() => return Ok(()),
                read = self.stream.read(&mut byte) => return match read? {
                    0 => Ok(()),
                    _ => Err(io::ErrorKind::InvalidData.into()),
                },
                _ = ready.notified() => { self.deliver(evidence()).await?; },
            }
        }
    }

    pub async fn deliver(&mut self, evidence: TapEvidence) -> io::Result<Option<FrameAck>> {
        self.connection.require(ConnectionScope::FrameTap)?;
        let record = self
            .tap
            .lock()
            .unwrap()
            .next_record(self.connection.binding(), evidence)
            .map_err(io::Error::other)?;
        if let Some(record) = record {
            self.send(record).await?;
            return self.receive_ack().await.map(Some);
        }
        Ok(None)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> TapTransport for TapStream<S> {
    fn connection(&self) -> &LocalConnection {
        &self.connection
    }

    fn send(&mut self, record: EncodedFrame) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            self.connection
                .io(async {
                    self.stream.write_all(record.as_ref()).await?;
                    self.stream.flush().await
                })
                .await
                .inspect_err(|_| self.disconnect())
        })
    }

    fn receive_ack(&mut self) -> BoxFuture<'_, io::Result<FrameAck>> {
        Box::pin(async move {
            self.connection
                .io(async {
                    let ack = read_message(&mut self.stream).await?;
                    self.connection.require(ConnectionScope::FrameTap)?;
                    self.tap
                        .lock()
                        .unwrap()
                        .acknowledge(self.connection.binding(), ack)
                        .map_err(invalid_data)?;
                    Ok(ack)
                })
                .await
                .inspect_err(|_| self.disconnect())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{
        config::PrivacySettings,
        desktop::{CheckResult, EntryState, Rect},
        models::FrameView,
        surface::{
            frame::{FrameFormat, FrameMetadata, FrameSequence, LocalFrame},
            tap::FrameTapState,
        },
    };

    fn binding(scope: ConnectionScope) -> ConnectionBinding {
        ConnectionBinding {
            instance_id: uuid::Uuid::nil(),
            session_id: "s".into(),
            registration_id: ClientId(uuid::Uuid::nil()),
            surface: SurfaceBindingRef {
                surface_id: 1,
                binding_generation: 2,
            },
            connection_id: 3,
            scope,
        }
    }

    #[tokio::test]
    async fn revocation_fences_all_clones_and_rejects_other_scopes() {
        let peer = binding(ConnectionScope::FrameTap);
        let link = LocalConnection::new(peer.clone());
        let writer = link.clone();
        assert!(writer.accepts(&peer));
        assert!(!writer.accepts(&ConnectionBinding {
            scope: ConnectionScope::Controller,
            ..peer.clone()
        }));
        link.revoke();
        assert!(!writer.accepts(&peer));
        assert!(futures::poll!(Box::pin(writer.cancelled())).is_ready());
    }

    const SOURCE: Rect = Rect {
        x: -2,
        y: 0,
        width: 2,
        height: 2,
    };
    const FIRST: FrameSequence = FrameSequence {
        stream_generation: 1,
        sequence: 1,
    };

    fn clear() -> TapEvidence {
        TapEvidence::check(
            SOURCE,
            CheckResult::Matched,
            EntryState::Clear,
            &PrivacySettings::default(),
            |_, _| unreachable!(),
        )
    }

    fn frame() -> LocalFrame {
        LocalFrame {
            metadata: FrameMetadata {
                binding: binding(ConnectionScope::FrameTap).surface,
                frame: FIRST,
                bounds: SOURCE,
                width: 2,
                height: 2,
                layout_revision: 1,
                source_revision: 1,
                repeat_base: None,
            },
            format: FrameFormat::Rgb3,
            payload: Arc::from([0; 12]),
        }
    }

    fn subscriber(budget: FrameBudget) -> Arc<Mutex<FrameTap>> {
        let mut tap = FrameTap::new(budget);
        tap.enable();
        tap.subscribe(binding(ConnectionScope::FrameTap), clear())
            .unwrap();
        tap.enqueue(frame(), FrameView::Clean, clear()).unwrap();
        Arc::new(Mutex::new(tap))
    }

    #[tokio::test]
    async fn passive_disconnect_releases_queued_bytes_while_idle() {
        let budget = FrameBudget::default();
        let tap = subscriber(budget.clone());
        let link = LocalConnection::new(binding(ConnectionScope::FrameTap));
        let (stream, peer) = tokio::io::duplex(1);
        let transport = TapStream::new(link, stream, tap.clone()).unwrap();
        drop(peer);
        transport
            .run(&tokio::sync::Notify::new(), || panic!("idle"))
            .await
            .unwrap();
        assert_eq!(tap.lock().unwrap().state(), FrameTapState::Available);
        assert_eq!(budget.used(), 0);
    }

    #[tokio::test]
    async fn blocked_tap_keeps_its_charge_until_revocation_and_drops_only_the_tap() {
        let budget = FrameBudget::default();
        let tap = subscriber(budget.clone());
        let link = LocalConnection::new(binding(ConnectionScope::FrameTap));
        let controller = LocalConnection::new(binding(ConnectionScope::Controller));
        let (stream, _peer) = tokio::io::duplex(1);
        assert!(TapStream::new(controller.clone(), tokio::io::sink(), tap.clone()).is_err());
        let mut transport = TapStream::new(link.clone(), stream, tap.clone()).unwrap();
        let mut pending = Box::pin(transport.deliver(clear()));
        assert!(futures::poll!(&mut pending).is_pending());
        assert!(budget.used() > frame().payload.len());
        link.revoke();
        assert_eq!(
            pending.await.unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert_eq!(budget.used(), 0);
        assert_eq!(tap.lock().unwrap().state(), FrameTapState::Available);
        assert!(controller.accepts(controller.binding()));
    }

    #[tokio::test]
    async fn tap_frame_ack_is_bounded_and_applies_only_to_the_in_flight_frame() {
        for ack in [
            Some(FrameAck::Delivered(FIRST)),
            Some(FrameAck::Skipped(FIRST)),
            Some(FrameAck::Skipped(FrameSequence {
                sequence: 2,
                ..FIRST
            })),
            None,
        ] {
            let budget = FrameBudget::default();
            let tap = subscriber(budget.clone());
            let link = LocalConnection::new(binding(ConnectionScope::FrameTap));
            let (stream, mut peer) = tokio::io::duplex(1024);
            let mut transport = TapStream::new(link.clone(), stream, tap.clone()).unwrap();
            let (result, ()) = tokio::join!(transport.deliver(clear()), async {
                let mut prefix = [0; 4];
                peer.read_exact(&mut prefix).await.unwrap();
                let mut bytes = prefix.to_vec();
                bytes.resize(record_length(prefix).unwrap() + 4, 0);
                peer.read_exact(&mut bytes[4..]).await.unwrap();
                let mut receiving = FrameChannel::new(FrameBudget::default());
                receiving.decode(&bytes).unwrap();
                assert_eq!(receiving.take_next().unwrap(), Some(frame()));
                if let Some(ack) = ack {
                    write_message(&mut peer, &ack).await.unwrap();
                } else {
                    peer.write_u32(u32::MAX).await.unwrap();
                }
            });
            if matches!(
                ack,
                Some(FrameAck::Delivered(FIRST) | FrameAck::Skipped(FIRST))
            ) {
                assert_eq!(result.as_ref().unwrap(), &ack);
            } else {
                assert!(result.is_err());
            }
            assert_eq!(link.accepts(link.binding()), result.is_ok());
            assert_eq!(budget.used(), 0);
        }
    }

    #[tokio::test]
    async fn adapter_frame_is_separate_from_controller_and_tap_traffic() {
        let link = LocalConnection::new(binding(ConnectionScope::Adapter));
        let budget = FrameBudget::default();
        let mut channel = FrameChannel::new(budget.clone());
        let mut bytes = vec![];
        write_message(&mut bytes, &AdapterMessage::Frame)
            .await
            .unwrap();
        bytes.extend_from_slice(channel.encode(&frame()).unwrap().as_ref());
        let reply = link
            .receive_adapter(&mut bytes.as_slice(), &mut channel, &budget)
            .await
            .unwrap();
        assert_eq!(reply, (AdapterMessage::Frame, None));
        assert_eq!(channel.take_next().unwrap(), Some(frame()));
        for scope in [ConnectionScope::Controller, ConnectionScope::FrameTap] {
            let other = LocalConnection::new(binding(scope));
            assert!(
                other
                    .send_adapter(
                        &mut vec![],
                        &RuntimeMessage::ReleaseAll(link.binding().surface)
                    )
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn controller_eof_retires_only_its_own_external_turn() {
        use crate::host::{ExternalReply, RequestId, local::test_host};
        let (host, _) = test_host().await;
        let register = async || {
            let ExternalReply::Registered(caps) =
                host.request(ExternalRequest::RegisterClient).await.unwrap()
            else {
                panic!()
            };
            caps.client_scope
        };
        let client = register().await;
        let other = register().await;
        host.request(ExternalRequest::BeginTurn {
            client,
            request_id: RequestId(1),
        })
        .await
        .unwrap();
        let controller = |registration_id| {
            LocalConnection::new(ConnectionBinding {
                registration_id,
                ..binding(ConnectionScope::Controller)
            })
        };
        controller(other)
            .watch_controller(tokio::io::empty(), &host)
            .await
            .unwrap();
        assert_eq!(
            host.control().status().await.unwrap().state,
            crate::control::SessionState::Running
        );
        controller(client)
            .watch_controller(tokio::io::empty(), &host)
            .await
            .unwrap();
        assert_eq!(
            host.control().status().await.unwrap().state,
            crate::control::SessionState::Paused
        );
        host.control().stop().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn private_listeners_use_distinct_scoped_endpoints() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("run/daemon.sock");
        let instance = InstanceMetadata {
            pid: std::process::id(),
            nonce: uuid::Uuid::new_v4(),
            protocol_version: 2,
        };
        let mut listener =
            LocalListener::bind(&base, ConnectionScope::FrameTap, &instance).unwrap();
        let endpoint = LocalListener::endpoint(&base, ConnectionScope::FrameTap);
        assert_ne!(
            endpoint,
            LocalListener::endpoint(&base, ConnectionScope::Controller)
        );
        assert!(!base.exists());
        assert_eq!(
            endpoint
                .parent()
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            endpoint.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            listener
                .accept_bound(binding(ConnectionScope::Controller))
                .await
                .is_err()
        );
        let _peer = tokio::net::UnixStream::connect(&endpoint).await.unwrap();
        let (connection, _stream) = listener
            .accept_bound(binding(ConnectionScope::FrameTap))
            .await
            .unwrap();
        assert_eq!(connection.binding().scope, ConnectionScope::FrameTap);
    }
}
