use super::{PROMPT, bounded};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

const CHAT: &str = "/C3_PRIVATE_route/v1/chat/completions";

pub fn config(peer: &TcpListener) -> String {
    format!(
        r#"version=1
[routing]
brain="peer"
speech="disabled"
[providers.peer]
kind="openai-compat"
model="test-model"
endpoint="http://{}/C3_PRIVATE_route/v1"
timeout_secs=2
[logging]
max_file_bytes=4096
"#,
        peer.local_addr().unwrap()
    )
}

pub async fn reject(listener: &TcpListener, code: u16, label: &str) {
    // A rate limit consumes both retry slots before the terminal error.
    let attempts = if code == 429 { 3 } else { 1 };
    for attempt in 0..attempts {
        let req = Request::read(listener, CHAT).await;
        assert!(req.body.to_string().contains(PROMPT));
        let body = json!({"error":{
            "message":format!("C3_PRIVATE_body_{code}_{attempt}"),"code":label
        }});
        req.reply(code, "application/json", &body.to_string()).await;
    }
}

pub struct Request {
    pub body: Value,
    stream: TcpStream,
}

impl Request {
    pub async fn read(listener: &TcpListener, path: &str) -> Self {
        bounded(async {
            let mut reader = BufReader::new(listener.accept().await.unwrap().0);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with(&format!("POST {path} ")));
            let mut size = None;
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    size = Some(n.trim().parse::<usize>().unwrap());
                }
            }
            let mut body = vec![0; size.unwrap()];
            reader.read_exact(&mut body).await.unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["model"], "test-model");
            Self {
                body,
                stream: reader.into_inner(),
            }
        })
        .await
    }

    pub async fn reply(mut self, status: u16, mime: &str, body: &str) {
        let reply = format!(
            "HTTP/1.1 {status} Test\r\nContent-Type: {mime}\r\n\
             X-Request-Id: C3_PRIVATE_header_{status}\r\n\
             Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        self.stream.write_all(reply.as_bytes()).await.unwrap();
    }
}

#[derive(Clone, Copy)]
pub enum Fault {
    Status(u16),
    Json(&'static str),
    Sse,
    Mixed,
    Invalid,
    Headers,
    Body,
    Drop,
}

// F01..F07 in order. F08 has both a truncated and a malformed document.
pub const STATUSES: [u16; 7] = [400, 401, 403, 404, 429, 500, 503];
pub const STREAMS: [Fault; 8] = [
    Fault::Json(r#"{"C3_PRIVATE_truncated":"#),
    Fault::Json(r#"{"C3_PRIVATE_invalid":!}"#),
    Fault::Sse,     // F09
    Fault::Mixed,   // F10
    Fault::Invalid, // F11
    Fault::Headers, // F12, including both WS cases in realtime.rs
    Fault::Body,
    Fault::Drop,
];

#[cfg(target_os = "linux")]
pub fn matrix() -> impl Iterator<Item = Fault> {
    STATUSES.into_iter().map(Fault::Status).chain(STREAMS)
}

impl Fault {
    pub fn kind(self) -> &'static str {
        match self {
            Self::Status(_) | Self::Drop => "Transport",
            Self::Headers | Self::Body => "Deadline",
            Self::Json(_) | Self::Sse | Self::Invalid => "Protocol",
            Self::Mixed => unreachable!("correctable batch"),
        }
    }

    pub fn status(self) -> Option<u16> {
        if let Self::Status(code) = self {
            Some(code)
        } else {
            None
        }
    }

    pub fn reason(self) -> String {
        match self {
            Self::Status(code) => format!("HTTP {code}"),
            Self::Headers | Self::Body => "Model deadline exceeded".into(),
            Self::Drop => "HTTP stream interrupted".into(),
            Self::Mixed => "corrected".into(),
            _ => "Invalid model response".into(),
        }
    }

    pub async fn serve(self, listener: &TcpListener) {
        if let Self::Status(code) = self {
            return reject(listener, code, &format!("ghp_C3_PRIVATE_code_{code}")).await;
        }
        let attempts = match self {
            Self::Invalid => 3,
            Self::Mixed => 2,
            _ => 1,
        };
        let mut committed = 0;
        for attempt in 0..attempts {
            let mut req = Request::read(listener, CHAT).await;
            assert!(req.body.to_string().contains(PROMPT));
            match self {
                Self::Status(_) => unreachable!(),
                Self::Json(body) => req.reply(200, "application/json", body).await,
                Self::Sse => {
                    // Chunk boundaries are preserved on the wire even when TCP coalesces writes.
                    req.stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                        Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .unwrap();
                    for fragment in ["da", "ta: {\"C3_PRI", "VATE_sse\":!}\n", "\n"] {
                        let chunk = format!("{:x}\r\n{fragment}\r\n", fragment.len());
                        req.stream.write_all(chunk.as_bytes()).await.unwrap();
                    }
                    req.stream.write_all(b"0\r\n\r\n").await.unwrap();
                }
                Self::Mixed | Self::Invalid => {
                    let mixed = matches!(self, Self::Mixed);
                    // The resident retains committed turns and may append a user image.
                    let messages: Vec<_> = req.body["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|m| m["role"] == "tool")
                        .collect();
                    if attempt == 0 {
                        committed = messages.len();
                    } else {
                        assert_eq!(messages.len() - committed, if mixed { 2 } else { attempt });
                        let last = messages.len() - 1;
                        let check = |i: usize, id: &str, status: &str| {
                            let msg = messages[i];
                            assert_eq!(msg["tool_call_id"], id);
                            let result: Value =
                                serde_json::from_str(msg["content"].as_str().unwrap()).unwrap();
                            assert_eq!(result["status"], status);
                            result
                        };
                        let result = check(last, "bad", "failed");
                        assert_eq!(result["code"], "INVALID_TOOL_ARGUMENTS");
                        super::redacted(&result.to_string());
                        if mixed {
                            check(last - 1, "good", "skipped");
                            let stop = json!({"choices":[{"delta":{"content":"corrected"},"finish_reason":"stop"}]});
                            req.reply(200, "text/event-stream", &format!("data: {stop}\n\n"))
                                .await;
                            continue;
                        }
                    }
                    let mut calls = vec![];
                    if mixed {
                        calls.push(json!({"index":0,"id":"good","function":{"name":"stop","arguments":"{}"}}));
                    }
                    calls.push(json!({
                        "index":calls.len(),"id":"bad",
                        "function":{"name":"text","arguments":"{C3_PRIVATE_args"}
                    }));
                    let delta = json!({"choices":[{"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]});
                    req.reply(200, "text/event-stream", &format!("data: {delta}\n\n"))
                        .await;
                }
                Self::Headers | Self::Body | Self::Drop => {
                    if !matches!(self, Self::Headers) {
                        req.stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                            Content-Length: 1024\r\n\r\ndata: {\"C3_PRIVATE_partial\":",
                            )
                            .await
                            .unwrap();
                    }
                    if !matches!(self, Self::Drop) {
                        // The client must expire its own deadline and disconnect first.
                        let mut byte = [0];
                        assert_eq!(bounded(req.stream.read(&mut byte)).await.unwrap(), 0);
                    }
                }
            }
        }
    }
}
