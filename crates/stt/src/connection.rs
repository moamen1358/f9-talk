//! The WebSocket connection both services share: one task per service that
//! connects, sends the press's audio, and reconnects with growing waits.
//!
//! - The current press's audio is kept whole, so it can be sent to a
//!   socket that opens after the press started or replaces one that died.
//! - `warm = Some(d)`: the socket closes after `d` without a press and the
//!   next press opens it again. `warm = None`: it stays open, kept alive.
//! - After a failure the next try waits ([`Backoff`]). The wait belongs to
//!   the service, not to the press or the task: a new press during the
//!   wait does not connect any sooner.
//! - One connection at a time: a new task starts only when the previous
//!   one has closed its socket (`Link::line`).
//! - Every failure is published in [`Health`], which is how the app knows
//!   to move to the other service. An idle session that ends without ever
//!   having had audio harms nobody: it starts no wait, and the next press
//!   simply opens a new one.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, http::HeaderValue, Message};
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use tracing::{debug, info, warn};
use url::Url;

use crate::{BackendEvent, Fault, Health, PressEnd, SttError};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// Sent audio that the other side's machine has not even acknowledged for
/// this long means the network is gone (the Wi-Fi dropped, or the laptop
/// slept with the socket open). Without it a dead socket stays silent for
/// minutes, which looks like a press with no speech.
const STALL_TIMEOUT: Duration = Duration::from_secs(3);
/// How long to wait for the server to confirm that a session is over.
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(2);
const RECONNECT_INITIAL: Duration = Duration::from_millis(500);
const RECONNECT_CAP: Duration = Duration::from_secs(30);
const COMMAND_CAPACITY: usize = 1024;

/// What a server message means for the connection.
#[derive(Debug, PartialEq)]
pub(crate) enum Heard {
    /// Nothing to do.
    Noted,
    /// The service transcribed something: it works.
    Answer,
    /// The session ended the way it should.
    Over(String),
    /// The service reported an error.
    Failed(Fault, String),
}

/// What differs between the services.
pub(crate) trait Protocol: Send + Sync + 'static {
    fn name(&self) -> &'static str;
    /// `Authorization` header value.
    fn auth(&self) -> String;
    /// Bytes of audio per message.
    fn chunk_bytes(&self) -> usize;
    fn keepalive(&self) -> Duration;
    /// Message that asks for the final text of the press.
    fn finalize(&self) -> &'static str;
    /// Message that ends the session.
    fn goodbye(&self) -> &'static str;
    /// A socket opened; the press in flight is sent to it from the start.
    fn on_open(&self);
    fn on_finalize_sent(&self);
    fn on_text(&self, text: &str) -> Heard;
    /// Is this the server's last message, after the goodbye?
    fn is_last(&self, text: &str) -> bool;
    /// The server closed the socket. `None` when that is no failure.
    fn on_close(&self, code: u16, reason: &str) -> Option<Fault>;
}

enum Cmd {
    /// F9 pressed: start a new press (connects if needed).
    Begin,
    Audio(Vec<u8>),
    /// F9 released: flush the audio and ask for the final text.
    Finalize,
    /// The press is over. Without its answer the socket is dropped, so a
    /// late one cannot end up in the next press.
    End(PressEnd),
    Stop,
}

/// The app's end of a connection task.
pub(crate) struct Link<P> {
    pub proto: Arc<P>,
    url: Url,
    warm: Option<Duration>,
    cmd_tx: Mutex<Option<mpsc::Sender<Cmd>>>,
    recording: Mutex<bool>,
    health: watch::Sender<Health>,
    backoff: Arc<Mutex<Backoff>>,
    /// Held by the connection task for as long as it may have a socket.
    line: Arc<tokio::sync::Mutex<()>>,
}

