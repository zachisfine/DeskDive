//! Environment policy for model WebSockets. Diagnostic TCP probes bypass it.
use std::{env, io, net::IpAddr};

use hyper_util::client::proxy::matcher::{Intercept, Matcher};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_tungstenite::tungstenite::handshake::{client::Response, machine::TryParse};
use url::Url;
use zeroize::Zeroizing;

use super::{ModelError, connect_tcp};

fn select(origin: &Url) -> Result<Option<Intercept>, ModelError> {
    let (scheme, key) = match origin.scheme() {
        "ws" => ("http", "HTTP_PROXY"),
        "wss" => ("https", "HTTPS_PROXY"),
        _ => return Err(ModelError::Config("Invalid WebSocket endpoint".into())),
    };
    // Match hyper-util's CGI guard and uppercase precedence.
    if env::var_os("REQUEST_METHOD").is_some() {
        return Ok(None);
    }
    let variable = |key: &str| {
        env::var_os(key)
            .or_else(|| env::var_os(key.to_ascii_lowercase()))
            .filter(|value| !value.is_empty())
    };
    let Some(raw) = variable(key).or_else(|| variable("ALL_PROXY")) else {
        return Ok(None);
    };
    let target = format!("{scheme}://{}", origin.host().unwrap())
        .parse()
        .map_err(|_| ModelError::Config("Invalid WebSocket endpoint".into()))?;
    // Matcher silently skips unrecognized schemes. Parse the selected rule
    // without exclusions first so only a real NO_PROXY hit can bypass it.
    let invalid = || ModelError::Config("Invalid or unsupported WebSocket proxy".into());
    let proxy = Matcher::builder()
        .all(raw.into_string().map_err(|_| invalid())?)
        .build()
        .intercept(&target)
        .filter(|p| matches!(p.uri().scheme_str(), Some("http" | "socks5" | "socks5h")))
        .ok_or_else(invalid)?;
    if let Some(no) = variable("NO_PROXY") {
        let no = no.into_string().map_err(|_| invalid())?;
        // The matcher's domain wildcard doesn't include IP literals.
        if no.split(',').any(|s| s.trim() == "*")
            || Matcher::builder()
                .all(proxy.uri().to_string())
                .no(no)
                .build()
                .intercept(&target)
                .is_none()
        {
            return Ok(None);
        }
    }
    Ok(Some(proxy))
}

pub(super) async fn connect(origin: &Url) -> Result<TcpStream, ModelError> {
    let Some(proxy) = select(origin)? else {
        return connect_tcp(origin).await;
    };
    let invalid = || ModelError::Config("Invalid WebSocket proxy address".into());
    let mut endpoint = Url::parse(&proxy.uri().to_string()).map_err(|_| invalid())?;
    if endpoint.port_or_known_default().is_none() {
        endpoint.set_port(Some(1080)).map_err(|_| invalid())?;
    }
    let mut socket = connect_tcp(&endpoint)
        .await
        .map_err(|_| ModelError::Transport("Cannot reach WebSocket proxy".into()))?;
    if endpoint.scheme() == "http" {
        http_connect(&mut socket, origin, &proxy).await
    } else {
        socks5(&mut socket, origin, &proxy).await
    }
    .map_err(|_| ModelError::Transport("WebSocket proxy tunnel failed".into()))?;
    Ok(socket)
}

