//! The requests that aren't plain HTTP: WebSocket conversations and gRPC calls.
//!
//! A WebSocket request connects (with the request's headers and the cookie jar's
//! cookies), sends its messages in order, waiting for the server where a
//! `=== wait-for-server` line says so, and then keeps listening until the server closes
//! the connection or the request is cancelled. The response tab shows the conversation as
//! it goes: `→` what was sent, `←` what came back, each with its time.
//!
//! A gRPC request runs [`grpcurl`](https://github.com/fullstorydev/grpcurl): the server's
//! reflection describes its services, or the request's `# @proto` file does. Headers go as
//! metadata and the body is the JSON message; what grpcurl prints (one JSON message, or
//! several for a server stream) is the response, shown as it comes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context as _, Result, anyhow, bail};
use futures::channel::mpsc::UnboundedSender;
use futures::{AsyncBufReadExt as _, AsyncWriteExt as _, StreamExt as _};

use crate::cookies::Jar;
use crate::parse::{self, WsMessage};
use crate::{Arrived, Exchange, Resolved};

/// The response so far, as the response tab's streaming shows it: a head first, then text.
struct Progress {
    updates: UnboundedSender<Arrived>,
    head: Option<Exchange>,
    status: String,
    started: Instant,
}

impl Progress {
    fn new(updates: UnboundedSender<Arrived>) -> Self {
        Self { updates, head: None, status: String::new(), started: Instant::now() }
    }

    /// Shows the response's head: what it is and, for a WebSocket, the handshake's headers.
    fn start(&mut self, status: u16, reason: &str, headers: Vec<(String, String)>) {
        self.head = Some(Exchange { status, reason: reason.to_string(), elapsed: self.started.elapsed(), headers, body: Vec::new(), received: 0, spilled: None });
    }

    fn push(&mut self, status: String, text: &str) {
        self.status = status;
        let head = self.head.take();
        self.updates.unbounded_send(Arrived { status: self.status.clone(), head, bytes: text.as_bytes().to_vec(), binary: false }).ok();
    }
}

/// `12:00:01.123`.
fn clock() -> String {
    chrono::Local::now().format("%H:%M:%S%.3f").to_string()
}

