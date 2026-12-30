//! AssemblyAI Universal-3.6 Pro Realtime (streaming API v3) over
//! `tokio-tungstenite`.
//!
//! Wire protocol (`wss://streaming.assemblyai.com/v3/ws?<params>`):
//! - Auth: `Authorization: <key>` header (no `Bearer`/`Token` prefix).
//! - Send: raw s16le PCM as binary frames, each 50 ms to 1000 ms long.
//!   A shorter frame is an "input duration violation" and the server
//!   closes the socket with code 3007, so 25 ms mic frames are paired up
//!   and the last odd frame of a press is padded with silence.
//! - Send: `{"type":"ForceEndpoint"}` ends the current turn now; the
//!   server answers with the formatted final `Turn` in about 0.1-0.25 s
//!   (measured on this machine). With no speech pending it answers
//!   nothing at all.
//! - Send: `{"type":"Terminate"}` closes the session cleanly.
//! - Receive: `Begin`, `SpeechStarted`, `Turn { turn_order, end_of_turn,
//!   turn_is_formatted, transcript }` (partials have `end_of_turn=false`),
//!   `Termination`.
//!
//! Session lifecycle. AssemblyAI bills streaming by how long the socket is
//! OPEN, idle time included, so unlike the Deepgram backend this one does
//! not hold one socket forever:
//! - `start()` opens a session right away, so the first press is warm.
//! - After a press the session stays open for `warm_secs` (default 60 s)
//!   so a run of dictations reuses it, then it is closed with `Terminate`.
//! - A press that finds no open session reconnects at once. Its audio is
//!   kept from the first frame and sent as soon as the socket opens (the
//!   server accepts audio before its `Begin` message), so the first word
//!   is never lost. Measured: socket open ~0.3 s, `Begin` ~0.9 s.
//! - If the socket drops mid-press, the press's audio is replayed into a
//!   fresh session, so the dictation still completes (see `connection`).
//! - `warm_secs = 0` keeps one session open for as long as the app runs
//!   (reconnecting when the server's 3-hour session limit ends it).
//!
//! Turns: the server would end a turn on its own after ~1.3 s of silence
//! and punctuate each turn separately, so a pause to think mid-sentence
//! split one dictation into fragments. The turn silence is set to the
//! 10 s maximum: one press is one turn, ended by `ForceEndpoint`.
//! English is pinned with `language_codes=["en"]`.
//!
//! On release ([`Stt::end_session`]) the backend sends `ForceEndpoint`
//! and waits for the final text of every turn of the press, never a
//! partial hypothesis. See [`decide`] for the exact rule.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::Deserialize;
use tokio::sync::{mpsc, watch, Notify};
use tracing::{debug, info, trace, warn};
use url::Url;

use crate::connection::{Heard, Link, Protocol};
use crate::{
    BackendEvent, Fault, Health, Patience, PressEnd, SessionResult, Stt, SttError, STT_SAMPLE_RATE,
};

pub const DEFAULT_ENDPOINT: &str = "wss://streaming.assemblyai.com/v3/ws";
pub const DEFAULT_SPEECH_MODEL: &str = "universal-3-6-pro";

/// 50 ms of 16 kHz mono s16le: the smallest frame the server accepts.
const CHUNK_BYTES: usize = 1600;
/// The largest turn silence the server accepts.
pub const MAX_TURN_SILENCE_MS: u32 = 10_000;
/// The server allows at most 100 key terms per session.
const MAX_KEYTERMS: usize = 100;
/// A final that lands sooner than this after `ForceEndpoint` cannot be
/// the reply to it (measured replies: 110-260 ms); it is a turn the
/// server had already closed on its own.
const FORCED_FINAL_MIN: Duration = Duration::from_millis(80);
/// With no turn open, how long to wait after `ForceEndpoint` for speech
/// the server had not reported yet (about 3x the slowest measured reply).
const QUIET_AFTER_FORCE: Duration = Duration::from_millis(700);
/// After `ForceEndpoint`, how long a `SpeechStarted` with no words at all
/// may hold the press open.
const SPEECH_ONLY_GRACE: Duration = Duration::from_millis(2000);
/// Only sent in always-open mode, where the socket idles for hours.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct Config {
    /// Streaming endpoint (overridden by tests with a local mock).
    pub endpoint: String,
    pub speech_model: String,
    /// Language hint (`language_codes`), e.g. `en`.
    pub language: String,
    /// Names and jargon to boost (`keyterms_prompt`), at most 100.
    pub keyterms: Vec<String>,
    /// Seconds the session stays open after a press. 0 = always open.
    pub warm_secs: u64,
    /// Silence (ms) before the server may end a turn on its own
    /// (`min_turn_silence` and `max_turn_silence`). One F9 press is one
    /// utterance that `ForceEndpoint` ends, so this is set to the
    /// maximum: with the server default (about 1.3 s) a thinking pause
    /// mid-sentence closed the turn and each piece was punctuated on its
    /// own ("The tokenizing model. Works correctly, ...").
    pub turn_silence_ms: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            endpoint: DEFAULT_ENDPOINT.into(),
            speech_model: DEFAULT_SPEECH_MODEL.into(),
            language: "en".into(),
            keyterms: vec![],
            warm_secs: 60,
            turn_silence_ms: MAX_TURN_SILENCE_MS,
        }
    }
}

