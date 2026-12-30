//! Deepgram Nova-3 streaming over `tokio-tungstenite`.
//!
//! Deepgram bills the audio sent, not the time a socket is open, so as the
//! chosen service it keeps one socket open across F9 presses, kept alive.
//! Standing in for the other service it closes after `warm_secs` without a
//! press. Connecting and reconnecting live in `connection`.
//!
//! Wire protocol (Listen WebSocket API):
//! - URL: `wss://api.deepgram.com/v1/listen?<params>`
//! - Auth: `Authorization: Token <key>` header
//! - Send: raw int16 PCM bytes as binary WS frames
//! - Send: `{"type":"Finalize"}` text frame to force the server to emit its final transcript;
//!   the reply to it carries `"from_finalize": true` (sent even when it is empty)
//! - Send: `{"type":"KeepAlive"}` text frame periodically (every 8 s)
//! - Receive: JSON `{ "type": "Results", "is_final": true|false,
//!                    "from_finalize": true|false,
//!                    "channel": { "alternatives": [{ "transcript": "..." }] } }`
//! - Nova-3 boosts words with `keyterm=`; the older `keywords=` param is
//!   rejected with HTTP 400 on Nova-3, so it is never sent.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::Deserialize;
use tokio::sync::{mpsc, watch, Notify};
use tracing::{debug, trace, warn};
use url::Url;

use f9_talk_core::FRAME_BYTES;

use crate::connection::{Heard, Link, Protocol};
use crate::{
    BackendEvent, Fault, Health, Patience, PressEnd, SessionResult, Stt, SttError, STT_SAMPLE_RATE,
};

pub const DEFAULT_ENDPOINT: &str = "wss://api.deepgram.com/v1/listen";
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(8);

#[derive(Debug, Clone)]
pub struct Config {
    /// Listen WebSocket endpoint (overridden by tests with a local mock).
    pub endpoint: String,
    pub model: String,
    pub language: String,
    /// Names and jargon to boost (`keyterm` query param).
    pub keyterms: Vec<String>,
    /// Seconds the socket stays open after a press. 0 = always open.
    pub warm_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            endpoint: DEFAULT_ENDPOINT.into(),
            model: "nova-3".into(),
            language: "en".into(),
            keyterms: vec![],
            warm_secs: 0,
        }
    }
}

fn build_url(cfg: &Config) -> Result<Url, SttError> {
    let mut u = Url::parse(&cfg.endpoint).map_err(|e| SttError::Internal(e.to_string()))?;
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("model", &cfg.model);
        q.append_pair("language", &cfg.language);
        q.append_pair("encoding", "linear16");
        q.append_pair("sample_rate", &STT_SAMPLE_RATE.to_string());
        q.append_pair("channels", "1");
        q.append_pair("interim_results", "false");
        q.append_pair("smart_format", "true");
        q.append_pair("punctuate", "true");
        // Measured 2026-10-02: a 1.6 s pause splits the sentence at any
        // endpointing value (25, 100, 300, false), and 100 or 300 with
        // keyterms make Nova-3 Title-Case a whole segment ("To Open A
        // Pull Request"), so 25 stays.
        q.append_pair("endpointing", "25");
        q.append_pair("no_delay", "true");
        for term in &cfg.keyterms {
            q.append_pair("keyterm", term);
        }
    }
    Ok(u)
}

/// What Deepgram has said about the current press.
#[derive(Debug, Default)]
struct PressState {
    finals: Vec<String>,
    finalize_sent: bool,
    /// The reply to Finalize is in, so every final of the press is too.
    done: bool,
}

/// The Deepgram side of the shared [`crate::connection`].
struct Wire {
    api_key: String,
    press: Mutex<PressState>,
    changed: Notify,
}