/// Talks to the WebSocket server at `request.url`. The transcript is the response's body.
pub async fn websocket(request: &Resolved, jar: Option<Arc<Mutex<Jar>>>, updates: UnboundedSender<Arrived>) -> Result<Exchange> {
    use async_tungstenite::tungstenite::{Message, client::IntoClientRequest as _, http::HeaderName, http::HeaderValue};

    let url = http_client::Url::parse(&request.url).with_context(|| format!("invalid WebSocket URL {}", request.url))?;
    if !matches!(url.scheme(), "ws" | "wss") {
        bail!("a WebSocket URL starts with ws:// or wss://, not {}://", url.scheme());
    }
    let host = url.host_str().context("the URL has no host")?.to_string();
    let port = url.port_or_known_default().unwrap_or(if url.scheme() == "wss" { 443 } else { 80 });
    let mut handshake = request.url.as_str().into_client_request()?;
    for (name, value) in &request.headers {
        let value = HeaderValue::from_str(value).with_context(|| format!("invalid value for header {name}"))?;
        let name = HeaderName::from_bytes(name.as_bytes()).with_context(|| format!("invalid header name {name}"))?;
        handshake.headers_mut().insert(name, value);
    }
    if !request.no_cookie_jar
        && let Some(jar) = &jar
        && let Some(cookies) = jar.lock().ok().and_then(|mut jar| jar.header(&url, chrono::Utc::now().timestamp()))
    {
        let existing = handshake.headers().get("cookie").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        let merged = crate::cookies::merge(&existing, &cookies);
        handshake.headers_mut().insert("cookie", HeaderValue::from_str(&merged)?);
    }

    let mut progress = Progress::new(updates);
    let stream = tokio::net::TcpStream::connect((host.as_str(), port)).await.with_context(|| format!("cannot connect to {host}:{port}"))?;
    let (mut socket, response) = async_tungstenite::tokio::client_async_tls_with_connector_and_config(handshake, stream, Some(Arc::new(http_client_tls::tls_config()).into()), None)
        .await
        .context("the WebSocket handshake failed")?;
    let headers: Vec<(String, String)> = response.headers().iter().map(|(k, v)| (k.to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned())).collect();
    progress.start(101, "Switching Protocols", headers.clone());

    let mut transcript = String::new();
    let (mut sent, mut received) = (0usize, 0usize);
    let status = |sent: usize, received: usize, started: Instant| format!("WebSocket · open · {sent} sent, {received} received · {} ms", started.elapsed().as_millis());
    let note = |progress: &mut Progress, transcript: &mut String, line: String, sent: usize, received: usize| {
        transcript.push_str(&line);
        progress.push(status(sent, received, progress.started), &line);
    };
    note(&mut progress, &mut transcript, format!("· {} connected to {}\n", clock(), request.url), sent, received);

    let messages: Vec<WsMessage> = request.body.as_deref().map(parse::websocket_messages).unwrap_or_default();
    let mut closed = None;
    'conversation: for message in messages {
        let mut waiting = message.wait_for_server;
        while waiting > 0 {
            match socket.next().await {
                Some(Ok(incoming)) => {
                    if let Some(line) = describe_incoming(&incoming) {
                        received += 1;
                        waiting -= 1;
                        note(&mut progress, &mut transcript, line, sent, received);
                    }
                    if let Message::Close(frame) = incoming {
                        closed = Some(frame.map(|f| format!("{} {}", u16::from(f.code), f.reason)).unwrap_or_default());
                        break 'conversation;
                    }
                }
                Some(Err(error)) => return Err(anyhow!(error).context("the connection failed")),
                None => break 'conversation,
            }
        }
        socket.send(Message::text(message.text.clone())).await.context("cannot send a message")?;
        sent += 1;
        note(&mut progress, &mut transcript, format!("→ {}  {}\n", clock(), message.text), sent, received);
    }
    // Then listen until the server closes, or the request is cancelled (which drops this).
    while closed.is_none() {
        match socket.next().await {
            Some(Ok(incoming)) => {
                if let Message::Close(frame) = &incoming {
                    closed = Some(frame.as_ref().map(|f| format!("{} {}", u16::from(f.code), f.reason)).unwrap_or_default());
                    break;
                }
                if let Message::Ping(payload) = &incoming {
                    socket.send(Message::Pong(payload.clone())).await.ok();
                }
                if let Some(line) = describe_incoming(&incoming) {
                    received += 1;
                    note(&mut progress, &mut transcript, line, sent, received);
                }
            }
            Some(Err(error)) => {
                note(&mut progress, &mut transcript, format!("· {} the connection failed: {error}\n", clock()), sent, received);
                break;
            }
            None => break,
        }
    }
    let closing = format!("· {} closed by the server{}\n", clock(), closed.filter(|c| !c.trim().is_empty()).map(|c| format!(" ({})", c.trim())).unwrap_or_default());
    note(&mut progress, &mut transcript, closing, sent, received);
    let body = transcript.into_bytes();
    Ok(Exchange { status: 101, reason: "Switching Protocols".into(), elapsed: progress.started.elapsed(), headers, received: body.len(), body, spilled: None })
}

/// The transcript line of a message from the server; `None` for control frames.
fn describe_incoming(message: &async_tungstenite::tungstenite::Message) -> Option<String> {
    use async_tungstenite::tungstenite::Message;
    match message {
        Message::Text(text) => Some(format!("← {}  {}\n", clock(), text.as_str())),
        Message::Binary(bytes) => Some(format!("← {}  ({} bytes of binary data)\n", clock(), bytes.len())),
        _ => None,
    }
}

/// Where a gRPC request goes: `host:port`, the method, and whether over plain HTTP/2.
#[derive(Debug, PartialEq, Eq)]
pub struct GrpcTarget {
    pub address: String,
    pub method: String,
    pub plaintext: bool,
}