impl Config {
    fn warm(&self) -> Option<Duration> {
        (self.warm_secs > 0).then(|| Duration::from_secs(self.warm_secs))
    }
}

pub fn build_url(cfg: &Config) -> Result<Url, SttError> {
    let mut u = Url::parse(&cfg.endpoint).map_err(|e| SttError::Internal(e.to_string()))?;
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("speech_model", &cfg.speech_model);
        q.append_pair("sample_rate", &STT_SAMPLE_RATE.to_string());
        q.append_pair("encoding", "pcm_s16le");
        q.append_pair("format_turns", "true");
        let silence = cfg
            .turn_silence_ms
            .clamp(50, MAX_TURN_SILENCE_MS)
            .to_string();
        q.append_pair("min_turn_silence", &silence);
        q.append_pair("max_turn_silence", &silence);
        if !cfg.language.is_empty() {
            let codes = serde_json::to_string(&[&cfg.language]).unwrap_or_default();
            q.append_pair("language_codes", &codes);
        }
        let terms: Vec<&str> = cfg
            .keyterms
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .take(MAX_KEYTERMS)
            .collect();
        if !terms.is_empty() {
            let json = serde_json::to_string(&terms).unwrap_or_default();
            q.append_pair("keyterms_prompt", &json);
        }
        if let Some(warm) = cfg.warm() {
            // Server-side safety net for billing: if this process ever
            // fails to close an idle session, the server closes it.
            let secs = (warm.as_secs() + 30).clamp(5, 3600);
            q.append_pair("inactivity_timeout", &secs.to_string());
        }
    }
    Ok(u)
}

// ── Per-press transcript state ─────────────────────────────────────

/// What the server has said about the current press. Shared between the
/// connection task (writer) and `end_session` (reader).
#[derive(Debug, Default)]
struct PressState {
    /// When the current session began.
    begun_at: Option<Instant>,
    /// Formatted final text per turn of this press.
    finals: BTreeMap<u32, String>,
    /// Latest partial hypothesis of a turn that has no final yet.
    partial: Option<(u32, String)>,
    /// The server heard speech that has no final yet.
    speech_open: bool,
    /// Turns below this belong to an earlier press on the same socket.
    min_turn: u32,
    /// Highest turn order seen on the current socket.
    max_turn_seen: Option<u32>,
    /// When `ForceEndpoint` for this press went out.
    force_sent_at: Option<Instant>,
    /// A final landed after `ForceEndpoint`, late enough to be its reply.
    final_after_force: bool,
}

impl PressState {
    /// Called on F9 press: forget the previous press, but remember the
    /// turn numbering of the socket so its stragglers are ignored.
    fn begin(&mut self) {
        let min_turn = self.max_turn_seen.map_or(0, |t| t + 1);
        let max_turn_seen = self.max_turn_seen;
        *self = PressState {
            begun_at: self.begun_at,
            min_turn,
            max_turn_seen,
            ..PressState::default()
        };
    }

    /// Called when this press's audio is replayed into a fresh socket:
    /// that socket numbers turns from 0 and will resend every final.
    fn reset_for_new_socket(&mut self) {
        *self = PressState::default();
    }

    /// Apply one server message. Returns true when a waiter should
    /// re-check [`decide`].
    fn apply(&mut self, msg: &ServerMsg, now: Instant) -> bool {
        match msg {
            ServerMsg::Begin { .. } => {
                self.begun_at = Some(now);
                true
            }
            ServerMsg::SpeechStarted => {
                self.speech_open = true;
                true
            }
            ServerMsg::Turn(turn) => {
                self.begun_at.get_or_insert(now);
                self.max_turn_seen =
                    Some(self.max_turn_seen.map_or(turn.order, |m| m.max(turn.order)));
                if turn.order < self.min_turn {
                    trace!("aai: ignoring turn {} from an earlier press", turn.order);
                    return false;
                }
                let text = turn.transcript.trim();
                // With `format_turns`, an unformatted end-of-turn is followed
                // by the formatted one; keep the turn open until it lands.
                if turn.end_of_turn && turn.formatted {
                    if !text.is_empty() {
                        self.finals.insert(turn.order, text.to_string());
                    }
                    if self.partial.as_ref().is_some_and(|(o, _)| *o <= turn.order) {
                        self.partial = None;
                    }
                    self.speech_open = false;
                    if let Some(fe) = self.force_sent_at {
                        if now >= fe + FORCED_FINAL_MIN {
                            self.final_after_force = true;
                        }
                    }
                } else if !text.is_empty() {
                    self.partial = Some((turn.order, text.to_string()));
                }
                true
            }
            _ => false,
        }
    }

    fn turn_open(&self) -> bool {
        self.speech_open || self.partial.is_some()
    }

    fn final_text(&self) -> String {
        join(self.finals.values().map(String::as_str))
    }

