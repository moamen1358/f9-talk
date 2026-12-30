//! A scripted local WebSocket server that stands in for a cloud STT API in
//! unit tests. Each incoming client message is passed to a handler that
//! returns the replies to send, each after its own delay, so a test can
//! reproduce real server timing (a final that lands 500 ms after the
//! finalize request, a connection that drops mid-press, and so on).

// The tungstenite handshake callback signature returns a large Err type.
#![allow(clippy::result_large_err)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

/// One limit for both waits of `end_session`.
pub fn patience(ms: u64) -> crate::Patience {
    let d = Duration::from_millis(ms);
    crate::Patience {
        silent: d,
        total: d,
        until: std::time::Instant::now() + d + Duration::from_secs(1),
    }
}

pub const AAI_BEGIN: &str =
    r#"{"type":"Begin","id":"s-1","expires_at":1,"configuration":{"model":"universal-3-6-pro"}}"#;
/// The two errors of 30 December 2026, word for word.
pub const AAI_CANCELLED: &str =
    r#"{"type":"Error","error_code":3005,"error":"Session Cancelled: An error occurred"}"#;
pub const AAI_TOO_MANY: &str = r#"{"type":"Error","error_code":1008,"error":"Unauthorized Connection: Too many concurrent sessions"}"#;

/// `ms` of audio that sounds like speech: loud, with short pauses.
pub fn voice(ms: u64) -> Vec<u8> {
    let mut pcm = Vec::new();
    for sample in 0..ms * 16 {
        let loud = (sample / 400) % 4 != 3;
        let s: i16 = if sample % 80 < 40 { 6000 } else { -6000 };
        pcm.extend_from_slice(&(if loud { s } else { s / 100 }).to_le_bytes());
    }
    pcm
}

/// AssemblyAI's answer to `ForceEndpoint`: the text says how much audio
/// this connection has had.
pub fn aai_final(ctx: &Ctx) -> Vec<Reply> {
    let n = ctx.audio_bytes;
    vec![text_after(
        150,
        format!(
            r#"{{"type":"Turn","turn_order":{},"turn_is_formatted":true,"end_of_turn":true,"transcript":"heard {n}","words":[]}}"#,
            ctx.finals
        ),
    )]
}

/// An AssemblyAI that works.
pub async fn assemblyai() -> MockServer {
    spawn_mock(
        |_| vec![text_after(5, AAI_BEGIN)],
        |ctx, msg| match msg {
            MockIn::Text(t) if t.contains("ForceEndpoint") => aai_final(ctx),
            _ => vec![],
        },
    )
    .await
}

/// Deepgram's reply to Finalize.
pub fn dg_final(transcript: &str) -> String {
    format!(
        r#"{{"type":"Results","is_final":true,"from_finalize":true,"channel":{{"alternatives":[{{"transcript":"{transcript}"}}]}}}}"#
    )
}

/// A Deepgram that works.
pub async fn deepgram() -> MockServer {
    spawn_mock(
        |_| vec![],
        |ctx, msg| match msg {
            MockIn::Text(t) if t.contains("Finalize") => vec![text_after(
                150,
                dg_final(&format!("heard {}", ctx.audio_bytes)),
            )],
            _ => vec![],
        },
    )
    .await
}

/// Refuses every connection with this HTTP status. Returns its URL.
pub async fn refusing_server(status: u16) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let _ = tcp.read(&mut [0; 4096]).await;
            let head = format!("HTTP/1.1 {status} No\r\nContent-Length: 0\r\n\r\n");
            let _ = tcp.write_all(head.as_bytes()).await;
        }
    });
    url
}

/// Accepts connections and never says a word. Returns its URL.
pub async fn hanging_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((tcp, _)) = listener.accept().await {
            open.push(tcp);
        }
    });
    url
}

/// What the client sent.
#[derive(Debug, Clone)]
pub enum MockIn {
    /// A binary audio frame of this many bytes.
    Audio(usize),
    /// A text (JSON control) frame.
    Text(String),
}

/// One reply: send `Text(json)` or close the socket (with a close code
/// and reason when given), after `delay`.
#[derive(Debug, Clone)]
pub enum MockOut {
    Text(String),
    Close(Option<(u16, String)>),
}

pub struct Reply {
    pub delay: Duration,
    pub out: MockOut,
}

pub fn text_after(ms: u64, json: impl Into<String>) -> Reply {
    Reply {
        delay: Duration::from_millis(ms),
        out: MockOut::Text(json.into()),
    }
}

pub fn close_after(ms: u64) -> Reply {
    Reply {
        delay: Duration::from_millis(ms),
        out: MockOut::Close(None),
    }
}

/// What a failing service does: its error message, then the close frame.
pub fn fail_after(ms: u64, json: &str, code: u16) -> Vec<Reply> {
    let close = MockOut::Close(Some((code, "See Error message for details".into())));
    vec![
        text_after(ms, json),
        Reply {
            delay: Duration::from_millis(ms + 2),
            out: close,
        },
    ]
}

/// Context handed to the handler for each client message.
pub struct Ctx {
    /// 0 for the first connection, 1 for the first reconnect, ...
    pub connection: usize,
    /// Audio bytes of the current press on this connection (including this
    /// message): since the last finalize request.
    pub audio_bytes: usize,
    /// Finalize requests before this message.
    pub finals: usize,
}