impl<P: Protocol> Link<P> {
    pub fn new(proto: P, url: Url, warm: Option<Duration>) -> Self {
        Self {
            proto: Arc::new(proto),
            url,
            warm,
            cmd_tx: Mutex::new(None),
            recording: Mutex::new(false),
            health: watch::Sender::new(Health::default()),
            backoff: Arc::default(),
            line: Arc::default(),
        }
    }

    pub fn health(&self) -> watch::Receiver<Health> {
        self.health.subscribe()
    }

    /// Open a session now, so the first press is warm.
    pub fn start(&self, events: mpsc::Sender<BackendEvent>) -> Result<(), SttError> {
        let auth = HeaderValue::from_str(&self.proto.auth())
            .map_err(|e| SttError::Internal(format!("bad auth header: {e}")))?;
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>(COMMAND_CAPACITY);
        *self.cmd_tx.lock() = Some(cmd_tx);
        let conn = Connection {
            proto: self.proto.clone(),
            url: self.url.clone(),
            auth,
            warm: self.warm,
            health: self.health.clone(),
            backoff: self.backoff.clone(),
            events,
            press: PressAudio::default(),
            used: false,
            answered: false,
        };
        let line = self.line.clone();
        tokio::spawn(async move {
            let _line = line.lock().await;
            conn.run(cmd_rx).await;
        });
        Ok(())
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = self.cmd_tx.lock().clone() {
            // Try-send so a stalled socket never blocks the audio path.
            if tx.try_send(cmd).is_err() {
                warn!(
                    "{}: command queue full; dropped a command",
                    self.proto.name()
                );
            }
        }
    }

    pub fn begin(&self) {
        *self.recording.lock() = true;
        self.send(Cmd::Begin);
    }

    pub fn audio(&self, pcm: &[u8]) {
        if *self.recording.lock() {
            self.send(Cmd::Audio(pcm.to_vec()));
        }
    }

    /// Ask for the final text. The press is over when the returned guard
    /// drops, also when the wait for the text is abandoned.
    pub fn finalize(&self) -> Ending<'_, P> {
        *self.recording.lock() = false;
        self.send(Cmd::Finalize);
        Ending {
            link: self,
            end: PressEnd::GivenUp,
        }
    }

    /// End the session and wait until its socket is closed.
    pub async fn stop(&self) {
        *self.recording.lock() = false;
        self.send(Cmd::Stop);
        *self.cmd_tx.lock() = None;
        let limit = GOODBYE_TIMEOUT + Duration::from_millis(500);
        let _ = tokio::time::timeout(limit, self.line.lock()).await;
    }
}

/// See [`Link::finalize`].
pub(crate) struct Ending<'a, P: Protocol> {
    link: &'a Link<P>,
    pub end: PressEnd,
}

impl<P: Protocol> Drop for Ending<'_, P> {
    fn drop(&mut self) {
        self.link.send(Cmd::End(self.end));
    }
}

/// The growing wait between tries: about 0.5, 1, 2, 4, up to 30 seconds,
/// each shifted by up to a fifth at random so that many clients do not
/// come back in step. Starts over once the service has worked.
#[derive(Debug)]
pub(crate) struct Backoff {
    wait: Duration,
    until: Option<Instant>,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            wait: RECONNECT_INITIAL,
            until: None,
        }
    }
}

impl Backoff {
    /// Note a failure; returns when the next try is due.
    fn failed(&mut self, now: Instant) -> Instant {
        let wait = self.wait.mul_f64(0.8 + 0.4 * fastrand::f64());
        self.wait = (self.wait * 2).min(RECONNECT_CAP);
        let until = now + wait.min(RECONNECT_CAP);
        self.until = Some(until);
        until
    }
}

/// The current press's audio.
#[derive(Debug, Default)]
struct PressAudio {
    active: bool,
    finalize_requested: bool,
    bytes: Vec<u8>,
    /// Bytes of `bytes` already sent on the current socket.
    sent: usize,
}

impl PressAudio {
    fn started() -> Self {
        Self {
            active: true,
            ..Self::default()
        }
    }