/// `localhost:5001/greet.Greeter/SayHello`, `grpc://…` or `http://…` (plain HTTP/2),
/// `grpcs://…` or `https://…` (TLS). Without a scheme, local hosts are plain and others
/// use TLS. Without a port, 80 or 443.
pub fn grpc_target(url: &str) -> Result<GrpcTarget> {
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
        None => (None, url),
    };
    let (address, method) = rest.split_once('/').context("a gRPC request names its method: GRPC host:port/package.Service/Method")?;
    let method = method.trim_matches('/');
    if method.is_empty() || !method.contains(['/', '.']) {
        bail!("{method:?} is not a method: write package.Service/Method");
    }
    let host = address.rsplit_once(':').filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit())).map_or(address, |(host, _)| host);
    let local = matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "0.0.0.0") || host.ends_with(".localhost");
    let plaintext = match scheme.as_deref() {
        Some("http" | "grpc") => true,
        Some("https" | "grpcs") => false,
        Some(other) => bail!("{other}:// isn't a gRPC scheme (grpc://, grpcs://, http:// or https://)"),
        None => local,
    };
    let address = if host.len() == address.len() { format!("{address}:{}", if plaintext { 80 } else { 443 }) } else { address.to_string() };
    Ok(GrpcTarget { address, method: method.to_string(), plaintext })
}

/// grpcurl's arguments for `request`, whose `.http` file is in `dir`. The message goes on
/// its standard input (`-d @`).
pub fn grpcurl_args(request: &Resolved, dir: &Path) -> Result<Vec<String>> {
    let target = grpc_target(&request.url)?;
    let mut args = vec!["-format-error".to_string()];
    if target.plaintext {
        args.push("-plaintext".into());
    }
    for (name, value) in &request.headers {
        args.extend(["-H".to_string(), format!("{name}: {value}")]);
    }
    if let Some(proto) = &request.proto {
        let path = dir.join(proto);
        for import in &request.import_paths {
            args.extend(["-import-path".to_string(), dir.join(import).to_string_lossy().into_owned()]);
        }
        if request.import_paths.is_empty()
            && let Some(parent) = path.parent()
        {
            args.extend(["-import-path".to_string(), parent.to_string_lossy().into_owned()]);
        }
        args.extend(["-proto".to_string(), path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()]);
    }
    args.extend(["-d".to_string(), "@".to_string(), target.address, target.method]);
    Ok(args)
}

/// How to get grpcurl, for the message when it is missing.
pub const GRPCURL_INSTALL: &str = "brew install grpcurl, or go install github.com/fullstorydev/grpcurl/cmd/grpcurl@latest";

