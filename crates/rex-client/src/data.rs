use std::io;
use std::pin::Pin;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

use crate::transport::BoxIo;
use crate::{CALL_TIMEOUT, Endpoint, Error, Result};

const HELLO: u8 = 0x01;
const RESUME: u8 = 0x02;
const WELCOME: u8 = 0x81;
const REJECT: u8 = 0x82;

// Allow three seconds for a reply after probing a quiet pane.
const PING_INTERVAL: Duration = Duration::from_secs(2);
const IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a closing stream waits for its close frame to go out.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// An open `rex.data.terminal.v1` stream. The bytes are a Ghostty snapshot
/// followed by VT output, with Rex's own `ESC _ rex1;<nonce>;<json> ESC \`
/// messages in place. Dropping it closes the stream's socket.
pub struct TerminalStream {
    pub nonce: u64,
    /// The initial WELCOME's token. Internal resumes rotate it.
    pub reconnect_token: [u8; 16],
    pub chunks: mpsc::UnboundedReceiver<Vec<u8>>,
    visible: watch::Sender<bool>,
}

impl TerminalStream {
    /// Hidden panes still receive terminal output. Only visible panes probe for silence.
    pub fn set_visible(&self, visible: bool) {
        self.visible.send_if_modified(|old| std::mem::replace(old, visible) != visible);
    }
}

/// Open a terminal data stream with a ticket from `data.connect` or
/// `session.bootstrap`. Call [`TerminalStream::set_visible`] when its pane is shown.
pub async fn open_terminal_stream(endpoint: &Endpoint, ticket_b64: &str) -> Result<TerminalStream> {
    let ticket = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(ticket_b64.trim_end_matches('='))
        .map_err(|e| Error::Protocol(format!("bad ticket: {e}")))?;
    if ticket.len() != 16 {
        return Err(Error::Protocol(format!("ticket is {} bytes, expected 16", ticket.len())));
    }

    let mut hello = vec![HELLO];
    hello.extend_from_slice(&ticket);
    let (ws, reconnect_token, nonce) = handshake(endpoint, hello).await?;
    let (tx, chunks) = mpsc::unbounded_channel();
    let (visible, visibility) = watch::channel(false);
    tokio::spawn(read_terminal(endpoint.clone(), ws, reconnect_token, nonce, tx, visibility));
    Ok(TerminalStream { nonce, reconnect_token, chunks, visible })
}

// A single 64 KiB terminal frame can take longer than the idle timeout.
// Count partial reads as activity while tungstenite assembles the message.
struct TerminalIo {
    io: BoxIo,
    last_read: Instant,
}