    /// Whole chunks not yet sent; with `flush`, also the tail, padded with
    /// silence to a whole chunk.
    fn take_chunks(&mut self, chunk: usize, flush: bool) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while self.bytes.len() - self.sent >= chunk {
            out.push(self.bytes[self.sent..self.sent + chunk].to_vec());
            self.sent += chunk;
        }
        if flush && self.sent < self.bytes.len() {
            let mut tail = self.bytes[self.sent..].to_vec();
            tail.resize(chunk, 0);
            self.sent = self.bytes.len();
            out.push(tail);
        }
        out
    }
}

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Why a try or a session failed.
#[derive(Debug)]
struct Failure {
    fault: Fault,
    /// The service said so itself, as opposed to the network dropping.
    said: bool,
    why: String,
}

impl Failure {
    fn dropped(why: String) -> Self {
        Self {
            fault: Fault::NotAnswering,
            said: false,
            why,
        }
    }
}

#[derive(Debug)]
enum ConnectionEnd {
    Stop,
    /// Closed on purpose after `warm` of idle time.
    Idle,
    /// Closed on purpose: the app did not wait for the last press's text.
    GivenUp,
    /// The session ended without a failure (it expired, for example).
    Over(String),
    Failed(Failure),
}

struct Connection<P> {
    proto: Arc<P>,
    url: Url,
    auth: HeaderValue,
    warm: Option<Duration>,
    health: watch::Sender<Health>,
    backoff: Arc<Mutex<Backoff>>,
    events: mpsc::Sender<BackendEvent>,
    press: PressAudio,
    /// The current socket has been sent audio.
    used: bool,
    /// The service has transcribed something on the current socket.
    answered: bool,
}

impl<P: Protocol> Connection<P> {
    async fn run(mut self, mut cmd_rx: mpsc::Receiver<Cmd>) {
        let name = self.proto.name();
        // Open a session at start-up so the first press is warm.
        let mut want_socket = true;
        let mut lost = false;
        loop {
            if !want_socket {
                // No socket: sleep until a press needs one.
                match cmd_rx.recv().await {
                    None | Some(Cmd::Stop) => return,
                    Some(cmd) => {
                        want_socket = matches!(cmd, Cmd::Begin);
                        self.apply_offline(cmd);
                        continue;
                    }
                }
            }

            // After a failure, sit out the wait. Keep tracking commands
            // meanwhile, so a press that ends (or a stop) is noticed.
            let retry_at = self.backoff.lock().until.take();
            if let Some(at) = retry_at {
                loop {
                    match tokio::time::timeout_at(at.into(), cmd_rx.recv()).await {
                        Err(_) => break,
                        Ok(None) | Ok(Some(Cmd::Stop)) => {
                            // Whoever connects next still waits.
                            self.backoff.lock().until = Some(at);
                            return;
                        }
                        Ok(Some(cmd)) => self.apply_offline(cmd),
                    }
                }
                want_socket = self.press.active || self.warm.is_none();
                if !want_socket {
                    continue;
                }
            }

            let mut attempt = Box::pin(connect(name, self.url.clone(), self.auth.clone()));
            let result = loop {
                tokio::select! {
                    biased;
                    r = &mut attempt => break r,
                    cmd = cmd_rx.recv() => match cmd {
                        None | Some(Cmd::Stop) => return,
                        Some(cmd) => self.apply_offline(cmd),
                    },
                }
            };
            let ws = match result {
                Ok(ws) => ws,
                Err(failure) => {
                    let _ = self.events.try_send(BackendEvent::Error(format!(
                        "{name} connect: {}",
                        failure.why
                    )));
                    want_socket = self.wants_retry(&failure);
                    self.failed(&failure);
                    continue;
                }
            };
            if lost {
                let _ = self.events.try_send(BackendEvent::SocketBack);
                lost = false;
            }

            let why = match self.pump(ws, &mut cmd_rx).await {
                ConnectionEnd::Stop => return,
                ConnectionEnd::Idle => {
                    info!("{name}: closed the idle session (it opens again on the next press)");
                    *self.backoff.lock() = Backoff::default();
                    want_socket = false;
                    continue;
                }
                ConnectionEnd::GivenUp => {
                    info!("{name}: closed the session, the last press came too late");
                    want_socket = self.warm.is_none();
                    continue;
                }
                ConnectionEnd::Over(why) => {
                    info!("{name}: session over: {why}");
                    want_socket = self.press.active || self.warm.is_none();
                    if want_socket && !self.answered {
                        self.backoff.lock().failed(Instant::now());
                    }
                    why
                }
                ConnectionEnd::Failed(failure) => {
                    want_socket = self.wants_retry(&failure);
                    failure.why
                }
            };
            if want_socket {
                lost = true;
                let _ = self.events.try_send(BackendEvent::SocketLost(format!(
                    "{name} session ended ({why}); reconnecting"
                )));
            }
        }
    }

