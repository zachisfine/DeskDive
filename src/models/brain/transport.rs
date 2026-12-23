//! Shared transport for model streams. Dropping a stream drops its producer and socket.
use std::{future::Future, io, net::SocketAddr, time::Duration};

use futures::{
    FutureExt, SinkExt, StreamExt, TryStreamExt,
    io::{AsyncBufReadExt, AsyncReadExt},
    stream,
};
use reqwest::{
    Client, RequestBuilder,
    header::{CONTENT_TYPE, HeaderMap, HeaderValue},
};
use serde_json::Value;
use tokio::{net::TcpStream, sync::mpsc, time::sleep_until};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_tls,
    tungstenite::{
        Error as WsError, Message, client::IntoClientRequest, error::ProtocolError,
        protocol::frame::coding::CloseCode,
    },
};
use url::Url;
use zeroize::Zeroizing;

use super::trace;
use crate::config::PublicHttpHeaders;
use crate::models::{Ctx, ModelError, Output};

mod proxy;

pub(in crate::models) const RETRY_LIMIT: usize = super::MAX_RETRIES;

pub(in crate::models) fn ollama_endpoint(base: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with("/api/chat") {
        return base.to_owned();
    }
    format!("{}/api/chat", base.strip_suffix("/api").unwrap_or(base))
}

pub(in crate::models) fn disable_thinking(profile: &super::ProfileConfig) -> bool {
    let is_official_openai = profile
        .endpoint_url()
        .is_ok_and(|s| Url::parse(s).is_ok_and(|url| url.host_str() == Some("api.openai.com")));
    !profile.thinking.unwrap_or(is_official_openai)
}

pub struct Events<T>(mpsc::Sender<Result<T, ModelError>>);

impl<T> Events<T> {
    pub async fn emit(&self, event: T) -> Result<(), ModelError> {
        self.0
            .send(Ok(event))
            .await
            .map_err(|_| ModelError::Cancelled)
    }
}

pub fn output<T: Send + 'static, F>(ctx: Ctx, run: impl FnOnce(Events<T>) -> F) -> Output<T>
where
    F: Future<Output = Result<(), ModelError>> + Send + 'static,
{
    let (tx, rx) = mpsc::channel(8);
    // Keep legacy unbound adapter streams compatible. Only Owner-bound
    // exchanges need typed numeric rejection details for the terminal reply.
    let bound = crate::models::exchange::ExchangeContext::current().is_some();
    let work = run(Events(tx.clone()));
    let driver = async move {
        if let Err(error) = work.await {
            let error = match error {
                ModelError::Http { message, .. } if !bound => ModelError::Transport(message),
                ModelError::Rpc { message, .. } if !bound => ModelError::Protocol(message),
                ModelError::Io { message, .. } if !bound => ModelError::Transport(message.into()),
                other => other,
            };
            let _ = tx.send(Err(error)).await;
        }
    }
    .fuse()
    .boxed();
    // One absolute deadline covers DNS, both address families, streaming and retries.
    let deadline = Box::pin(async move { sleep_until(ctx.deadline).await });
    stream::try_unfold(
        (deadline, ctx.cancellation_token, rx, driver),
        |(mut deadline, token, mut rx, mut driver)| async move {
            let next = tokio::select! {
                biased;
                _ = token.cancelled() => return Err(ModelError::Cancelled),
                _ = &mut deadline => return Err(ModelError::DeadlineExceeded),
                item = rx.recv() => item,
                () = &mut driver => rx.recv().await,
            }
            .transpose()?;
            Ok(next.map(|value| (value, (deadline, token, rx, driver))))
        },
    )
    .boxed()
}

pub type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn transport_error(
    message: &'static str,
    mut error: &(dyn std::error::Error + 'static),
) -> ModelError {
    loop {
        if let Some(os_error) = error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error)
        {
            return ModelError::Io { os_error, message };
        }
        let Some(source) = error.source() else {
            return ModelError::Transport(message.into());
        };
        error = source;
    }
}