/// Calls the gRPC method of `request` with grpcurl.
pub async fn grpc(request: &Resolved, dir: PathBuf, updates: UnboundedSender<Arrived>) -> Result<Exchange> {
    let args = grpcurl_args(request, &dir)?;
    let mut progress = Progress::new(updates);
    let mut command = smol::process::Command::from(forge_process::command("grpcurl", &[]));
    command.args(&args).current_dir(&dir).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => bail!("gRPC requests need grpcurl, which isn't installed: {GRPCURL_INSTALL}"),
        Err(error) => return Err(anyhow!(error).context("cannot start grpcurl")),
    };
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(request.body.as_deref().unwrap_or("{}").as_bytes()).await.ok();
        stdin.close().await.ok();
    }
    progress.start(0, "gRPC", Vec::new());
    let stderr = child.stderr.take();
    let errors = smol::spawn(async move {
        let mut text = String::new();
        if let Some(stderr) = stderr {
            let mut lines = smol::io::BufReader::new(stderr).lines();
            while let Some(Ok(line)) = lines.next().await {
                text.push_str(&line);
                text.push('\n');
            }
        }
        text
    });
    let mut body = String::new();
    let mut messages = 0;
    if let Some(stdout) = child.stdout.take() {
        let mut lines = smol::io::BufReader::new(stdout).lines();
        while let Some(Ok(line)) = lines.next().await {
            if line.trim() == "}" {
                messages += 1;
            }
            let line = format!("{line}\n");
            body.push_str(&line);
            progress.push(format!("gRPC · {messages} message{} · {} ms", if messages == 1 { "" } else { "s" }, progress.started.elapsed().as_millis()), &line);
        }
    }
    let status = child.status().await?;
    let errors = errors.await;
    let elapsed = progress.started.elapsed();
    let (status, reason) = if status.success() {
        (200, "OK".to_string())
    } else {
        let code = errors.lines().find_map(|l| l.trim().strip_prefix("Code: ")).unwrap_or("Failed").to_string();
        let message = errors.lines().find_map(|l| l.trim().strip_prefix("Message: ")).map(str::to_string);
        if body.is_empty() {
            body = errors.trim_end().to_string();
            body.push('\n');
        }
        (500, match message {
            Some(message) => format!("{code}: {message}"),
            None => code,
        })
    };
    let body = body.into_bytes();
    Ok(Exchange { status, reason, elapsed, headers: Vec::new(), received: body.len(), body, spilled: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grpc_targets() {
        assert_eq!(grpc_target("localhost:5001/greet.Greeter/SayHello").unwrap(), GrpcTarget { address: "localhost:5001".into(), method: "greet.Greeter/SayHello".into(), plaintext: true });
        assert_eq!(grpc_target("api.example.com/pkg.Svc/Get").unwrap(), GrpcTarget { address: "api.example.com:443".into(), method: "pkg.Svc/Get".into(), plaintext: false });
        assert!(grpc_target("grpc://h:1/pkg.Svc.Get").unwrap().plaintext);
        assert!(!grpc_target("https://localhost:7001/pkg.Svc/Get").unwrap().plaintext);
        assert!(grpc_target("localhost:5001").is_err());
        assert!(grpc_target("ftp://h/pkg.S/M").is_err());
    }

    #[test]
    fn grpcurl_arguments() {
        let request = Resolved {
            method: "GRPC".into(),
            url: "localhost:5001/greet.Greeter/SayHello".into(),
            headers: vec![("authorization".into(), "Bearer x".into())],
            proto: Some("protos/greet.proto".into()),
            ..Default::default()
        };
        let args = grpcurl_args(&request, Path::new("/api")).unwrap();
        assert_eq!(
            args,
            ["-format-error", "-plaintext", "-H", "authorization: Bearer x", "-import-path", "/api/protos", "-proto", "greet.proto", "-d", "@", "localhost:5001", "greet.Greeter/SayHello"]
        );
    }

    /// A conversation with a local echo server.
    #[test]
    fn talks_to_a_websocket_server() {
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = async_tungstenite::tokio::accept_async(stream).await.unwrap();
                socket.send(async_tungstenite::tungstenite::Message::text("welcome")).await.unwrap();
                for _ in 0..2 {
                    let Some(Ok(message)) = socket.next().await else { return };
                    socket.send(async_tungstenite::tungstenite::Message::text(format!("echo {}", message.to_text().unwrap()))).await.unwrap();
                }
                socket.close(None).await.ok();
            });
            let request = Resolved {
                method: "WEBSOCKET".into(),
                url: format!("ws://127.0.0.1:{port}/ws"),
                body: Some("=== wait-for-server\none\n===\ntwo".into()),
                ..Default::default()
            };
            let (tx, mut rx) = futures::channel::mpsc::unbounded();
            let exchange = websocket(&request, None, tx).await.unwrap();
            let transcript = String::from_utf8(exchange.body).unwrap();
            let lines: Vec<&str> = transcript.lines().map(|l| l.split("  ").nth(1).unwrap_or(l)).collect();
            assert_eq!(lines[1..6], ["welcome", "one", "two", "echo one", "echo two"], "{transcript}");
            assert!(transcript.contains("← "), "{transcript}");
            assert!(transcript.lines().last().unwrap().contains("closed by the server"));
            assert_eq!(exchange.status, 101);
            // The tab got the head first.
            assert!(rx.next().await.unwrap().head.is_some());
        });
    }
}