    /// Reconnect without a new press? Only for a press in flight (its
    /// audio is sent again) or a socket that is meant to stay open, and
    /// never with a key the service has refused. When the service itself
    /// ended an idle session, a new one can wait for the next press.
    fn wants_retry(&self, failure: &Failure) -> bool {
        failure.fault.is_temporary()
            && (self.press.active || (self.warm.is_none() && !failure.said))
    }

    /// Publish a failure and, when it cost a press or a retry follows,
    /// start the wait before the next try.
    fn failed(&self, failure: &Failure) {
        let name = self.proto.name();
        let harmed = self.press.active || (self.used && !self.answered);
        let retry_at = (harmed || self.wants_retry(failure))
            .then(|| self.backoff.lock().failed(Instant::now()));
        match retry_at {
            Some(at) => warn!(
                "{name}: {} (next try in {:.1?} at the earliest)",
                failure.why,
                at.saturating_duration_since(Instant::now())
            ),
            None => info!(
                "{name}: idle session ended: {} (the next press opens a new one)",
                failure.why
            ),
        }
        self.health.send_modify(|h| {
            h.failures += 1;
            h.fault = Some(failure.fault);
            h.retry_at = retry_at;
        });
    }

    /// Track a command that arrived while no socket is open.
    fn apply_offline(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Begin => self.press = PressAudio::started(),
            Cmd::Audio(bytes) => {
                if self.press.active {
                    self.press.bytes.extend_from_slice(&bytes);
                }
            }
            Cmd::Finalize => self.press.finalize_requested = true,
            Cmd::End(_) => self.press = PressAudio::default(),
            Cmd::Stop => {}
        }
    }

    async fn pump(&mut self, ws: Ws, cmd_rx: &mut mpsc::Receiver<Cmd>) -> ConnectionEnd {
        let (mut sink, mut source) = ws.split();
        self.health.send_modify(|h| h.open = true);
        let end = self.talk(&mut sink, &mut source, cmd_rx).await;
        self.health.send_modify(|h| h.open = false);
        // Published before the goodbye, which can take a moment.
        if let ConnectionEnd::Failed(failure) = &end {
            self.failed(failure);
        }
        say_goodbye(&*self.proto, &mut sink, &mut source).await;
        end
    }

    /// Send the press's audio not sent yet and, when it was asked for,
    /// the finalize message.
    async fn flush(&mut self, sink: &mut SplitSink<Ws, Message>) -> Result<(), Failure> {
        let finalize = self.press.finalize_requested;
        for c in self.press.take_chunks(self.proto.chunk_bytes(), finalize) {
            self.used = true;
            sink.send(Message::Binary(c.into()))
                .await
                .map_err(|e| Failure::dropped(format!("audio send: {e}")))?;
        }
        if finalize {
            sink.send(Message::Text(self.proto.finalize().into()))
                .await
                .map_err(|e| Failure::dropped(format!("finalize send: {e}")))?;
            self.proto.on_finalize_sent();
        }
        Ok(())
    }

    async fn talk(
        &mut self,
        sink: &mut SplitSink<Ws, Message>,
        source: &mut SplitStream<Ws>,
        cmd_rx: &mut mpsc::Receiver<Cmd>,
    ) -> ConnectionEnd {
        self.used = false;
        self.answered = false;
        // A press in flight: its earlier audio went to no socket or to
        // one that died, so send it all (again).
        self.proto.on_open();
        self.press.sent = 0;
        if self.press.active {
            debug!(
                "{}: sending {} buffered bytes",
                self.proto.name(),
                self.press.bytes.len()
            );
            if let Err(f) = self.flush(sink).await {
                return ConnectionEnd::Failed(f);
            }
        }

        let mut idle_since = (!self.press.active).then(Instant::now);
        let mut keepalive = tokio::time::interval(self.proto.keepalive());
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let _ = keepalive.tick().await;

        loop {
            let idle_deadline = match (self.warm, idle_since) {
                (Some(warm), Some(since)) => Some(since + warm),
                _ => None,
            };
            tokio::select! {
                biased;
                cmd = cmd_rx.recv() => match cmd {
                    Some(Cmd::Begin) => {
                        self.press = PressAudio::started();
                        idle_since = None;
                    }
                    Some(Cmd::Audio(bytes)) => {
                        if !self.press.active {
                            continue;
                        }
                        self.press.bytes.extend_from_slice(&bytes);
                        if let Err(f) = self.flush(sink).await {
                            return ConnectionEnd::Failed(f);
                        }
                    }
                    Some(Cmd::Finalize) => {
                        self.press.finalize_requested = true;
                        if let Err(f) = self.flush(sink).await {
                            return ConnectionEnd::Failed(f);
                        }
                    }
                    Some(Cmd::End(end)) => {
                        self.press = PressAudio::default();
                        idle_since = Some(Instant::now());
                        match end {
                            PressEnd::Complete => {}
                            PressEnd::GivenUp => return ConnectionEnd::GivenUp,
                            PressEnd::Unanswered => {
                                let why = "no answer to the last press".to_string();
                                return ConnectionEnd::Failed(Failure::dropped(why));
                            }
                        }
                    }
                    Some(Cmd::Stop) | None => return ConnectionEnd::Stop,
                },
                msg = source.next() => match msg {
                    Some(Ok(Message::Text(t))) => match self.proto.on_text(&t) {
                        Heard::Noted => {}
                        Heard::Answer => {
                            if !std::mem::replace(&mut self.answered, true) {
                                self.works();
                            }
                        }
                        Heard::Over(why) => return ConnectionEnd::Over(why),
                        Heard::Failed(fault, why) => {
                            return ConnectionEnd::Failed(Failure { fault, said: true, why });
                        }
                    },
                    Some(Ok(Message::Close(frame))) => {
                        let (code, reason) = frame
                            .map_or((1005, String::new()), |f| (f.code.into(), f.reason.to_string()));
                        let why = format!("closed by server: {code} {reason}");
                        return match self.proto.on_close(code, &reason) {
                            None => ConnectionEnd::Over(why),
                            Some(fault) => ConnectionEnd::Failed(Failure { fault, said: false, why }),
                        };
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        return ConnectionEnd::Failed(Failure::dropped(format!("ws read: {e}")));
                    }
                    None => {
                        return ConnectionEnd::Failed(Failure::dropped("socket closed".into()));
                    }
                },
                _ = keepalive.tick(), if self.warm.is_none() => {
                    let msg = Message::Text(r#"{"type":"KeepAlive"}"#.into());
                    if let Err(e) = sink.send(msg).await {
                        let why = format!("keepalive send: {e}");
                        return ConnectionEnd::Failed(Failure::dropped(why));
                    }
                }
                _ = sleep_until_opt(idle_deadline) => return ConnectionEnd::Idle,
            }
        }
    }

    /// The service answered: its outage, if any, is over.
    fn works(&self) {
        *self.backoff.lock() = Backoff::default();
        self.health.send_modify(|h| {
            h.fault = None;
            h.retry_at = None;
        });
    }
}