impl Protocol for Wire {
    fn name(&self) -> &'static str {
        "deepgram"
    }

    fn auth(&self) -> String {
        format!("Token {}", self.api_key)
    }

    fn chunk_bytes(&self) -> usize {
        FRAME_BYTES
    }

    fn keepalive(&self) -> Duration {
        KEEPALIVE_INTERVAL
    }

    fn finalize(&self) -> &'static str {
        r#"{"type":"Finalize"}"#
    }

    fn goodbye(&self) -> &'static str {
        r#"{"type":"CloseStream"}"#
    }

    fn on_open(&self) {
        *self.press.lock() = PressState::default();
    }

    fn on_finalize_sent(&self) {
        self.press.lock().finalize_sent = true;
    }

    fn on_text(&self, text: &str) -> Heard {
        let fin = match parse_message(text) {
            DgHeard::Final(fin) => fin,
            DgHeard::Error(e) => {
                return Heard::Failed(Fault::NotAnswering, format!("server error: {e}"));
            }
            DgHeard::Other => {
                // Non-JSON, partial, or otherwise uninteresting: log at trace
                // so debug logs don't get spammed by every interim Result.
                trace!("dg: skipped payload: {text:?}");
                return Heard::Noted;
            }
        };
        let mut st = self.press.lock();
        if let Some(transcript) = fin.transcript {
            debug!(
                "dg final: {transcript:?} (from_finalize={})",
                fin.from_finalize
            );
            st.finals.push(transcript);
        }
        // The reply to this press's Finalize: every final for its audio is in.
        if fin.from_finalize && st.finalize_sent {
            st.done = true;
            self.changed.notify_one();
        }
        Heard::Answer
    }

    fn is_last(&self, _text: &str) -> bool {
        false // it closes the socket itself
    }

    fn on_close(&self, _code: u16, _reason: &str) -> Option<Fault> {
        Some(Fault::NotAnswering)
    }
}

pub struct Deepgram {
    link: Link<Wire>,
}

impl Deepgram {
    pub fn new(api_key: impl Into<String>, cfg: Config) -> Result<Self, SttError> {
        let api_key = api_key.into();
        if api_key.is_empty() {
            return Err(SttError::MissingKey("DEEPGRAM_API_KEY"));
        }
        let wire = Wire {
            api_key,
            press: Mutex::new(PressState::default()),
            changed: Notify::new(),
        };
        let warm = (cfg.warm_secs > 0).then(|| Duration::from_secs(cfg.warm_secs));
        Ok(Self {
            link: Link::new(wire, build_url(&cfg)?, warm),
        })
    }
}