pub(in crate::models) async fn connect_tcp(url: &Url) -> Result<TcpStream, ModelError> {
    let (preferred, other) = resolve_tcp(url)
        .await
        .map_err(|e| transport_error("DNS lookup failed for WebSocket endpoint", &e))?;
    connect_addresses(&preferred, &other)
        .await
        .map_err(|e| transport_error("Cannot reach WebSocket endpoint", &e))
}

async fn resolve_tcp(url: &Url) -> io::Result<(Vec<SocketAddr>, Vec<SocketAddr>)> {
    let host = url
        .host_str()
        .ok_or(io::ErrorKind::InvalidInput)?
        .trim_matches(['[', ']']);
    let port = url
        .port_or_known_default()
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut addrs = tokio::net::lookup_host((host, port)).await?.peekable();
    let first = addrs
        .peek()
        .ok_or(io::ErrorKind::AddrNotAvailable)?
        .is_ipv4();
    Ok(addrs.partition(|addr| addr.is_ipv4() == first))
}

/// Don't wait for every IPv6 address to time out before trying IPv4, or vice versa.
async fn connect_addresses(
    preferred: &[SocketAddr],
    other: &[SocketAddr],
) -> io::Result<TcpStream> {
    let started = tokio::time::Instant::now();
    let result = race_addresses(preferred, other).await;
    tracing::debug!(
        connect_ms = started.elapsed().as_millis(),
        connected = result.is_ok(),
        "TCP connection"
    );
    result
}

async fn race_addresses(preferred: &[SocketAddr], other: &[SocketAddr]) -> io::Result<TcpStream> {
    let connect = TcpStream::connect(preferred);
    if other.is_empty() {
        return connect.await;
    }
    tokio::pin!(connect);
    tokio::select! {
        result = &mut connect => match result {
            Ok(socket) => Ok(socket),
            Err(_) => TcpStream::connect(other).await,
        },
        _ = tokio::time::sleep(Duration::from_millis(200)) => {
            let fallback = TcpStream::connect(other);
            tokio::pin!(fallback);
            futures::future::select_ok([connect, fallback]).await.map(|(socket, _)| socket)
        }
    }
}

#[derive(Clone)]
pub struct Transport {
    client: Client,
    base: Url,
    headers: HeaderMap,
    pub(in crate::models) public_http_headers: PublicHttpHeaders,
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transport").finish_non_exhaustive()
    }
}

pub fn parse_endpoint(endpoint: &str) -> Result<Url, ModelError> {
    let base =
        Url::parse(endpoint).map_err(|_| ModelError::Config("Invalid model endpoint".into()))?;
    if !matches!(base.scheme(), "http" | "https" | "ws" | "wss")
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return Err(ModelError::Config(
            "Expected an HTTP or WebSocket base URL without credentials, query or fragment".into(),
        ));
    }
    Ok(base)
}

