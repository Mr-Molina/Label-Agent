//! WebSocket session client for Gemini 3.8 Live (`BidiGenerateContent`).
//!
//! Wraps `tungstenite` with `rustls` (`ring` crypto provider + `webpki-roots`)
//! and exposes [`LiveSession`] with non-blocking timeout polling so audio
//! capture and playback interleave cleanly.

use std::fmt;
use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::Once;
use std::time::Duration;

use serde_json::Value;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::Error as WsError;
use tungstenite::Message;
use tungstenite::WebSocket;

use crate::error::VoiceError;
use crate::live_protocol::parse_server_message;
use crate::live_protocol::LiveServerEvent;

/// Base Gemini `BidiGenerateContent` `v1beta` WebSocket endpoint URL.
pub const DEFAULT_GEMINI_LIVE_WS_BASE: &str = concat!(
    "wss://generativelanguage.googleapis.com/ws/",
    "google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent",
);

static INIT_RUSTLS_PROVIDER: Once = Once::new();

fn ensure_rustls_ring_provider() {
    INIT_RUSTLS_PROVIDER.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Abstract bidirectional JSON/event session for Gemini Live streaming.
pub trait LiveSession: Send {
    /// Serializes and sends a client JSON message over the live stream.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::AudioCapture`] if serialization or socket send
    /// fails.
    fn send_json(&mut self, msg: &Value) -> Result<(), VoiceError>;

    /// Polls for incoming server frames up to `timeout` and parses events.
    ///
    /// Returns `Ok(Vec::new())` when no frame arrives before `timeout`.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::AudioCapture`] on socket failure, unexpected close,
    /// invalid UTF-8 binary frames, or malformed server JSON.
    fn try_recv_events(&mut self, timeout: Duration) -> Result<Vec<LiveServerEvent>, VoiceError>;

    /// Gracefully closes the live session transport.
    fn close(&mut self);
}

/// Synchronous `tungstenite` WebSocket implementation of [`LiveSession`].
#[non_exhaustive]
pub struct TungsteniteLiveSession {
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
}

impl fmt::Debug for TungsteniteLiveSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TungsteniteLiveSession")
            .field("can_read", &self.socket.can_read())
            .field("can_write", &self.socket.can_write())
            .finish_non_exhaustive()
    }
}

impl TungsteniteLiveSession {
    /// Connects to the default Gemini Live WebSocket endpoint using `api_key`.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::AudioCapture`] if `api_key` is empty or if the
    /// TLS/WebSocket handshake fails.
    pub fn connect(api_key: &str) -> Result<Self, VoiceError> {
        if api_key.trim().is_empty() {
            return Err(VoiceError::AudioCapture {
                message: "Gemini Live API key must not be empty".to_owned(),
            });
        }
        let url = format!("{DEFAULT_GEMINI_LIVE_WS_BASE}?key={api_key}");
        Self::connect_url(&url)
    }

    /// Connects to an explicit `ws://` or `wss://` WebSocket endpoint URL.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::AudioCapture`] if `ws_url` is empty or if the
    /// WebSocket handshake fails.
    pub fn connect_url(ws_url: &str) -> Result<Self, VoiceError> {
        if ws_url.trim().is_empty() {
            return Err(VoiceError::AudioCapture {
                message: "WebSocket URL must not be empty".to_owned(),
            });
        }
        ensure_rustls_ring_provider();
        let (socket, _) = tungstenite::connect(ws_url).map_err(|err| VoiceError::AudioCapture {
            message: format!(
                "Gemini Live WebSocket connect failed: {}",
                redact_ws_url_secrets(&err.to_string())
            ),
        })?;
        Ok(Self { socket })
    }
}

/// Redacts any `key=<secret>` query parameter values from WebSocket error text.
#[must_use]
fn redact_ws_url_secrets(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(idx) = rest.find("key=") {
        out.push_str(&rest[..idx]);
        let after_eq = &rest[idx + 4..];
        let secret_len = after_eq
            .find(|c: char| c == '&' || c.is_whitespace() || c == '"' || c == '\'')
            .unwrap_or(after_eq.len());
        if secret_len == 0 {
            out.push_str("key=");
        } else {
            out.push_str("key=[REDACTED]");
        }
        rest = &after_eq[secret_len..];
    }
    out.push_str(rest);
    out
}

fn set_socket_read_timeout(
    stream: &MaybeTlsStream<TcpStream>,
    timeout: Duration,
) -> Result<(), VoiceError> {
    // Linux setsockopt(SO_RCVTIMEO) treats zero as infinite timeout; clamp to 1ms.
    let bounded = timeout.max(Duration::from_millis(1));
    let res = match stream {
        MaybeTlsStream::Plain(tcp) => tcp.set_read_timeout(Some(bounded)),
        MaybeTlsStream::Rustls(tls) => tls.get_ref().set_read_timeout(Some(bounded)),
        _ => Ok(()),
    };
    res.map_err(|err| VoiceError::AudioCapture {
        message: format!("failed to set WebSocket read timeout: {err}"),
    })
}