async fn http_connect(socket: &mut TcpStream, origin: &Url, proxy: &Intercept) -> io::Result<()> {
    let host = origin.host_str().ok_or(io::ErrorKind::InvalidInput)?;
    let port = origin
        .port_or_known_default()
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut request = Zeroizing::new(
        format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n").into_bytes(),
    );
    if let Some(auth) = proxy.basic_auth() {
        request.reserve(b"Proxy-Authorization: \r\n\r\n".len() + auth.as_bytes().len());
        request.extend_from_slice(b"Proxy-Authorization: ");
        request.extend_from_slice(auth.as_bytes());
        request.extend_from_slice(b"\r\n");
    }
    request.extend_from_slice(b"\r\n");
    socket.write_all(&request).await?;
    drop(request);

    let mut reader = socket.take(8192);
    let mut head = Vec::with_capacity(512);
    while reader.read_buf(&mut head).await? != 0 {
        // Tungstenite requires HTTP/1.1 for upgrades. CONNECT also allows
        // HTTP/1.0 responses with the same status line and header syntax.
        if head.starts_with(b"HTTP/1.0 ") {
            head[..8].copy_from_slice(b"HTTP/1.1");
        }
        if let Some((size, response)) = Response::try_parse(&head).map_err(io::Error::other)? {
            if size == head.len() && response.status().is_success() {
                return Ok(());
            }
            break;
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

fn socks_field(packet: &mut Vec<u8>, field: &str) -> io::Result<()> {
    packet.push(u8::try_from(field.len()).map_err(|_| io::ErrorKind::InvalidInput)?);
    packet.extend_from_slice(field.as_bytes());
    Ok(())
}

async fn socks5(socket: &mut TcpStream, origin: &Url, proxy: &Intercept) -> io::Result<()> {
    let auth = proxy.raw_auth();
    let method = if auth.is_some() { 2 } else { 0 };
    socket.write_all(&[5, 1, method]).await?;
    let mut ack = [0; 2];
    socket.read_exact(&mut ack).await?;
    if ack != [5, method] {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if let Some((user, pass)) = auth {
        let mut login = Zeroizing::new(Vec::with_capacity(3 + user.len() + pass.len()));
        login.push(1);
        socks_field(&mut login, user)?;
        socks_field(&mut login, pass)?;
        socket.write_all(&login).await?;
        drop(login);
        socket.read_exact(&mut ack).await?;
        if ack != [1, 0] {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }

    let mut request = vec![5, 1, 0]; // CONNECT
    if proxy.uri().scheme_str() == Some("socks5h")
        && let Some(domain) = origin.domain()
    {
        request.push(3);
        socks_field(&mut request, domain)?;
    } else {
        let (preferred, _) = super::resolve_tcp(origin).await?;
        match preferred
            .first()
            .ok_or(io::ErrorKind::AddrNotAvailable)?
            .ip()
        {
            IpAddr::V4(ip) => {
                request.push(1);
                request.extend_from_slice(&ip.octets());
            }
            IpAddr::V6(ip) => {
                request.push(4);
                request.extend_from_slice(&ip.octets());
            }
        }
    }
    let port = origin
        .port_or_known_default()
        .ok_or(io::ErrorKind::InvalidInput)?;
    request.extend_from_slice(&port.to_be_bytes());
    socket.write_all(&request).await?;

    let mut reply = [0; 4];
    socket.read_exact(&mut reply).await?;
    if reply[..3] != [5, 0, 0] {
        return Err(io::ErrorKind::ConnectionRefused.into());
    }
    // Consume the proxy's bound address and port before starting TLS or WS.
    let len = match reply[3] {
        1 => 4,
        3 => usize::from(socket.read_u8().await?),
        4 => 16,
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    socket.read_exact(&mut [0; 257][..len + 2]).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{io, time::Duration};

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        process::Command,
    };
    use tokio_tungstenite::{
        MaybeTlsStream,
        tungstenite::handshake::server::{Request, Response},
    };

    use crate::models::{
        ModelError,
        brain::{
            UsageMeter,
            transport::{
                Transport,
                test_support::{check_child, isolated_test, request_head},
            },
        },
    };

    const PROXY_CHILD: &str = "DESKDIVE_PROXY_TEST";

    fn proxy_command(test: &str) -> Command {
        let mut command = isolated_test(module_path!(), test);
        command.env(PROXY_CHILD, "1");
        command
    }

    async fn proxy_exchange(
        test: &str,
        key: &str,
        prefix: &str,
        client: impl Future<Output = ()>,
        server: impl AsyncFnOnce(TcpListener),
    ) {
        if std::env::var_os(PROXY_CHILD).is_some() {
            return client.await;
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut command = proxy_command(test);
        command.env(key, format!("{prefix}{}", listener.local_addr().unwrap()));
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(check_child(&mut command), server(listener));
        })
        .await
        .unwrap();
    }

    async fn expect_bytes(stream: &mut TcpStream, expected: &[u8]) {
        let mut bytes = vec![0; expected.len()];
        stream.read_exact(&mut bytes).await.unwrap();
        assert_eq!(bytes, expected);
    }

    #[tokio::test]
    async fn http_connect_separates_credentials_and_excludes_public_headers() {
        proxy_exchange(
            "http_connect_separates_credentials_and_excludes_public_headers",
            "http_proxy",
            "http://tunnel:p%40ss@",
            async {
                let mut transport =
                    Transport::new("ws://model.invalid", Some("origin-key"), "authorization")
                        .unwrap();
                transport.public_http_headers = toml::from_str("x-project = 'http-only'").unwrap();
                let ws = transport.connect("/stream?model=abc").await.unwrap();
                let MaybeTlsStream::Plain(stream) = ws.get_ref() else {
                    panic!()
                };
                assert!(stream.nodelay().unwrap());
            },
            async |listener| {
                let (mut stream, _) = listener.accept().await.unwrap();
                assert_eq!(
                    request_head(&mut stream).await,
                    concat!(
                        "CONNECT model.invalid:80 HTTP/1.1\r\n",
                        "Host: model.invalid:80\r\n",
                        "Proxy-Authorization: Basic dHVubmVsOnBAc3M=\r\n\r\n",
                    )
                );
                stream
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await
                    .unwrap();
                tokio_tungstenite::accept_hdr_async(stream, |req: &Request, res: Response| {
                    assert_eq!(req.uri(), "/stream?model=abc");
                    assert_eq!(req.headers()["authorization"], "Bearer origin-key");
                    assert!(!req.headers().contains_key("proxy-authorization"));
                    assert!(!req.headers().contains_key("x-project"));
                    Ok(res)
                })
                .await
                .unwrap();
            },
        )
        .await;
    }

    #[tokio::test]
    async fn socks5_resolves_localhost_to_a_loopback_address() {
        proxy_exchange(
            "socks5_resolves_localhost_to_a_loopback_address",
            "ALL_PROXY",
            "socks5://",
            async {
                Transport::new("ws://localhost:8765", None, "authorization")
                    .unwrap()
                    .connect("")
                    .await
                    .unwrap();
            },
            async |listener| {
                let (mut stream, _) = listener.accept().await.unwrap();
                expect_bytes(&mut stream, &[5, 1, 0]).await;
                stream.write_all(&[5, 0]).await.unwrap();
                expect_bytes(&mut stream, &[5, 1, 0]).await;
                match stream.read_u8().await.unwrap() {
                    1 => assert_eq!(stream.read_u32().await.unwrap(), 0x7f000001),
                    4 => assert_eq!(stream.read_u128().await.unwrap(), 1),
                    other => panic!("expected a local IP address, got address type {other}"),
                }
                assert_eq!(stream.read_u16().await.unwrap(), 8765);
                stream
                    .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80])
                    .await
                    .unwrap();
                tokio_tungstenite::accept_async(stream).await.unwrap();
            },
        )
        .await;
    }

    #[tokio::test]
    async fn socks5h_authenticates_and_delegates_dns_to_the_proxy() {
        proxy_exchange(
            "socks5h_authenticates_and_delegates_dns_to_the_proxy",
            "all_proxy",
            "socks5h://tunnel:p%40ss@",
            async {
                Transport::new("ws://model.invalid", Some("origin-key"), "authorization")
                    .unwrap()
                    .connect("")
                    .await
                    .unwrap();
            },
            async |listener| {
                let (mut stream, _) = listener.accept().await.unwrap();
                expect_bytes(&mut stream, &[5, 1, 2]).await;
                stream.write_all(&[5, 2]).await.unwrap();
                expect_bytes(&mut stream, b"\x01\x06tunnel\x04p@ss").await;
                stream.write_all(&[1, 0]).await.unwrap();
                expect_bytes(&mut stream, b"\x05\x01\x00\x03\x0dmodel.invalid\x00\x50").await;
                stream
                    .write_all(b"\x05\x00\x00\x03\x05bound\x00\x50")
                    .await
                    .unwrap();
                tokio_tungstenite::accept_hdr_async(stream, |req: &Request, res: Response| {
                    assert_eq!(req.headers()["authorization"], "Bearer origin-key");
                    assert!(!req.headers().contains_key("proxy-authorization"));
                    Ok(res)
                })
                .await
                .unwrap();
            },
        )
        .await;
    }

    #[tokio::test]
    async fn no_proxy_bypasses_connect_for_cidr_and_wildcard() {
        if std::env::var_os(PROXY_CHILD).is_none() {
            for (key, value) in [
                ("no_proxy", "other.invalid, 127.0.0.0/8"),
                ("NO_PROXY", "*"),
            ] {
                let mut command = proxy_command("no_proxy_bypasses_connect_for_cidr_and_wildcard");
                command
                    .env("HTTP_PROXY", "http://127.0.0.1:0")
                    .env(key, value);
                check_child(&mut command).await;
            }
            return;
        }
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", origin.local_addr().unwrap());
        let transport = Transport::new(&url, None, "authorization").unwrap();
        let server = async {
            let (tcp, _) = origin.accept().await.unwrap();
            tokio_tungstenite::accept_async(tcp).await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(async { transport.connect("").await.unwrap() }, server);
        })
        .await
        .unwrap();
    }

    async fn rejected_proxy() -> ModelError {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", origin.local_addr().unwrap());
        let transport = Transport::new(&url, Some("origin-key"), "authorization").unwrap();
        let meter = UsageMeter::default();
        let error = tokio::select! {
            _ = origin.accept() => panic!("proxy bypassed"),
            result = transport.connect_metered("", true, Some(&meter)) => result.unwrap_err(),
        };
        assert_eq!(meter.snapshot().retries, 0);
        let message = format!("{error:?}");
        assert!(!message.contains("private") && !message.contains("origin-key"));
        error
    }

    #[tokio::test]
    async fn unsupported_proxy_scheme_never_dials_direct() {
        if std::env::var_os(PROXY_CHILD).is_none() {
            for scheme in ["ftp", "socks4", "https"] {
                let mut command = proxy_command("unsupported_proxy_scheme_never_dials_direct");
                command.env(
                    "HTTP_PROXY",
                    format!("{scheme}://user:private@127.0.0.1:8080"),
                );
                check_child(&mut command).await;
            }
            return;
        }
        assert!(matches!(rejected_proxy().await, ModelError::Config(_)));
    }

    #[tokio::test]
    async fn failed_connect_never_retries_or_dials_direct() {
        const RESPONSES: [&str; 3] = ["407 private", "503 private", "2000 invalid"];
        proxy_exchange(
            "failed_connect_never_retries_or_dials_direct",
            "HTTP_PROXY",
            "http://user:private@",
            async {
                for _ in RESPONSES {
                    assert!(matches!(rejected_proxy().await, ModelError::Transport(_)));
                }
            },
            async |listener| {
                for status in RESPONSES {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    assert!(request_head(&mut stream).await.starts_with("CONNECT "));
                    stream
                        .write_all(format!("HTTP/1.1 {status}\r\n\r\n").as_bytes())
                        .await
                        .unwrap();
                    assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
                }
            },
        )
        .await;
    }

    #[tokio::test]
    async fn failed_socks5_connect_never_upgrades_or_dials_direct() {
        proxy_exchange(
            "failed_socks5_connect_never_upgrades_or_dials_direct",
            "HTTP_PROXY",
            "socks5://",
            async { assert!(matches!(rejected_proxy().await, ModelError::Transport(_))) },
            async |listener| {
                let (mut stream, _) = listener.accept().await.unwrap();
                expect_bytes(&mut stream, &[5, 1, 0]).await;
                stream.write_all(&[5, 0]).await.unwrap();
                expect_bytes(&mut stream, &[5, 1, 0, 1, 127, 0, 0, 1]).await;
                stream.read_u16().await.unwrap();
                stream
                    .write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0])
                    .await
                    .unwrap();
                // A close with an unread bound address can reset TCP.
                match stream.read(&mut [0]).await {
                    Ok(n) => assert_eq!(n, 0),
                    Err(e) => assert_eq!(e.kind(), io::ErrorKind::ConnectionReset),
                }
            },
        )
        .await;
    }

    #[tokio::test]
    async fn origin_503_retries_once_through_a_new_tunnel() {
        proxy_exchange(
            "origin_503_retries_once_through_a_new_tunnel",
            "HTTP_PROXY",
            "http://",
            async {
                let meter = UsageMeter::default();
                let transport =
                    Transport::new("ws://model.invalid", None, "authorization").unwrap();
                let error = transport
                    .connect_metered("", true, Some(&meter))
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("HTTP 503"));
                assert_eq!(meter.snapshot().retries, 1);
            },
            async |listener| {
                for version in ["1.0", "1.1"] {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    assert!(
                        request_head(&mut stream)
                            .await
                            .starts_with("CONNECT model.invalid:80 ")
                    );
                    stream
                        .write_all(format!("HTTP/{version} 200 OK\r\n\r\n").as_bytes())
                        .await
                        .unwrap();
                    assert!(request_head(&mut stream).await.starts_with("GET / "));
                    stream
                        .write_all(b"HTTP/1.1 503 Unavailable\r\n\r\n")
                        .await
                        .unwrap();
                }
            },
        )
        .await;
    }
}
