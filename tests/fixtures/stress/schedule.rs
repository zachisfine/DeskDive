//! One monotonic time base per cycle. Absolute deadlines permit catch-up
//! after an IPC barrier, without stretching each interval by scheduler jitter.
use super::Desktop;
use crate::fixtures::Rig;
use deskdive::{
    daemon::{DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient},
    desktop::{InputEvent, InputKind, InputSource},
    mcp::serve_rw_over_ipc,
};
use futures::future::join_all;
use serde_json::{Value, json};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{
    io::{self, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream},
    task::JoinHandle,
    time::{Instant, sleep_until},
};

struct Mcp {
    stream: BufReader<DuplexStream>,
    server: JoinHandle<()>,
}

impl Mcp {
    fn open(client: Arc<LocalIpcClient>, capacity: usize) -> Self {
        let (stream, peer) = io::duplex(capacity);
        let (rx, tx) = io::split(peer);
        let server = tokio::spawn(async move {
            serve_rw_over_ipc(client, BufReader::new(rx), tx)
                .await
                .unwrap();
        });
        Self {
            stream: BufReader::new(stream),
            server,
        }
    }
    async fn send(&mut self, id: u64) {
        let request = json!({
            "jsonrpc":"2.0", "method":"tools/call", "id":id,
            "params":{"name":"session_status","arguments":{}}
        });
        self.stream
            .get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
    }
    async fn reply(&mut self, id: u64, mut line: String) {
        self.stream.read_line(&mut line).await.unwrap();
        assert!(line.ends_with('\n'));
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["id"], id);
        assert!(
            frame["result"].is_object() && frame["result"]["isError"] != true,
            "{frame}"
        );
    }
    async fn close(mut self) {
        self.stream.get_mut().shutdown().await.unwrap();
        assert_eq!(
            self.stream.read_u8().await.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        self.server.await.unwrap();
    }
}

pub struct Burst<'a> {
    rig: &'a Rig,
    desktop: &'a Desktop,
    start: Instant,
    count: u64,
    sessions: [Mcp; 4],
    stalled: Mcp,
}

impl<'a> Burst<'a> {
    pub async fn open(rig: &'a Rig, desktop: &'a Desktop) -> Self {
        let sessions = std::array::from_fn(|_| Mcp::open(rig.client.clone(), 16384));
        let mut stalled = Mcp::open(rig.client.clone(), 8);
        stalled.send(0).await;
        // The first byte proves the server has entered its write. The rest
        // cannot fit in this duplex buffer until the very end of the burst.
        assert_eq!(stalled.stream.read_u8().await.unwrap(), b'{');
        let mut burst = Self {
            rig,
            desktop,
            start: Instant::now(),
            count: 0,
            sessions,
            stalled,
        };
        for boundary in [63, 64, 65, 127, 128, 129] {
            burst.through(boundary).await;
            burst.barrier().await;
        }
        burst.through(700).await;
        burst
    }

    pub async fn through(&mut self, n: u64) -> std::time::Instant {
        while self.count < n {
            self.count += 1;
            let at = self.start + Duration::from_millis(self.count);
            sleep_until(at).await;
            let dx = if self.count.is_multiple_of(2) {
                -1.
            } else {
                1.
            };
            self.desktop.inputs.push(InputEvent {
                source: InputSource::Physical,
                server_time_ms: None,
                at,
                kind: InputKind::Motion { dx, dy: 0. },
            });
            tracing::trace!(target:"deskdive::control",sample=self.count,"stress_motion");
        }
        let sent = std::time::Instant::now();
        // Status is ordered behind ready intervention events. Check actual
        // consumption at the backend, including the very last sample.
        self.rig.owner.status().await.unwrap();
        assert_eq!(self.desktop.seen.load(Ordering::SeqCst), n);
        sent
    }

    async fn barrier(&mut self) {
        assert!(!self.stalled.server.is_finished());
        let count = self.count;
        join_all(self.sessions.iter_mut().map(|session| async move {
            session.send(count).await;
            session.reply(count, String::new()).await;
        }))
        .await;
    }

    pub async fn midpoint(&mut self) {
        assert_eq!(self.count, 750);
        let endpoint = self.rig.client.endpoint().to_owned();
        let requests = join_all((0..16).map(|_| {
            let client = LocalIpcClient::new(&endpoint);
            async move {
                let IpcResponse::Status(status) = client.request(IpcRequest::Status).await.unwrap()
                else {
                    panic!("short IPC client failed")
                };
                status.instance.unwrap().nonce
            }
        }));
        let (responses, ()) = tokio::join!(requests, self.barrier());
        assert!(
            responses
                .iter()
                .all(|nonce| *nonce == self.rig.server.instance().nonce)
        );
    }

    pub async fn finish(mut self) -> std::time::Instant {
        let drain = self.through(1500).await;
        self.barrier().await;
        self.stalled.reply(0, "{".into()).await;
        join_all(
            self.sessions
                .into_iter()
                .chain([self.stalled])
                .map(Mcp::close),
        )
        .await;
        drain
    }
}