type Handler = dyn Fn(&Ctx, &MockIn) -> Vec<Reply> + Send + Sync;
type OnConnect = dyn Fn(usize) -> Vec<Reply> + Send + Sync;

pub struct MockServer {
    pub url: String,
    /// Request URI and Authorization header of every connection.
    pub requests: Arc<Mutex<Vec<(String, String)>>>,
    /// Every client message, in order, tagged with its connection index.
    pub received: Arc<Mutex<Vec<(usize, MockIn)>>>,
    pub connections: Arc<AtomicUsize>,
    /// Connections open now, and the most there have been at one time.
    open: Arc<Mutex<(usize, usize)>>,
}

impl MockServer {
    pub fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// The most connections that were open at one time.
    pub fn most_open(&self) -> usize {
        self.open.lock().1
    }

    /// Text messages the client sent, in order.
    pub fn texts(&self) -> Vec<String> {
        self.received
            .lock()
            .iter()
            .filter_map(|(_, m)| match m {
                MockIn::Text(t) => Some(t.clone()),
                MockIn::Audio(_) => None,
            })
            .collect()
    }

    /// Sizes of the audio frames the client sent, in order.
    pub fn audio_frames(&self) -> Vec<usize> {
        self.received
            .lock()
            .iter()
            .filter_map(|(_, m)| match m {
                MockIn::Audio(n) => Some(*n),
                MockIn::Text(_) => None,
            })
            .collect()
    }
}

pub async fn spawn_mock(
    on_connect: impl Fn(usize) -> Vec<Reply> + Send + Sync + 'static,
    handler: impl Fn(&Ctx, &MockIn) -> Vec<Reply> + Send + Sync + 'static,
) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::new(Mutex::new(Vec::new()));
    let connections = Arc::new(AtomicUsize::new(0));
    let handler: Arc<Handler> = Arc::new(handler);
    let on_connect: Arc<OnConnect> = Arc::new(on_connect);
    let open = Arc::new(Mutex::new((0, 0)));

    let (req_c, rec_c, conn_c) = (requests.clone(), received.clone(), connections.clone());
    let open_c = open.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let index = conn_c.fetch_add(1, Ordering::SeqCst);
            let req_c = req_c.clone();
            let callback = move |req: &Request, resp: Response| {
                let auth = req
                    .headers()
                    .get("Authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                req_c.lock().push((req.uri().to_string(), auth));
                Ok(resp)
            };
            let Ok(ws) = tokio_tungstenite::accept_hdr_async(tcp, callback).await else {
                continue;
            };
            {
                let mut open = open_c.lock();
                open.0 += 1;
                open.1 = open.1.max(open.0);
            }
            let session = serve(
                ws,
                index,
                handler.clone(),
                on_connect.clone(),
                rec_c.clone(),
            );
            let open_c = open_c.clone();
            tokio::spawn(async move {
                session.await;
                open_c.lock().0 -= 1;
            });
        }
    });

    MockServer {
        url: format!("ws://{addr}/"),
        requests,
        received,
        connections,
        open,
    }
}

async fn serve(
    ws: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    index: usize,
    handler: Arc<Handler>,
    on_connect: Arc<OnConnect>,
    received: Arc<Mutex<Vec<(usize, MockIn)>>>,
) {
    let (mut sink, mut source) = ws.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<MockOut>();
    let schedule = |replies: Vec<Reply>| {
        for r in replies {
            let tx = out_tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(r.delay).await;
                let _ = tx.send(r.out);
            });
        }
    };
    schedule(on_connect(index));
    let mut audio_bytes = 0usize;
    let mut finals = 0usize;
    loop {
        tokio::select! {
            out = out_rx.recv() => match out {
                Some(MockOut::Text(t)) => {
                    if sink.send(Message::Text(t.into())).await.is_err() {
                        return;
                    }
                }
                Some(MockOut::Close(Some((code, reason)))) => {
                    let frame = CloseFrame { code: code.into(), reason: reason.into() };
                    let _ = sink.send(Message::Close(Some(frame))).await;
                    return;
                }
                Some(MockOut::Close(None)) | None => {
                    let _ = sink.close().await;
                    return;
                }
            },
            msg = source.next() => {
                let incoming = match msg {
                    Some(Ok(Message::Binary(b))) => {
                        audio_bytes += b.len();
                        MockIn::Audio(b.len())
                    }
                    Some(Ok(Message::Text(t))) => MockIn::Text(t.to_string()),
                    Some(Ok(_)) => continue,
                    _ => return,
                };
                received.lock().push((index, incoming.clone()));
                let ctx = Ctx { connection: index, audio_bytes, finals };
                schedule(handler(&ctx, &incoming));
                // Both services end the session when asked to.
                match &incoming {
                    MockIn::Text(t) if t.contains("Terminate") => {
                        schedule(vec![text_after(5, r#"{"type":"Termination"}"#), close_after(10)]);
                    }
                    MockIn::Text(t) if t.contains("CloseStream") => schedule(vec![close_after(10)]),
                    _ => {}
                }
                if matches!(&incoming, MockIn::Text(t) if t.contains("ForceEndpoint") || t.contains("Finalize")) {
                    audio_bytes = 0;
                    finals += 1;
                }
            }
        }
    }
}