impl LiveSession for TungsteniteLiveSession {
    fn send_json(&mut self, msg: &Value) -> Result<(), VoiceError> {
        self.socket
            .send(Message::Text(msg.to_string()))
            .map_err(|err| VoiceError::AudioCapture {
                message: format!("Gemini Live WebSocket send failed: {err}"),
            })
    }

    fn try_recv_events(&mut self, timeout: Duration) -> Result<Vec<LiveServerEvent>, VoiceError> {
        set_socket_read_timeout(self.socket.get_ref(), timeout)?;
        loop {
            match self.socket.read() {
                Ok(Message::Text(text)) => return parse_server_message(&text),
                Ok(Message::Binary(bytes)) => {
                    let text =
                        std::str::from_utf8(&bytes).map_err(|err| VoiceError::AudioCapture {
                            message: format!("Gemini Live binary frame was not UTF-8: {err}"),
                        })?;
                    return parse_server_message(text);
                }
                Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => continue,
                Ok(Message::Close(_)) => {
                    return Err(VoiceError::AudioCapture {
                        message: "Gemini Live WebSocket closed by remote peer".to_owned(),
                    });
                }
                Err(WsError::Io(io_err))
                    if matches!(io_err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    return Ok(Vec::new());
                }
                Err(err) => {
                    return Err(VoiceError::AudioCapture {
                        message: format!("Gemini Live WebSocket read failed: {err}"),
                    });
                }
            }
        }
    }

    fn close(&mut self) {
        let _ = self.socket.close(None);
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use serde_json::json;

    use super::*;

    #[test]
    fn test_connect_validation_rejects_empty_inputs() {
        assert!(TungsteniteLiveSession::connect("   ").is_err());
        assert!(TungsteniteLiveSession::connect_url("").is_err());
    }

    #[test]
    fn test_connect_url_error_redacts_key_query_secret() {
        assert_eq!(
            redact_ws_url_secrets(
                "request failed for wss://example.com/ws?key=super-secret-123&alt=json"
            ),
            "request failed for wss://example.com/ws?key=[REDACTED]&alt=json"
        );
        let err = TungsteniteLiveSession::connect_url(
            "not a valid ws url://host/ws?key=super-secret-123",
        )
        .expect_err("malformed URL must fail");
        let display = err.to_string();
        assert!(
            !display.contains("super-secret-123"),
            "VoiceError leaked key secret: {display}"
        );
    }

    #[test]
    fn test_loopback_ws_send_recv_timeout_and_binary_text_frames() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback port");
        let addr = listener.local_addr().expect("local addr");

        let server_handle = thread::spawn(move || {
            let (tcp_stream, _) = listener.accept().expect("accept client");
            let mut ws = tungstenite::accept(tcp_stream).expect("accept ws handshake");

            let client_msg = ws.read().expect("read setup from client");
            assert!(
                matches!(client_msg, Message::Text(ref txt) if txt.contains("setup")),
                "expected setup text frame, got {client_msg:?}"
            );

            // Send setupComplete as a Text frame.
            ws.send(Message::Text(r#"{"setupComplete":{}}"#.to_owned()))
                .expect("send setupComplete");

            // Pause longer than client's short poll timeout to test WouldBlock.
            thread::sleep(Duration::from_millis(60));

            // Gemini Live sends UTF-8 JSON in Binary frames in some deployments.
            let payload = json!({
                "serverContent": {
                    "outputTranscription": { "text": "Loopback ok" },
                    "turnComplete": true
                }
            })
            .to_string();
            ws.send(Message::Binary(payload.into_bytes()))
                .expect("send binary json");

            let _ = ws.read();
        });

        let url = format!("ws://{addr}");
        let mut session = TungsteniteLiveSession::connect_url(&url).expect("connect loopback ws");
        session
            .send_json(&json!({ "setup": { "model": "models/gemini-3.8-live" } }))
            .expect("send setup");

        let first = session
            .try_recv_events(Duration::from_millis(200))
            .expect("recv setupComplete");
        assert_eq!(first, vec![LiveServerEvent::SetupComplete]);

        // Short timeout should return empty Vec without error while server sleeps 60ms.
        let idle = session
            .try_recv_events(Duration::from_millis(10))
            .expect("timeout poll should yield Ok(empty)");
        assert!(idle.is_empty(), "expected empty idle poll, got {idle:?}");

        // Next poll receives the Binary UTF-8 JSON frame.
        let mut collected = Vec::new();
        for _ in 0..10 {
            let batch = session
                .try_recv_events(Duration::from_millis(100))
                .expect("recv binary frame");
            if !batch.is_empty() {
                collected = batch;
                break;
            }
        }
        assert_eq!(
            collected,
            vec![
                LiveServerEvent::OutputTranscript("Loopback ok".to_owned()),
                LiveServerEvent::TurnComplete,
            ]
        );

        session.close();
        server_handle.join().expect("server thread join");
    }
}