    /// Finals plus the open turn's latest hypothesis: what gets typed if
    /// the final never comes.
    fn best_text(&self) -> String {
        let partial = self.partial.as_ref().map(|(_, t)| t.as_str());
        join(self.finals.values().map(String::as_str).chain(partial))
    }
}

fn join<'a>(parts: impl Iterator<Item = &'a str>) -> String {
    parts
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, PartialEq)]
enum Decision {
    /// Every turn of the press has its final text.
    Done,
    /// Re-check at this instant, or sooner if a message lands.
    WaitUntil(Instant),
    /// The hard deadline passed with a turn still open.
    TimedOut,
}

/// The release rule, pure so it can be tested without a network:
/// - Until the session has begun and `ForceEndpoint` has gone out (the
///   socket may still be connecting) keep waiting, up to `silent`.
/// - While a turn is open (speech heard, or a partial without a final)
///   wait for its final, up to the hard deadline.
/// - With no turn open, finish as soon as the reply to `ForceEndpoint`
///   lands; if none comes, the press ended in silence, so finish
///   `QUIET_AFTER_FORCE` after sending it.
/// - Speech heard but no word back at all: finish `SPEECH_ONLY_GRACE`
///   after `ForceEndpoint` (there is no text to lose).
///
/// A session that begins after `ForceEndpoint` went out answers it from
/// then on, so both waits count from the later of the two.
fn decide(st: &PressState, now: Instant, silent: Instant, deadline: Instant) -> Decision {
    let answering_since = st.force_sent_at.zip(st.begun_at).map(|(f, b)| f.max(b));
    if answering_since.is_none() && !st.turn_open() {
        let deadline = deadline.min(silent);
        return wait_or_stop(now, deadline, deadline);
    }
    if let Some(fe) = answering_since {
        if !st.turn_open() {
            let quiet_end = fe + QUIET_AFTER_FORCE;
            if st.final_after_force || now >= quiet_end {
                return Decision::Done;
            }
            return wait_or_stop(now, quiet_end, deadline);
        }
        // Speech was detected but no word ever came back, not even a
        // partial: the server answers a real turn within ~0.25 s, so
        // past this grace it was a noise, and nothing is lost by ending.
        let grace_end = fe + SPEECH_ONLY_GRACE;
        if st.partial.is_none() && st.speech_open {
            if now >= grace_end {
                return Decision::Done;
            }
            return wait_or_stop(now, grace_end, deadline);
        }
    }
    wait_or_stop(now, deadline, deadline)
}

/// Look again at `at`; past `deadline` the press is not finished, even
/// when nothing says so.
fn wait_or_stop(now: Instant, at: Instant, deadline: Instant) -> Decision {
    if now >= deadline {
        Decision::TimedOut
    } else {
        Decision::WaitUntil(at.min(deadline))
    }
}

// ── Server messages ────────────────────────────────────────────────

#[derive(Debug, PartialEq)]
struct Turn {
    order: u32,
    end_of_turn: bool,
    formatted: bool,
    transcript: String,
}

#[derive(Debug, PartialEq)]
enum ServerMsg {
    Begin { id: String, model: Option<String> },
    SpeechStarted,
    Turn(Turn),
    Termination,
    Error(String),
    Other,
}

#[derive(Deserialize)]
struct RawMsg {
    #[serde(rename = "type")]
    msg_type: Option<String>,
    id: Option<String>,
    configuration: Option<RawConfig>,
    turn_order: Option<u32>,
    end_of_turn: Option<bool>,
    turn_is_formatted: Option<bool>,
    transcript: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct RawConfig {
    model: Option<String>,
}

fn parse_message(text: &str) -> ServerMsg {
    let Ok(raw) = serde_json::from_str::<RawMsg>(text) else {
        return ServerMsg::Other;
    };
    if let Some(err) = raw.error {
        return ServerMsg::Error(err);
    }
    match raw.msg_type.as_deref() {
        Some("Begin") => ServerMsg::Begin {
            id: raw.id.unwrap_or_default(),
            model: raw.configuration.and_then(|c| c.model),
        },
        Some("SpeechStarted") => ServerMsg::SpeechStarted,
        Some("Turn") => match raw.turn_order {
            Some(order) => ServerMsg::Turn(Turn {
                order,
                end_of_turn: raw.end_of_turn.unwrap_or(false),
                formatted: raw.turn_is_formatted.unwrap_or(false),
                transcript: raw.transcript.unwrap_or_default(),
            }),
            None => ServerMsg::Other,
        },
        Some("Termination") => ServerMsg::Termination,
        _ => ServerMsg::Other,
    }
}

// ── Backend ────────────────────────────────────────────────────────

/// The AssemblyAI side of the shared [`crate::connection`].
struct Wire {
    api_key: String,
    model: String,
    press: Mutex<PressState>,
    changed: Notify,
}

impl Protocol for Wire {
    fn name(&self) -> &'static str {
        "assemblyai"
    }

    fn auth(&self) -> String {
        self.api_key.clone()
    }

    fn chunk_bytes(&self) -> usize {
        CHUNK_BYTES
    }