#[async_trait]
impl Stt for Deepgram {
    fn name(&self) -> &'static str {
        self.link.proto.name()
    }

    async fn start(&self, events: mpsc::Sender<BackendEvent>) -> Result<(), SttError> {
        self.link.start(events)
    }

    async fn begin_session(&self) {
        *self.link.proto.press.lock() = PressState::default();
        self.link.begin();
    }

    async fn send_audio(&self, pcm: &[u8]) {
        self.link.audio(pcm);
    }

    /// Wait for the reply to Finalize: Deepgram sends it after every
    /// segment final of this press's audio (also when it heard nothing),
    /// so once it lands the transcript is complete. Segment finals that
    /// land first (a pause mid-sentence) do not end the wait.
    async fn end_session(&self, patience: Patience) -> SessionResult {
        let started = Instant::now();
        let wire = &self.link.proto;
        let mut ending = self.link.finalize();
        loop {
            // Register interest before reading the state so a reply that
            // lands in between still wakes us.
            let changed = wire.changed.notified();
            let (done, heard) = {
                let st = wire.press.lock();
                (st.done, !st.finals.is_empty())
            };
            if done {
                ending.end = PressEnd::Complete;
                break;
            }
            let limit = if heard {
                patience.total
            } else {
                patience.silent.min(patience.total)
            };
            let deadline = patience.until.min(started + limit);
            let now = Instant::now();
            if now >= deadline {
                if now < patience.until {
                    ending.end = PressEnd::Unanswered;
                }
                warn!("deepgram: no Finalize reply within {:?}", started.elapsed());
                break;
            }
            let _ = tokio::time::timeout_at(deadline.into(), changed).await;
        }
        let transcript = match ending.end {
            PressEnd::Complete => wire.press.lock().finals.join(" "),
            _ => String::new(),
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

#[derive(Deserialize)]
struct DgMessage {
    #[serde(rename = "type")]
    msg_type: Option<String>,
    is_final: Option<bool>,
    from_finalize: Option<bool>,
    channel: Option<DgChannel>,
    description: Option<String>,
}

#[derive(Deserialize)]
struct DgChannel {
    alternatives: Vec<DgAlternative>,
}

#[derive(Deserialize)]
struct DgAlternative {
    transcript: String,
}

/// One final `Results` frame: its transcript (`None` when empty) and
/// whether it is the reply to our Finalize.
#[derive(Debug, PartialEq)]
struct DgFinal {
    transcript: Option<String>,
    from_finalize: bool,
}

#[derive(Debug, PartialEq)]
enum DgHeard {
    Final(DgFinal),
    Error(String),
    /// Partials (`is_final=false`), metadata, unparseable JSON.
    Other,
}

/// Parse one Deepgram text frame. A final with an empty transcript still
/// comes back (as `transcript: None`) because the Finalize reply for a
/// silent press is exactly that. Pure: used both by the live message
/// handler and unit tests.
fn parse_message(text: &str) -> DgHeard {
    let Ok(parsed) = serde_json::from_str::<DgMessage>(text) else {
        return DgHeard::Other;
    };
    match parsed.msg_type.as_deref() {
        Some("Results") if parsed.is_final.unwrap_or(false) => {}
        Some("Error") => return DgHeard::Error(parsed.description.unwrap_or_default()),
        _ => return DgHeard::Other,
    }
    let transcript = parsed
        .channel
        .and_then(|c| c.alternatives.into_iter().next())
        .map(|alt| alt.transcript.trim().to_string())
        .filter(|t| !t.is_empty());
    DgHeard::Final(DgFinal {
        transcript,
        from_finalize: parsed.from_finalize.unwrap_or(false),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{patience, spawn_mock, text_after, MockIn};

    fn parse_final(text: &str) -> Option<DgFinal> {
        match parse_message(text) {
            DgHeard::Final(f) => Some(f),
            _ => None,
        }
    }

    fn final_json(transcript: &str, from_finalize: bool) -> String {
        format!(
            r#"{{"type":"Results","is_final":true,"from_finalize":{from_finalize},"channel":{{"alternatives":[{{"transcript":"{transcript}"}}]}}}}"#
        )
    }

    /// The v0.7.1 cut-off, as a test. Deepgram (endpointing=25) closes a
    /// segment the moment he pauses, so after release a normal segment
    /// final often lands first and the `from_finalize` final with the
    /// tail of the sentence lands later, here 500 ms after Finalize. The
    /// old end_session returned 30 ms after the FIRST final (or at the
    /// 350 ms timeout), so the tail was never typed.
    #[tokio::test]
    async fn release_waits_for_the_finalize_result_not_the_first_final() {
        let server = spawn_mock(
            |_| vec![],
            |_, msg| match msg {
                MockIn::Text(t) if t.contains("Finalize") => vec![
                    text_after(40, final_json("Can you push the fix", false)),
                    text_after(500, final_json("to GitHub tonight?", true)),
                ],
                _ => vec![],
            },
        )
        .await;
        let dg = Deepgram::new(
            "test-key",
            Config {
                endpoint: server.url.clone(),
                ..Config::default()
            },
        )
        .unwrap();
        let (tx, _rx) = mpsc::channel(8);
        dg.start(tx).await.unwrap();
        while server.connection_count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        dg.begin_session().await;
        for _ in 0..10 {
            dg.send_audio(&[0u8; 800]).await;
        }
        let result = dg.end_session(patience(3000)).await;
        assert_eq!(result.transcript, "Can you push the fix to GitHub tonight?");
        assert!(result.finalize_latency >= Duration::from_millis(480));
    }

    /// As a stand-in it closes when idle, and the next press opens it again
    /// without losing audio.
    #[tokio::test]
    async fn a_stand_in_closes_when_idle() {
        let server = crate::test_support::deepgram().await;
        let dg = Deepgram::new(
            "test-key",
            Config {
                endpoint: server.url.clone(),
                warm_secs: 1,
                ..Config::default()
            },
        )
        .unwrap();
        let (tx, _rx) = mpsc::channel(8);
        dg.start(tx).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert_eq!(server.texts(), [r#"{"type":"CloseStream"}"#]);
        dg.begin_session().await;
        dg.send_audio(&[0u8; 8000]).await;
        let result = dg.end_session(patience(3000)).await;
        assert_eq!(result.transcript, "heard 8000");
        assert_eq!((server.connection_count(), server.most_open()), (2, 1));
    }

    fn text_of(payload: &str) -> Option<String> {
        parse_final(payload).and_then(|f| f.transcript)
    }

    fn results(transcript: &str, is_final: bool) -> String {
        format!(
            r#"{{"type":"Results","is_final":{is_final},"channel":{{"alternatives":[{{"transcript":"{transcript}"}}]}}}}"#
        )
    }

    #[test]
    fn final_results_message_yields_transcript() {
        let payload = results("Hello world.", true);
        assert_eq!(text_of(&payload).as_deref(), Some("Hello world."));
    }

    #[test]
    fn partial_results_returns_none() {
        let payload = results("Hello", false);
        assert!(parse_final(&payload).is_none());
    }

    #[test]
    fn non_results_message_returns_none() {
        let metadata = r#"{"type":"Metadata","request_id":"abc"}"#;
        let speech_started = r#"{"type":"SpeechStarted","timestamp":0.5}"#;
        assert!(parse_final(metadata).is_none());
        assert!(parse_final(speech_started).is_none());
    }

    #[test]
    fn empty_or_whitespace_transcript_has_no_text() {
        assert!(text_of(&results("", true)).is_none());
        assert!(text_of(&results("   ", true)).is_none());
        assert!(text_of(&results("\t\n", true)).is_none());
    }

    #[test]
    fn missing_channel_has_no_text() {
        let payload = r#"{"type":"Results","is_final":true}"#;
        assert!(text_of(payload).is_none());
    }

    #[test]
    fn empty_alternatives_has_no_text() {
        let payload = r#"{"type":"Results","is_final":true,"channel":{"alternatives":[]}}"#;
        assert!(text_of(payload).is_none());
    }

    #[test]
    fn finalize_reply_is_flagged_even_when_empty() {
        assert_eq!(
            parse_final(&final_json("", true)),
            Some(DgFinal {
                transcript: None,
                from_finalize: true
            })
        );
        assert_eq!(
            parse_final(&final_json("Tail.", true)),
            Some(DgFinal {
                transcript: Some("Tail.".into()),
                from_finalize: true
            })
        );
        assert!(!parse_final(&results("Seg.", true)).unwrap().from_finalize);
    }

    #[test]
    fn url_uses_keyterm_never_keywords() {
        let url = build_url(&Config {
            keyterms: vec!["Kubernetes".into(), "PostgreSQL".into()],
            ..Config::default()
        })
        .unwrap();
        assert_eq!(url.host_str(), Some("api.deepgram.com"));
        let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        let terms: Vec<&str> = pairs
            .iter()
            .filter(|(k, _)| k == "keyterm")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(terms, ["Kubernetes", "PostgreSQL"]);
        assert!(pairs.iter().all(|(k, _)| k != "keywords"));
        assert!(pairs.contains(&("model".into(), "nova-3".into())));
        assert!(pairs.contains(&("sample_rate".into(), "16000".into())));
    }

    #[test]
    fn malformed_json_returns_none_quietly() {
        assert!(parse_final("not json").is_none());
        assert!(parse_final("{partial").is_none());
        assert!(parse_final("").is_none());
    }

    #[test]
    fn first_alternative_wins_when_multiple() {
        let payload = r#"{"type":"Results","is_final":true,"channel":{"alternatives":[{"transcript":"first"},{"transcript":"second"}]}}"#;
        assert_eq!(text_of(payload).as_deref(), Some("first"));
    }

    #[test]
    fn transcript_is_trimmed() {
        let payload = results("  spaced out  ", true);
        assert_eq!(text_of(&payload).as_deref(), Some("spaced out"));
    }
}