impl Transport {
    pub fn new(
        endpoint: &str,
        key: Option<&str>,
        header: &'static str,
    ) -> Result<Self, ModelError> {
        let base = parse_endpoint(endpoint)?;
        let mut headers = HeaderMap::new();
        if let Some(key) = key {
            let raw = Zeroizing::new(if header == "authorization" {
                format!("Bearer {key}")
            } else {
                key.to_owned()
            });
            let mut value = HeaderValue::from_str(&raw)
                .map_err(|_| ModelError::Config("Invalid API key format".into()))?;
            value.set_sensitive(true);
            headers.insert(header, value);
        }
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| ModelError::Transport("Cannot initialize HTTP client".into()))?;
        Ok(Self {
            client,
            base,
            headers,
            public_http_headers: PublicHttpHeaders::default(),
        })
    }

    pub(in crate::models) fn realtime(url: Url, key: Option<&str>) -> Result<Self, ModelError> {
        let mut base = url.clone();
        base.set_query(None);
        let mut transport = Self::new(base.as_str(), key, "authorization")?;
        transport.base = url;
        Ok(transport)
    }

    pub fn websocket(&self) -> bool {
        matches!(self.base.scheme(), "ws" | "wss")
    }

    fn url(&self, path: &str) -> String {
        let base = self.base.as_str().trim_end_matches('/');
        if path == "/api/chat" {
            ollama_endpoint(base)
        } else if path.is_empty() || self.base.path().trim_end_matches('/').ends_with(path) {
            base.to_owned()
        } else {
            format!("{base}{path}")
        }
    }

    pub fn post(&self, path: &str) -> RequestBuilder {
        let mut request = self
            .client
            .post(self.url(path))
            .headers(self.headers.clone());
        for (name, value) in self.public_http_headers.iter() {
            request = request.header(name, value);
        }
        request
    }

    pub async fn connect(&self, path: &str) -> Result<Socket, ModelError> {
        self.connect_metered(path, false, None).await
    }

    pub(in crate::models) async fn connect_metered(
        &self,
        path: &str,
        retry_once: bool,
        meter: Option<&super::UsageMeter>,
    ) -> Result<Socket, ModelError> {
        let url = self.url(path);
        let request = || {
            let mut request = url
                .as_str()
                .into_client_request()
                .map_err(|_| ModelError::Config("Invalid WebSocket endpoint".into()))?;
            request.headers_mut().extend(self.headers.clone());
            Ok::<_, ModelError>(request)
        };
        if retry_once {
            match ws_attempt(request()?).await {
                Ok(socket) => return Ok(socket),
                Err((error, false)) => return Err(error),
                Err((_, true)) => {}
            }
            if let Some(meter) = meter {
                meter.record_retry();
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        dial_ws(request()?).await
    }
}

pub(in crate::models) async fn dial_ws(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
) -> Result<Socket, ModelError> {
    ws_attempt(request).await.map_err(|(error, _)| error)
}

// Retain retry eligibility only for the metered first attempt.
async fn ws_attempt(
    request: tokio_tungstenite::tungstenite::http::Request<()>,
) -> Result<Socket, (ModelError, bool)> {
    let url = Url::parse(&request.uri().to_string()).map_err(|_| {
        (
            ModelError::Config("Invalid WebSocket endpoint".into()),
            false,
        )
    })?;
    let socket = proxy::connect(&url).await.map_err(|error| (error, false))?;
    let _ = socket.set_nodelay(true);
    // Keep the original authority for TLS verification, SNI and the upgrade.
    client_async_tls(request, socket)
        .await
        .map(|(ws, _)| ws)
        .map_err(|error| {
            let status = match &error {
                WsError::Http(response) => Some(response.status().as_u16()),
                _ => None,
            };
            let (message, retryable) = handshake_error(error);
            let error = match status {
                Some(status) => ModelError::Http { status, message },
                None => ModelError::Transport(message),
            };
            (error, retryable)
        })
}

fn handshake_error(error: WsError) -> (String, bool) {
    if let WsError::Http(response) = error {
        let code = response.status().as_u16();
        let message = match code {
            401 | 403 => format!("WebSocket handshake rejected (HTTP {code}). Check your API key."),
            _ => format!("WebSocket handshake failed (HTTP {code})"),
        };
        return (message, code == 503);
    }
    let reset = match error {
        WsError::Io(error) => matches!(
            error.kind(),
            io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::UnexpectedEof
        ),
        WsError::ConnectionClosed
        | WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => true,
        _ => false,
    };
    let message = if reset {
        "WebSocket connection was reset before handshake completed"
    } else {
        "WebSocket handshake failed"
    };
    (message.into(), reset)
}

pub fn invalid_response() -> ModelError {
    ModelError::Protocol("Malformed model event".into())
}

// Treat even the provider's code and type as untrusted. Reject the entire
// field instead of truncating a credential or URL into a plausible label.
fn error_label(value: &Value) -> Option<String> {
    if value.is_i64() || value.is_u64() {
        return Some(value.to_string());
    }
    let label = value.as_str()?;
    if label.len() > 48
        || label == "error"
        || crate::config::looks_secret(label)
        || !label.starts_with(|c: char| c.is_ascii_alphabetic())
        || !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
        || (label.len() >= 16 && label.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    let lower = label.to_ascii_lowercase();
    if [
        "token",
        "key",
        "secret",
        "bearer",
        "password",
        "credential",
        "auth",
        "sk_",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        return None;
    }
    Some(label.to_owned())
}

pub(in crate::models) fn provider_message(prefix: &str, error: &Value) -> String {
    match error_label(&error["code"]).or_else(|| error_label(&error["type"])) {
        Some(label) => format!("{prefix} ({label})"),
        None => prefix.to_owned(),
    }
}

fn check_error(value: &Value, prefix: &str) -> Result<(), ModelError> {
    let error = if !value["error"].is_null() {
        &value["error"]
    } else if value["type"] == "error" {
        value
    } else {
        return Ok(());
    };
    let message = provider_message(prefix, error);
    Err(
        match error["code"].as_i64().and_then(|v| i32::try_from(v).ok()) {
            Some(code) => ModelError::Rpc { code, message },
            None => ModelError::Protocol(message),
        },
    )
}

async fn http_error(response: reqwest::Response) -> ModelError {
    let code = response.status().as_u16();
    let status = format!("HTTP {code}");
    // The transcription streaming probe needs only the status to retry.
    if matches!(code, 400 | 422 | 501) && response.url().path().ends_with("/audio/transcriptions") {
        return ModelError::Http {
            status: code,
            message: status,
        };
    }
    let mut body = Vec::new();
    let mut reader = response
        .bytes_stream()
        .map_err(io::Error::other)
        .into_async_read()
        .take(4096);
    if reader.read_to_end(&mut body).await.is_ok()
        && let Ok(value) = trace::json("http_error", None, body.len(), || {
            serde_json::from_slice(&body)
        })
    {
        return ModelError::Http {
            status: code,
            message: provider_message(&status, &value["error"]),
        };
    }
    ModelError::Http {
        status: code,
        message: status,
    }
}

fn ws_error(_: WsError) -> ModelError {
    ModelError::Transport("WebSocket connection failed".into())
}

pub(in crate::models) async fn ping(socket: &mut Socket) -> Result<(), ModelError> {
    socket
        .send(Message::Ping(Default::default()))
        .await
        .map_err(ws_error)
}

pub async fn send(socket: &mut Socket, value: Value) -> Result<(), ModelError> {
    socket
        .send(Message::text(value.to_string()))
        .await
        .map_err(ws_error)
}

// Realtime endpoints may echo a credential even in a string error code.
// Only a numeric HTTP status is safe to retain from a rejected event.
pub(in crate::models) async fn receive_live(
    socket: &mut Socket,
) -> Result<Option<Value>, ModelError> {
    let value = receive_packet(socket).await?;
    if let Some(event) = &value
        && (!event["error"].is_null() || event["type"] == "error")
    {
        let code = event["error"]["code"]
            .as_u64()
            .or_else(|| event["code"].as_u64());
        let message = match code {
            Some(status @ 100..=599) => format!("Provider rejected the request ({status})"),
            _ => "Provider rejected the request".to_owned(),
        };
        return Err(match code.and_then(|v| i32::try_from(v).ok()) {
            Some(code) => ModelError::Rpc { code, message },
            None => ModelError::Protocol(message),
        });
    }
    Ok(value)
}

pub async fn receive(socket: &mut Socket) -> Result<Option<Value>, ModelError> {
    let value = receive_packet(socket).await?;
    if let Some(event) = &value {
        check_error(event, "Provider rejected the request")?;
    }
    Ok(value)
}

async fn receive_packet(socket: &mut Socket) -> Result<Option<Value>, ModelError> {
    while let Some(message) = socket.next().await {
        match message.map_err(ws_error)? {
            Message::Close(Some(frame)) if frame.code != CloseCode::Normal => {
                let code = u16::from(frame.code);
                return Err(ModelError::Transport(format!(
                    "WebSocket closed with code {code}"
                )));
            }
            Message::Close(_) => return Ok(None),
            Message::Ping(_) => socket.flush().await.map_err(ws_error)?,
            msg if msg.is_text() || msg.is_binary() => {
                let data = msg.into_data();
                let value = trace::json("websocket", None, data.len(), || {
                    serde_json::from_slice(&data)
                })
                .map_err(|_| invalid_response())?;
                return Ok(Some(value));
            }
            _ => {}
        }
    }
    Ok(None)
}

/// SSE data records, newline-delimited JSON or a single JSON response. The UTF-8
/// decoder sees complete lines even when a network chunk splits a code point.
pub struct Records {
    lines: stream::BoxStream<'static, io::Result<String>>,
    single: bool,
    pub done: bool,
}

pub(in crate::models) struct AttemptError {
    pub error: ModelError,
    pub limited: bool,
}

impl From<ModelError> for AttemptError {
    fn from(error: ModelError) -> Self {
        Self {
            error,
            limited: false,
        }
    }
}

impl AttemptError {
    pub(in crate::models) fn non_retryable(mut self) -> Self {
        self.limited = false;
        self
    }

    pub(in crate::models) fn provider(error: ModelError, value: &Value) -> Self {
        let limited = [&value["code"], &value["type"]].iter().any(|v| {
            v.as_u64() == Some(429)
                || matches!(
                    v.as_str(),
                    Some("429" | "rate_limit_exceeded" | "rate_limit_error" | "rate_limit")
                )
        });
        Self { error, limited }
    }
}

#[derive(Default)]
pub(in crate::models) struct Recovery(usize);

impl Recovery {
    pub fn retry(&mut self, error: ModelError) -> Result<(), ModelError> {
        if self.0 == super::MAX_RETRIES {
            return Err(error);
        }
        self.0 += 1;
        Ok(())
    }

    pub(in crate::models) fn attempts(&self) -> usize {
        self.0
    }
}

fn is_single_json_content_type(header: &HeaderValue) -> bool {
    header
        .as_bytes()
        .split(|&b| b == b';')
        .next()
        .unwrap_or_default()
        .trim_ascii()
        .eq_ignore_ascii_case(b"application/json")
}

impl Records {
    pub(in crate::models) async fn attempt(request: RequestBuilder) -> Result<Self, AttemptError> {
        let started = tokio::time::Instant::now();
        let response = request.send().await;
        tracing::debug!(
            request_ms = started.elapsed().as_millis(),
            "HTTP request to headers"
        );
        let response = response.map_err(|e| transport_error("HTTP request failed", &e))?;
        trace::http_status(response.status().as_u16());
        if !response.status().is_success() {
            let limited = response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS;
            return Err(AttemptError {
                error: http_error(response).await,
                limited,
            });
        }
        let single = response
            .headers()
            .get(CONTENT_TYPE)
            .is_some_and(is_single_json_content_type);
        let reader = response
            .bytes_stream()
            .map_err(io::Error::other)
            .into_async_read();
        let lines = futures::io::BufReader::new(reader).lines().boxed();
        Ok(Self {
            lines,
            single,
            done: false,
        })
    }

    pub(in crate::models) async fn next_attempt(&mut self) -> Result<Option<Value>, AttemptError> {
        if self.done {
            return Ok(None);
        }
        let mut data = String::new();
        while let Some(line) = self.lines.next().await {
            let line = line.map_err(|_| ModelError::Transport("HTTP stream interrupted".into()))?;
            if self.single {
                data.push_str(&line);
                data.push('\n');
            } else if line.is_empty() {
                if !data.trim().is_empty() {
                    break;
                }
                data.clear();
            } else if let Some(field) = line.strip_prefix("data:") {
                data.push_str(field.trim_start());
                data.push('\n');
            } else if line.starts_with([':', ' '])
                || line.starts_with("event:")
                || line.starts_with("id:")
                || line.starts_with("retry:")
            {
                continue;
            } else {
                data = line;
                break;
            }
        }
        let data = data.trim();
        if data == "[DONE]" {
            self.done = true;
            return Ok(None);
        }
        if data.is_empty() {
            return Ok(None);
        }
        let value = trace::json("http_record", None, data.len(), || {
            serde_json::from_str(data)
        })
        .map_err(|_| invalid_response())?;
        check_error(&value, "Provider reported an error").map_err(|e| {
            AttemptError::provider(
                e,
                if value["error"].is_null() {
                    &value
                } else {
                    &value["error"]
                },
            )
        })?;
        Ok(Some(value))
    }
}

#[cfg(test)]
mod ca_trust;

#[cfg(test)]
mod test_support {
    use tokio::{
        io::{AsyncRead, AsyncReadExt},
        process::Command,
    };

    // Proxy settings and trust roots are process-wide. Keep each policy
    // isolated from other tests, even under the parallel test harness.
    pub(super) fn isolated_test(module: &str, test: &str) -> Command {
        let (_, module) = module.split_once("::").unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .kill_on_drop(true)
            .arg("--exact")
            .arg(format!("{module}::{test}"))
            .arg("--include-ignored")
            .env_remove("REQUEST_METHOD");
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
            command.env_remove(key).env_remove(key.to_ascii_lowercase());
        }
        command
    }

    pub(super) async fn check_child(command: &mut Command) {
        let output = command.output().await.unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    pub(super) async fn request_head(socket: &mut (impl AsyncRead + Unpin)) -> String {
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            assert_ne!(socket.read_buf(&mut bytes).await.unwrap(), 0);
        }
        String::from_utf8(bytes).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn happy_eyeballs_uses_one_deadline_and_no_delay_on_fast_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = listener.local_addr().unwrap();
        let start = tokio::time::Instant::now();
        let socket = connect_addresses(&[], &[target]).await.unwrap();
        assert_eq!(socket.peer_addr().unwrap(), target);
        assert_eq!(start.elapsed(), Duration::ZERO);
        let ctx = Ctx {
            budget: None,
            execution_mode: Default::default(),
            command_origin: None,
            memory: Default::default(),
            session_id: "deadline".into(),
            generation_id: 1,
            deadline: start + Duration::from_secs(1),
            cancellation_token: Default::default(),
        };
        let mut events = output(ctx, |events| async move {
            tokio::time::sleep(Duration::from_millis(700)).await;
            events.emit(()).await?;
            std::future::pending().await
        });
        events.try_next().await.unwrap().unwrap();
        assert!(matches!(
            events.try_next().await,
            Err(ModelError::DeadlineExceeded)
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }

    #[test]
    fn debug_redacts_http_and_websocket_headers() {
        for (header, expected) in [
            ("authorization", "Bearer not-a-real-credential"),
            ("x-goog-api-key", "not-a-real-credential"),
            ("x-api-key", "not-a-real-credential"),
        ] {
            let client = Transport::new(
                "https://example.test/private-route",
                Some("not-a-real-credential"),
                header,
            )
            .unwrap();
            assert_eq!(client.headers[header], expected);
            assert!(client.headers[header].is_sensitive());
            assert!(!format!("{client:?}").contains("not-a-real-credential"));
            assert!(!format!("{client:?}").contains("private-route"));
        }
    }

    #[tokio::test]
    async fn records_matches_application_json_media_type_case_insensitively_only() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn serve_once(content_type: &'static str, body: &'static str) -> Records {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut req = [0u8; 1024];
                let _ = stream.read(&mut req).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            });
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            Records::attempt(client.get(format!("http://{addr}/")))
                .await
                .map_err(|e| e.error)
                .unwrap()
        }

        // Case-insensitive application/json must buffer multi-line JSON as one document.
        let mut pretty =
            serve_once("Application/JSON; charset=utf-8", "{\n  \"ok\": true\n}\n").await;
        assert_eq!(
            pretty.next_attempt().await.map_err(|e| e.error).unwrap(),
            Some(serde_json::json!({"ok": true}))
        );
        assert_eq!(
            pretty.next_attempt().await.map_err(|e| e.error).unwrap(),
            None
        );

        // Streaming JSONL media types share the `application/json` prefix but must stream line-by-line.
        for media_type in ["application/jsonl", "application/jsonlines; charset=utf-8"] {
            let mut stream = serve_once(media_type, "{\"n\":1}\n{\"n\":2}\n").await;
            assert_eq!(
                stream.next_attempt().await.map_err(|e| e.error).unwrap(),
                Some(serde_json::json!({"n": 1}))
            );
            assert_eq!(
                stream.next_attempt().await.map_err(|e| e.error).unwrap(),
                Some(serde_json::json!({"n": 2}))
            );
            assert_eq!(
                stream.next_attempt().await.map_err(|e| e.error).unwrap(),
                None
            );
        }
    }
}