impl AsyncRead for TerminalIo {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        ready!(Pin::new(&mut self.io).poll_read(cx, buf))?;
        if buf.filled().len() > before {
            self.last_read = Instant::now();
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for TerminalIo {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

type DataSocket = WebSocketStream<TerminalIo>;

async fn handshake(endpoint: &Endpoint, hello: Vec<u8>) -> Result<(DataSocket, [u8; 16], u64)> {
    let (request, io) = endpoint.websocket_transport("/api/data", "rex.data.terminal.v1").await?;
    let (mut ws, _) = tokio_tungstenite::client_async(request, TerminalIo { io, last_read: Instant::now() }).await?;
    ws.send(Message::binary(hello)).await?;

    let welcome = loop {
        match ws.next().await {
            Some(Ok(Message::Binary(b))) => break b,
            Some(Ok(Message::Close(frame))) => {
                return Err(Error::Protocol(format!("data connection closed: {frame:?}")));
            }
            Some(Ok(_)) => continue,
            Some(Err(e)) => return Err(e.into()),
            None => return Err(Error::Closed),
        }
    };
    match welcome.first() {
        Some(&WELCOME) if welcome.len() >= 32 => {}
        Some(&REJECT) => {
            let reason = welcome.get(1).copied().unwrap_or(0);
            return Err(Error::Protocol(format!("data stream rejected (reason 0x{reason:02x})")));
        }
        _ => return Err(Error::Protocol("malformed data WELCOME".into())),
    }
    let mut reconnect_token = [0u8; 16];
    reconnect_token.copy_from_slice(&welcome[1..17]);
    let nonce = u64::from_le_bytes(welcome[24..32].try_into().unwrap());
    Ok((ws, reconnect_token, nonce))
}

/// An idle terminal is normal. Probe its own socket before declaring it lost.
async fn next_frame(ws: &mut DataSocket, probe_now: bool) -> Result<Option<Message>> {
    let mut last_activity = Instant::now();
    let mut ping_at = if probe_now { last_activity } else { last_activity + PING_INTERVAL };
    let mut ping_sent = false;
    loop {
        let deadline = if ping_sent { last_activity + IDLE_TIMEOUT } else { ping_at };
        if let Ok(frame) = timeout_at(deadline, ws.next()).await {
            return Ok(frame.transpose()?);
        }
        if ws.get_ref().last_read > last_activity {
            last_activity = ws.get_ref().last_read;
            ping_at = last_activity + PING_INTERVAL;
            ping_sent = false;
            continue;
        }
        if ping_sent {
            return Err(Error::Timeout("terminal stream".into()));
        }
        timeout_at(last_activity + IDLE_TIMEOUT, ws.send(Message::Ping(Default::default())))
            .await
            .map_err(|_| Error::Timeout("terminal stream".into()))??;
        ping_sent = true;
    }
}

async fn read_terminal(
    endpoint: Endpoint, mut ws: DataSocket, mut token: [u8; 16], nonce: u64, tx: mpsc::UnboundedSender<Vec<u8>>,
    mut visibility: watch::Receiver<bool>,
) {
    let mut received: u64 = 0;
    let mut can_resume = true;
    let mut visible = *visibility.borrow_and_update();
    let mut probe_now = false;
    loop {
        let frame = tokio::select! {
            biased;
            _ = tx.closed() => break,
            Ok(()) = visibility.changed() => {
                visible = *visibility.borrow_and_update();
                probe_now = visible;
                continue;
            }
            frame = async {
                if visible {
                    next_frame(&mut ws, probe_now).await
                } else {
                    Ok(ws.next().await.transpose()?)
                }
            } => frame,
        };
        probe_now = false;
        match frame {
            Ok(Some(Message::Binary(bytes))) => {
                let len = bytes.len() as u64;
                if tx.send(bytes.to_vec()).is_err() {
                    break;
                }
                // Everything queued here remains in order in the same receiver after RESUME.
                received += len;
                can_resume = true;
                continue;
            }
            Ok(Some(Message::Close(frame))) => {
                if !frame.is_some_and(|f| f.reason == "keepalive timeout") {
                    break;
                }
            }
            Ok(Some(_)) => {
                can_resume = true;
                continue;
            }
            Ok(None) | Err(_) => {}
        }
        // A fresh HELLO can be refused while Rex still considers the old socket
        // active. RESUME can replace it. A refused resume needs a fresh snapshot,
        // which the pane already requests when this channel closes.
        drop(ws);
        if !can_resume {
            return;
        }
        let mut hello = vec![RESUME];
        hello.extend_from_slice(&token);
        hello.extend_from_slice(&received.to_le_bytes());
        let reopened = tokio::select! {
            result = timeout(CALL_TIMEOUT, handshake(&endpoint, hello)) => result,
            _ = tx.closed() => return,
        };
        match reopened {
            Ok(Ok((socket, next_token, same_nonce))) if same_nonce == nonce => {
                ws = socket;
                token = next_token;
                can_resume = false;
            }
            _ => return,
        }
    }
    let _ = timeout(CLOSE_TIMEOUT, ws.close(None)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;
    use tokio::sync::oneshot;

    #[allow(clippy::result_large_err)] // tungstenite's handshake callback type
    async fn accept(listener: &UnixListener) -> WebSocketStream<tokio::net::UnixStream> {
        let (stream, _) = listener.accept().await.unwrap();
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let echo = |_: &Request, mut resp: Response| {
            resp.headers_mut().insert("Sec-WebSocket-Protocol", "rex.data.terminal.v1".parse().unwrap());
            Ok(resp)
        };
        tokio_tungstenite::accept_hdr_async(stream, echo).await.unwrap()
    }

    /// A server that welcomes one stream, sends a chunk, then goes quiet.
    /// It reports when the client's socket closes.
    async fn quiet_server(path: &std::path::Path) -> oneshot::Receiver<()> {
        let listener = UnixListener::bind(path).unwrap();
        let (closed_tx, closed) = oneshot::channel();
        tokio::spawn(async move {
            let mut ws = accept(&listener).await;
            let _hello = ws.next().await;
            let mut welcome = vec![0u8; 32];
            welcome[0] = WELCOME;
            ws.send(Message::binary(welcome)).await.unwrap();
            ws.send(Message::binary(b"hi".to_vec())).await.unwrap();
            // Nothing more to send; wait for the client to go.
            while let Some(Ok(msg)) = ws.next().await {
                if msg.is_close() {
                    break;
                }
            }
            let _ = closed_tx.send(());
        });
        closed
    }

    #[tokio::test]
    async fn dropping_an_idle_stream_closes_its_socket() {
        let dir = std::env::temp_dir().join(format!("rex-client-data-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("server.sock");
        let closed = quiet_server(&path).await;

        let ticket = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([7u8; 16]);
        let mut stream = open_terminal_stream(&Endpoint::Unix(path), &ticket).await.unwrap();
        assert_eq!(stream.chunks.recv().await.unwrap(), b"hi");

        // The server sends nothing more, so only the drop can end the reader.
        drop(stream);
        tokio::time::timeout(Duration::from_secs(5), closed).await.expect("socket still open").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_frame_completes_and_five_seconds_of_silence_times_out() {
        use tokio::io::AsyncWriteExt;
        use tokio_tungstenite::tungstenite::protocol::Role;

        let (io, mut peer) = tokio::io::duplex(1024);
        let io = TerminalIo { io: Box::new(io), last_read: Instant::now() };
        let mut ws = WebSocketStream::from_raw_socket(io, Role::Client, None).await;
        let transfer = async {
            // One server binary frame with a three-byte body arriving over eight seconds.
            peer.write_all(&[0x82, 3, b'a']).await.unwrap();
            tokio::time::sleep(Duration::from_secs(4)).await;
            peer.write_all(b"b").await.unwrap();
            tokio::time::sleep(Duration::from_secs(4)).await;
            peer.write_all(b"c").await.unwrap();
        };
        let (frame, ()) = tokio::join!(next_frame(&mut ws, false), transfer);
        assert_eq!(frame.unwrap().unwrap(), Message::binary(b"abc".to_vec()));

        let idle = Instant::now();
        assert!(matches!(next_frame(&mut ws, false).await, Err(Error::Timeout(_))));
        assert!(idle.elapsed().abs_diff(Duration::from_secs(5)) < Duration::from_millis(5));
    }

    #[tokio::test(start_paused = true)]
    async fn hiding_disarms_the_probe_and_showing_checks_the_same_socket_immediately() {
        use futures_util::FutureExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::advance;
        use tokio_tungstenite::tungstenite::protocol::Role;

        let (io, mut peer) = tokio::io::duplex(1024);
        let io = TerminalIo { io: Box::new(io), last_read: Instant::now() };
        let ws = WebSocketStream::from_raw_socket(io, Role::Client, None).await;
        let (visible, visibility) = watch::channel(false);
        let (tx, mut chunks) = mpsc::unbounded_channel();
        // A resume on this endpoint fails, closing chunks when the visible timeout expires.
        let reader = tokio::spawn(read_terminal(Endpoint::Unix("/dev/null".into()), ws, [0; 16], 0, tx, visibility));

        for _ in 0..2 {
            // Including a hide while the previous ping is still unanswered.
            visible.send(false).unwrap();
            tokio::task::yield_now().await;
            advance(IDLE_TIMEOUT * 3).await;
            tokio::task::yield_now().await;
            assert!(peer.read_u8().now_or_never().is_none());
            peer.write_all(&[0x82, 1, b'x']).await.unwrap();
            assert_eq!(chunks.recv().await.unwrap(), b"x");

            let shown = Instant::now();
            visible.send(true).unwrap();
            let mut ping = [0; 6];
            timeout(PING_INTERVAL, peer.read_exact(&mut ping)).await.unwrap().unwrap();
            assert_eq!(ping[..2], [0x89, 0x80]); // Empty, masked client ping.
            assert_eq!(shown.elapsed(), Duration::ZERO);
        }

        let shown = Instant::now();
        assert_eq!(chunks.recv().await, None);
        assert!(shown.elapsed().abs_diff(IDLE_TIMEOUT) < Duration::from_millis(5));
        reader.await.unwrap();
    }

    #[tokio::test]
    async fn silent_pane_resumes_at_its_byte_count_and_falls_back_on_rejection() {
        let path = std::env::temp_dir().join(format!("rex-data-resume-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let welcome = |token| {
            let mut bytes = vec![0; 32];
            bytes[0] = WELCOME;
            bytes[1..17].fill(token);
            bytes[24] = 42;
            Message::binary(bytes)
        };
        let expected_resume = |token, offset: u64| {
            let mut bytes = vec![RESUME];
            bytes.extend([token; 16]);
            bytes.extend(offset.to_le_bytes());
            Message::binary(bytes)
        };
        let (missed_tx, missed) = oneshot::channel();
        let server = tokio::spawn(async move {
            let mut old = accept(&listener).await;
            assert!(old.next().await.unwrap().unwrap().is_binary());
            old.send(welcome(1)).await.unwrap();
            old.send(Message::binary(b"abc".to_vec())).await.unwrap();

            // A healthy quiet pane answers the probe on its existing socket.
            assert!(old.next().await.unwrap().unwrap().is_ping());
            old.flush().await.unwrap();
            old.send(Message::binary(b"de".to_vec())).await.unwrap();
            // Leave the next pong unflushed. Neither side receives a close frame.
            assert!(old.next().await.unwrap().unwrap().is_ping());
            missed_tx.send(()).unwrap();

            let mut resumed = accept(&listener).await;
            assert_eq!(resumed.next().await.unwrap().unwrap(), expected_resume(1, 5));
            resumed.send(welcome(2)).await.unwrap();
            resumed.send(Message::binary(b"fg".to_vec())).await.unwrap();
            drop(resumed);

            let mut last = accept(&listener).await;
            assert_eq!(last.next().await.unwrap().unwrap(), expected_resume(2, 7));
            last.send(Message::binary(vec![REJECT, 3])).await.unwrap();
        });

        let ticket = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([1; 16]);
        let mut stream = open_terminal_stream(&Endpoint::Unix(path.clone()), &ticket).await.unwrap();
        let advance = |duration| async move {
            tokio::time::pause();
            tokio::time::advance(duration).await;
            tokio::time::resume();
        };
        assert_eq!(stream.chunks.recv().await.unwrap(), b"abc");
        stream.set_visible(true);
        advance(PING_INTERVAL).await;
        assert_eq!(timeout(Duration::from_secs(2), stream.chunks.recv()).await.unwrap().unwrap(), b"de");
        advance(PING_INTERVAL).await;
        timeout(Duration::from_secs(2), missed).await.unwrap().unwrap();
        advance(IDLE_TIMEOUT - PING_INTERVAL).await;
        assert_eq!(timeout(Duration::from_secs(2), stream.chunks.recv()).await.unwrap().unwrap(), b"fg");
        assert_eq!(timeout(Duration::from_secs(2), stream.chunks.recv()).await.unwrap(), None);
        server.await.unwrap();
        std::fs::remove_file(path).unwrap();
    }
}