async fn connect(name: &'static str, url: Url, auth: HeaderValue) -> Result<Ws, Failure> {
    let mut req = url
        .as_str()
        .into_client_request()
        .map_err(|e| Failure::dropped(format!("bad request: {e}")))?;
    req.headers_mut().insert("Authorization", auth);
    let t0 = Instant::now();
    match tokio::time::timeout(CONNECT_TIMEOUT, connect_async(req)).await {
        Ok(Ok((ws, _resp))) => {
            let tcp = match ws.get_ref() {
                MaybeTlsStream::Plain(tcp) => Some(tcp),
                MaybeTlsStream::Rustls(tls) => Some(tls.get_ref().0),
                _ => None,
            };
            #[cfg(target_os = "linux")]
            if let Some(tcp) = tcp {
                let sock = socket2::SockRef::from(tcp);
                if let Err(e) = sock.set_tcp_user_timeout(Some(STALL_TIMEOUT)) {
                    debug!("{name}: could not set the stall timeout: {e}");
                }
            }
            info!("{name}: socket open in {:.0?}", t0.elapsed());
            Ok(ws)
        }
        Ok(Err(tungstenite::Error::Http(resp))) => {
            let status = resp.status().as_u16();
            Err(Failure {
                fault: Fault::from_http(status),
                said: true,
                why: format!("the service refused the connection: HTTP {status}"),
            })
        }
        Ok(Err(e)) => Err(Failure::dropped(e.to_string())),
        Err(_) => {
            let why = format!("no connection after {CONNECT_TIMEOUT:?}");
            Err(Failure::dropped(why))
        }
    }
}