    fn keepalive(&self) -> Duration {
        KEEPALIVE_INTERVAL
    }

    fn finalize(&self) -> &'static str {
        r#"{"type":"ForceEndpoint"}"#
    }

    fn goodbye(&self) -> &'static str {
        r#"{"type":"Terminate"}"#
    }

    fn on_open(&self) {
        self.press.lock().reset_for_new_socket();
    }

    fn on_finalize_sent(&self) {
        self.press.lock().force_sent_at = Some(Instant::now());
        self.changed.notify_one();
    }

    fn on_text(&self, text: &str) -> Heard {
        let msg = parse_message(text);
        let mut heard = Heard::Noted;
        match &msg {
            ServerMsg::Begin { id, model } => {
                info!(
                    "assemblyai: session {id} began (model {})",
                    model.as_deref().unwrap_or("?")
                );
                if model.as_deref().is_some_and(|m| m != self.model) {
                    warn!(
                        "assemblyai: asked for model {} but the server runs {:?}",
                        self.model, model
                    );
                }
            }
            ServerMsg::Turn(t) => {
                if t.end_of_turn && t.formatted {
                    debug!("aai final #{}: {:?}", t.order, t.transcript);
                } else {
                    trace!("aai partial #{}: {:?}", t.order, t.transcript);
                }
                if !t.transcript.trim().is_empty() {
                    heard = Heard::Answer;
                }
            }
            ServerMsg::Termination => return Heard::Over("server sent Termination".into()),
            ServerMsg::Error(e) => {
                return match fault_of(e) {
                    Some(fault) => Heard::Failed(fault, format!("server error: {e}")),
                    None => Heard::Over(e.clone()),
                }
            }
            ServerMsg::SpeechStarted | ServerMsg::Other => trace!("aai: {text}"),
        }
        let wake = self.press.lock().apply(&msg, Instant::now());
        if wake {
            self.changed.notify_one();
        }
        heard
    }

    fn is_last(&self, text: &str) -> bool {
        parse_message(text) == ServerMsg::Termination
    }

    fn on_close(&self, _code: u16, reason: &str) -> Option<Fault> {
        fault_of(reason)
    }
}

/// What an error text of the streaming API means; `None` for a session
/// that ran out its time, which is no failure. Decided by the text, since
/// code 1008 covers both a refused key and the limit on new sessions a
/// minute ("Too many concurrent sessions"):
/// <https://www.assemblyai.com/docs/streaming/common-session-errors-and-closures>
fn fault_of(error: &str) -> Option<Fault> {
    let e = error.to_ascii_lowercase();
    if e.contains("session expired") || e.contains("due to inactivity") {
        None
    } else if e.contains("insufficient funds") {
        Some(Fault::NoCredit)
    } else if e.contains("too many concurrent sessions") {
        Some(Fault::NotAnswering)
    } else if e.contains("unauthorized") || e.contains("invalid api key") {
        Some(Fault::KeyRefused)
    } else {
        Some(Fault::NotAnswering)
    }
}

pub struct AssemblyAi {
    link: Link<Wire>,
}

impl AssemblyAi {
    pub fn new(api_key: impl Into<String>, cfg: Config) -> Result<Self, SttError> {
        let api_key = api_key.into();
        if api_key.is_empty() {
            return Err(SttError::MissingKey("ASSEMBLYAI_API_KEY"));
        }
        let wire = Wire {
            api_key,
            model: cfg.speech_model.clone(),
            press: Mutex::new(PressState::default()),
            changed: Notify::new(),
        };
        Ok(Self {
            link: Link::new(wire, build_url(&cfg)?, cfg.warm()),
        })
    }
}

#[async_trait]
impl Stt for AssemblyAi {
    fn name(&self) -> &'static str {
        self.link.proto.name()
    }

    async fn start(&self, events: mpsc::Sender<BackendEvent>) -> Result<(), SttError> {
        self.link.start(events)
    }

    async fn begin_session(&self) {
        self.link.proto.press.lock().begin();
        self.link.begin();
    }

    async fn send_audio(&self, pcm: &[u8]) {
        self.link.audio(pcm);
    }

    async fn end_session(&self, patience: Patience) -> SessionResult {
        let started = Instant::now();
        let silent = started + patience.silent;
        let deadline = patience.until.min(started + patience.total);
        let wire = &self.link.proto;
        let mut ending = self.link.finalize();

        let transcript = loop {
            // Register interest before reading the state so a message
            // that lands in between still wakes us.
            let changed = wire.changed.notified();
            let decision = decide(&wire.press.lock(), Instant::now(), silent, deadline);
            match decision {
                Decision::Done => {
                    ending.end = PressEnd::Complete;
                    break wire.press.lock().final_text();
                }
                Decision::TimedOut => {
                    if Instant::now() < patience.until {
                        ending.end = PressEnd::Unanswered;
                    }
                    let st = wire.press.lock();
                    let best = st.best_text();
                    warn!(
                        "assemblyai: final text did not arrive within {:?} \
                         (ForceEndpoint sent: {}); best text so far: {best:?}",
                        started.elapsed(),
                        st.force_sent_at.is_some()
                    );
                    break String::new();
                }
                Decision::WaitUntil(at) => {
                    let _ = tokio::time::timeout_at(at.into(), changed).await;
                }
            }
        };
        SessionResult {
            transcript,
            finalize_latency: started.elapsed(),
            end: ending.end,
        }
    }

    fn health(&self) -> watch::Receiver<Health> {
        self.link.health()
    }

    async fn stop(&self) {
        self.link.stop().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        close_after, fail_after, patience, spawn_mock, text_after, Ctx, MockIn, MockServer, Reply,
        AAI_BEGIN as BEGIN, AAI_CANCELLED, AAI_TOO_MANY,
    };

    fn turn(order: u32, end_of_turn: bool, transcript: &str) -> String {
        format!(
            r#"{{"type":"Turn","turn_order":{order},"turn_is_formatted":true,"end_of_turn":{end_of_turn},"transcript":"{transcript}","words":[]}}"#
        )
    }

    fn query(url: &Url) -> Vec<(String, String)> {
        url.query_pairs().into_owned().collect()
    }

    fn get<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
        pairs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    // ── URL and parameters ─────────────────────────────────────────

    #[test]
    fn url_carries_model_audio_format_language_and_keyterms() {
        let cfg = Config {
            keyterms: vec!["Kubernetes".into(), " PostgreSQL ".into(), "".into()],
            ..Config::default()
        };
        let url = build_url(&cfg).unwrap();
        assert_eq!(url.scheme(), "wss");
        assert_eq!(url.host_str(), Some("streaming.assemblyai.com"));
        assert_eq!(url.path(), "/v3/ws");
        let q = query(&url);
        assert_eq!(get(&q, "speech_model"), Some("universal-3-6-pro"));
        assert_eq!(get(&q, "sample_rate"), Some("16000"));
        assert_eq!(get(&q, "encoding"), Some("pcm_s16le"));
        assert_eq!(get(&q, "format_turns"), Some("true"));
        assert_eq!(get(&q, "language_codes"), Some(r#"["en"]"#));
        // A pause inside one press never ends the turn.
        assert_eq!(get(&q, "min_turn_silence"), Some("10000"));
        assert_eq!(get(&q, "max_turn_silence"), Some("10000"));
        // A JSON array, trimmed, blanks dropped.
        assert_eq!(
            get(&q, "keyterms_prompt"),
            Some(r#"["Kubernetes","PostgreSQL"]"#)
        );
        // Billing safety net: 60 s warm window + 30 s.
        assert_eq!(get(&q, "inactivity_timeout"), Some("90"));
    }

    #[test]
    fn url_omits_empty_keyterms_and_caps_at_100() {
        let q = query(&build_url(&Config::default()).unwrap());
        assert_eq!(get(&q, "keyterms_prompt"), None);

        let cfg = Config {
            keyterms: (0..150).map(|i| format!("term{i}")).collect(),
            ..Config::default()
        };
        let q = query(&build_url(&cfg).unwrap());
        let terms: Vec<String> = serde_json::from_str(get(&q, "keyterms_prompt").unwrap()).unwrap();
        assert_eq!(terms.len(), 100);
        assert_eq!(terms[99], "term99");
    }

    #[test]
    fn always_open_mode_sets_no_inactivity_timeout() {
        let cfg = Config {
            warm_secs: 0,
            ..Config::default()
        };
        let q = query(&build_url(&cfg).unwrap());
        assert_eq!(get(&q, "inactivity_timeout"), None);
    }

    // ── Message parsing ────────────────────────────────────────────

    #[test]
    fn parses_begin_turns_and_termination() {
        assert_eq!(
            parse_message(BEGIN),
            ServerMsg::Begin {
                id: "s-1".into(),
                model: Some("universal-3-6-pro".into())
            }
        );
        assert_eq!(
            parse_message(&turn(3, true, "Hello, Kubernetes.")),
            ServerMsg::Turn(Turn {
                order: 3,
                end_of_turn: true,
                formatted: true,
                transcript: "Hello, Kubernetes.".into()
            })
        );
        assert_eq!(
            parse_message(r#"{"type":"SpeechStarted","timestamp":1200,"confidence":0.9}"#),
            ServerMsg::SpeechStarted
        );
        assert_eq!(
            parse_message(
                r#"{"type":"Termination","audio_duration_seconds":1,"session_duration_seconds":2}"#
            ),
            ServerMsg::Termination
        );
    }

    #[test]
    fn parses_errors_and_ignores_junk() {
        assert_eq!(
            parse_message(r#"{"error":"Invalid API key"}"#),
            ServerMsg::Error("Invalid API key".into())
        );
        assert_eq!(parse_message("not json"), ServerMsg::Other);
        assert_eq!(parse_message(r#"{"type":"Turn"}"#), ServerMsg::Other);
        assert_eq!(parse_message(r#"{"type":"Heartbeat"}"#), ServerMsg::Other);
    }

    // ── Press state and the release rule ───────────────────────────

    fn decide_at(st: &PressState, now: Instant, deadline: Instant) -> Decision {
        decide(st, now, deadline, deadline)
    }

    fn apply(st: &mut PressState, json: &str, at: Instant) {
        st.apply(&parse_message(json), at);
    }

    #[test]
    fn finals_join_in_turn_order_and_partials_are_not_final() {
        let t = Instant::now();
        let mut st = PressState::default();
        apply(&mut st, r#"{"type":"SpeechStarted"}"#, t);
        apply(&mut st, &turn(0, false, "Open the"), t);
        assert!(st.turn_open());
        assert_eq!(st.final_text(), "");
        assert_eq!(st.best_text(), "Open the");
        apply(&mut st, &turn(0, true, "Open the Grafana dashboard."), t);
        apply(&mut st, &turn(1, false, "Then send"), t);
        assert_eq!(st.final_text(), "Open the Grafana dashboard.");
        apply(&mut st, &turn(1, true, "Then send it to Priya."), t);
        assert!(!st.turn_open());
        assert_eq!(
            st.final_text(),
            "Open the Grafana dashboard. Then send it to Priya."
        );
    }

    #[test]
    fn unformatted_end_of_turn_keeps_the_turn_open() {
        let t = Instant::now();
        let mut st = PressState::default();
        apply(
            &mut st,
            r#"{"type":"Turn","turn_order":0,"turn_is_formatted":false,"end_of_turn":true,"transcript":"hello world"}"#,
            t,
        );
        assert!(st.turn_open());
        assert_eq!(st.final_text(), "");
        apply(&mut st, &turn(0, true, "Hello world."), t);
        assert!(!st.turn_open());
        assert_eq!(st.final_text(), "Hello world.");
    }

    #[test]
    fn turns_of_an_earlier_press_are_ignored() {
        let t = Instant::now();
        let mut st = PressState::default();
        apply(&mut st, &turn(0, true, "First press."), t);
        apply(&mut st, &turn(1, false, "timed out partial"), t);
        st.begin();
        assert_eq!(st.min_turn, 2);
        // The late final of turn 1 belongs to the previous press.
        apply(&mut st, &turn(1, true, "Timed out partial."), t);
        apply(&mut st, &turn(2, true, "Second press."), t);
        assert_eq!(st.final_text(), "Second press.");
    }

    #[test]
    fn release_waits_while_a_turn_is_open_and_ends_on_its_final() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(4);
        let mut st = PressState {
            begun_at: Some(t0),
            ..PressState::default()
        };
        apply(&mut st, &turn(0, false, "Can you push"), t0);
        // ForceEndpoint not sent yet (still connecting): wait.
        assert_eq!(decide_at(&st, t0, deadline), Decision::WaitUntil(deadline));
        st.force_sent_at = Some(t0);
        // A turn is open: wait for its final, however long it takes,
        // up to the deadline. This is the case the old fixed 350 ms wait cut.
        let t500 = t0 + Duration::from_millis(500);
        assert_eq!(
            decide_at(&st, t500, deadline),
            Decision::WaitUntil(deadline)
        );
        apply(&mut st, &turn(0, true, "Can you push the fix?"), t500);
        assert_eq!(decide_at(&st, t500, deadline), Decision::Done);
        assert_eq!(st.final_text(), "Can you push the fix?");
    }

    #[test]
    fn short_press_ends_on_the_forced_final_even_without_a_partial() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(4);
        let mut st = PressState {
            force_sent_at: Some(t0),
            begun_at: Some(t0),
            ..PressState::default()
        };
        // Nothing heard yet: wait for the quiet window.
        assert_eq!(
            decide_at(&st, t0, deadline),
            Decision::WaitUntil(t0 + QUIET_AFTER_FORCE)
        );
        // The server's reply to ForceEndpoint: SpeechStarted + final.
        let t190 = t0 + Duration::from_millis(190);
        apply(&mut st, r#"{"type":"SpeechStarted"}"#, t190);
        apply(&mut st, &turn(0, true, "Yes, ship it."), t190);
        assert_eq!(decide_at(&st, t190, deadline), Decision::Done);
        assert_eq!(st.final_text(), "Yes, ship it.");
    }

    #[test]
    fn a_turn_closed_just_before_the_force_does_not_end_the_wait_early() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(4);
        let mut st = PressState {
            force_sent_at: Some(t0),
            begun_at: Some(t0),
            ..PressState::default()
        };
        // A final already in flight when ForceEndpoint went out.
        apply(
            &mut st,
            &turn(0, true, "Open the dashboard."),
            t0 + Duration::from_millis(20),
        );
        assert!(!st.final_after_force);
        assert_eq!(
            decide_at(&st, t0 + Duration::from_millis(20), deadline),
            Decision::WaitUntil(t0 + QUIET_AFTER_FORCE)
        );
        // The forced reply for trailing speech then lands.
        let t200 = t0 + Duration::from_millis(200);
        apply(&mut st, r#"{"type":"SpeechStarted"}"#, t200);
        apply(&mut st, &turn(1, true, "Then email Priya."), t200);
        assert_eq!(decide_at(&st, t200, deadline), Decision::Done);
        assert_eq!(st.final_text(), "Open the dashboard. Then email Priya.");
    }

    #[test]
    fn silent_press_ends_after_the_quiet_window() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(4);
        let st = PressState {
            force_sent_at: Some(t0),
            begun_at: Some(t0),
            ..PressState::default()
        };
        assert_eq!(
            decide_at(&st, t0 + QUIET_AFTER_FORCE, deadline),
            Decision::Done
        );
        assert_eq!(st.final_text(), "");
    }

    /// 30 December 2026, 11:14:40: F9 was let go just as the socket opened
    /// and the session began 0.7 s later, too late for the quiet window.
    #[test]
    fn the_quiet_window_starts_when_the_session_begins() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(4);
        let mut st = PressState {
            force_sent_at: Some(t0),
            ..PressState::default()
        };
        let t700 = t0 + Duration::from_millis(700);
        assert_eq!(
            decide_at(&st, t700, deadline),
            Decision::WaitUntil(deadline)
        );
        apply(&mut st, BEGIN, t700);
        assert_eq!(
            decide_at(&st, t700, deadline),
            Decision::WaitUntil(t700 + QUIET_AFTER_FORCE)
        );
        // A service that never begins the session has failed.
        let silent = t0 + Duration::from_secs(2);
        let mute = PressState::default();
        assert_eq!(decide(&mute, silent, silent, deadline), Decision::TimedOut);
    }

    #[test]
    fn speech_without_words_ends_after_the_grace() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(4);
        let mut st = PressState {
            force_sent_at: Some(t0),
            begun_at: Some(t0),
            ..PressState::default()
        };
        apply(&mut st, r#"{"type":"SpeechStarted"}"#, t0);
        assert_eq!(
            decide_at(&st, t0, deadline),
            Decision::WaitUntil(t0 + SPEECH_ONLY_GRACE)
        );
        assert_eq!(
            decide_at(&st, t0 + SPEECH_ONLY_GRACE, deadline),
            Decision::Done
        );
    }

    #[test]
    fn deadline_with_an_open_turn_times_out_with_the_best_text() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(4);
        let mut st = PressState {
            force_sent_at: Some(t0),
            begun_at: Some(t0),
            ..PressState::default()
        };
        apply(&mut st, &turn(0, true, "First sentence."), t0);
        apply(&mut st, &turn(1, false, "and the second"), t0);
        assert_eq!(decide_at(&st, deadline, deadline), Decision::TimedOut);
        assert_eq!(st.best_text(), "First sentence. and the second");
    }

    // ── Against a scripted local server ────────────────────────────

    /// A server that answers ForceEndpoint like AssemblyAI does: the
    /// formatted final of the open turn after `reply_ms`.
    async fn server(reply_ms: u64, text: &'static str) -> MockServer {
        spawn_mock(
            |_| vec![text_after(5, BEGIN)],
            move |_ctx: &Ctx, msg: &MockIn| -> Vec<Reply> {
                match msg {
                    MockIn::Text(t) if t.contains("ForceEndpoint") => vec![
                        text_after(reply_ms.saturating_sub(5), r#"{"type":"SpeechStarted"}"#),
                        text_after(reply_ms, turn(0, true, text)),
                    ],
                    _ => vec![],
                }
            },
        )
        .await
    }

    fn backend(server: &MockServer, warm_secs: u64) -> AssemblyAi {
        AssemblyAi::new(
            "test-key",
            Config {
                endpoint: server.url.clone(),
                keyterms: vec!["PostgreSQL".into()],
                warm_secs,
                ..Config::default()
            },
        )
        .unwrap()
    }

    async fn wait_for(cond: impl Fn() -> bool) {
        let give_up = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < give_up, "condition never became true");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn press(aai: &AssemblyAi, frames: usize, timeout_ms: u64) -> SessionResult {
        aai.begin_session().await;
        for _ in 0..frames {
            aai.send_audio(&[7u8; 800]).await;
        }
        aai.end_session(patience(timeout_ms)).await
    }

    #[tokio::test]
    async fn waits_for_a_slow_final_that_the_old_350ms_timeout_cut() {
        let server = server(500, "Can you push the fix to GitHub tonight?").await;
        let aai = backend(&server, 60);
        let (tx, _rx) = mpsc::channel(8);
        aai.start(tx).await.unwrap();
        wait_for(|| server.connection_count() == 1).await;

        let result = press(&aai, 10, 4000).await;
        assert_eq!(result.transcript, "Can you push the fix to GitHub tonight?");
        assert!(result.finalize_latency >= Duration::from_millis(480));
        assert!(result.finalize_latency < Duration::from_millis(1500));

        // Auth header and parameters reached the server.
        let (uri, auth) = server.requests.lock()[0].clone();
        assert_eq!(auth, "test-key");
        assert!(uri.contains("speech_model=universal-3-6-pro"));
        assert!(uri.contains("keyterms_prompt="));
        // Every audio frame is 50 ms: 10 x 25 ms frames = 5 chunks.
        assert_eq!(server.audio_frames(), vec![CHUNK_BYTES; 5]);
        assert_eq!(
            server.texts(),
            vec![r#"{"type":"ForceEndpoint"}"#.to_string()]
        );
    }

    #[tokio::test]
    async fn first_word_survives_a_press_that_has_to_reconnect() {
        let server = server(150, "Hello PostgreSQL.").await;
        // Warm window of 1 s, so the start-up session closes on its own.
        let aai = backend(&server, 1);
        let (tx, _rx) = mpsc::channel(8);
        aai.start(tx).await.unwrap();
        wait_for(|| server.texts().iter().any(|t| t.contains("Terminate"))).await;

        // The press finds no session: its audio is kept from the first
        // frame and all of it reaches the new session.
        let result = press(&aai, 11, 4000).await;
        assert_eq!(server.connection_count(), 2);
        assert_eq!(result.transcript, "Hello PostgreSQL.");
        let second: usize = server
            .received
            .lock()
            .iter()
            .filter(|(c, m)| *c == 1 && matches!(m, MockIn::Audio(_)))
            .count();
        // 11 frames = 5 whole chunks + 1 padded tail.
        assert_eq!(second, 6);
    }

    #[tokio::test]
    async fn a_dropped_socket_mid_press_is_replayed_into_a_new_session() {
        let server = spawn_mock(
            |_| vec![text_after(5, BEGIN)],
            |ctx: &Ctx, msg: &MockIn| -> Vec<Reply> {
                match (ctx.connection, msg) {
                    // The first session dies after 4 chunks of the press.
                    (0, MockIn::Audio(_)) if ctx.audio_bytes == 4 * CHUNK_BYTES => {
                        vec![close_after(0)]
                    }
                    (1, MockIn::Text(t)) if t.contains("ForceEndpoint") => {
                        vec![text_after(150, turn(0, true, "Every word of the press."))]
                    }
                    _ => vec![],
                }
            },
        )
        .await;
        let aai = backend(&server, 60);
        let (tx, mut rx) = mpsc::channel(8);
        aai.start(tx).await.unwrap();
        wait_for(|| server.connection_count() == 1).await;

        aai.begin_session().await;
        for _ in 0..20 {
            aai.send_audio(&[7u8; 800]).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let result = aai.end_session(patience(4000)).await;
        assert_eq!(result.transcript, "Every word of the press.");
        // All 20 frames (10 chunks) went to the second session.
        let replayed = server
            .received
            .lock()
            .iter()
            .filter(|(c, m)| *c == 1 && matches!(m, MockIn::Audio(_)))
            .count();
        assert_eq!(replayed, 10);
        assert!(matches!(rx.try_recv(), Ok(BackendEvent::SocketLost(_))));
    }

    #[tokio::test]
    async fn silent_press_returns_empty_after_the_quiet_window() {
        // This server never answers ForceEndpoint, like the real one
        // when no speech is pending.
        let server = spawn_mock(|_| vec![text_after(5, BEGIN)], |_, _| vec![]).await;
        let aai = backend(&server, 60);
        let (tx, _rx) = mpsc::channel(8);
        aai.start(tx).await.unwrap();
        wait_for(|| server.connection_count() == 1).await;

        let result = press(&aai, 8, 4000).await;
        assert_eq!(result.transcript, "");
        assert!(result.finalize_latency >= QUIET_AFTER_FORCE);
        assert!(result.finalize_latency < QUIET_AFTER_FORCE + Duration::from_millis(400));
    }

    #[tokio::test]
    async fn stop_terminates_the_session() {
        let server = server(150, "x").await;
        let aai = backend(&server, 60);
        let (tx, _rx) = mpsc::channel(8);
        aai.start(tx).await.unwrap();
        wait_for(|| server.connection_count() == 1).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        aai.stop().await;
        wait_for(|| {
            server
                .texts()
                .iter()
                .any(|t| t == r#"{"type":"Terminate"}"#)
        })
        .await;
    }

    /// 30 December 2026, replayed: the session begins, takes the audio and
    /// says nothing; 5 seconds later the service cancels it (3005), and
    /// from then on refuses every new one (1008). The app opened about 25
    /// connections in 10 seconds.
    #[tokio::test]
    async fn a_failing_service_is_not_hammered() {
        let server = spawn_mock(
            |connection| match connection {
                0 => {
                    let mut replies = vec![text_after(5, BEGIN)];
                    replies.extend(fail_after(5000, AAI_CANCELLED, 3005));
                    replies
                }
                _ => fail_after(15, AAI_TOO_MANY, 1008),
            },
            |_, _| vec![],
        )
        .await;
        let aai = backend(&server, 60);
        let (tx, _rx) = mpsc::channel(64);
        aai.start(tx).await.unwrap();
        aai.begin_session().await;
        // F9 stays down through the failure and 4 seconds after it.
        for _ in 0..360 {
            aai.send_audio(&[7u8; 800]).await;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let tries = server.connection_count() - 1;
        // Waits of about 0.5, 1 and 2 s fit in 4 s.
        assert!((2..=4).contains(&tries), "{tries} reconnects in 4 s");
    }
}