/// Ask the server to end the session and wait briefly for it to do so,
/// so billing stops now rather than when the TCP connection times out.
/// Returns at once when the socket is already dead.
async fn say_goodbye<P: Protocol>(
    proto: &P,
    sink: &mut SplitSink<Ws, Message>,
    source: &mut SplitStream<Ws>,
) {
    let goodbye = async {
        if sink
            .send(Message::Text(proto.goodbye().into()))
            .await
            .is_err()
        {
            return;
        }
        while let Some(Ok(msg)) = source.next().await {
            match msg {
                Message::Text(t) if proto.is_last(&t) => break,
                Message::Close(_) => break,
                _ => {}
            }
        }
        let _ = sink.close().await;
    };
    let _ = tokio::time::timeout(GOODBYE_TIMEOUT, goodbye).await;
}

async fn sleep_until_opt(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_goes_out_in_whole_chunks_and_the_tail_is_padded() {
        let mut press = PressAudio::started();
        press.bytes.extend_from_slice(&[1u8; 800]);
        assert!(press.take_chunks(1600, false).is_empty());
        press.bytes.extend_from_slice(&[2u8; 800 * 2]);
        let chunks = press.take_chunks(1600, false);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 1600);
        let tail = press.take_chunks(1600, true);
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].len(), 1600);
        assert!(tail[0][..800].iter().all(|b| *b == 2));
        assert!(tail[0][800..].iter().all(|b| *b == 0));
        assert!(press.take_chunks(1600, true).is_empty());
    }

    #[test]
    fn the_wait_doubles_to_half_a_minute_and_starts_over() {
        let now = Instant::now();
        let mut b = Backoff::default();
        for expected in [0.5, 1.0, 2.0, 4.0, 8.0, 16.0, 30.0, 30.0] {
            let wait = (b.failed(now) - now).as_secs_f64();
            let range = expected * 0.79..=f64::min(expected * 1.21, 30.0);
            assert!(range.contains(&wait), "{wait} for {expected}");
        }
        b = Backoff::default();
        assert!(b.failed(now) - now < Duration::from_millis(700));
    }
}
