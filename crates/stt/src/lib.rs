//! STT backend trait + two streaming implementations:
//! [`assemblyai::AssemblyAi`] (Universal-3.6 Pro Realtime, the default)
//! and [`deepgram::Deepgram`] (Nova-3). [`failover::Failover`] drives them:
//! when the chosen one fails, the press goes to the other.
//!
//! Both implement the async [`Stt`] trait with a press/release-driven
//! session model:
//!
//! ```text
//!   start() ───► connection task + first session open
//!   begin_session()
//!     send_audio(frame) × N            (40 frames/sec × press duration)
//!   end_session(patience) ─► Final transcript (waits for the server's
//!                            reply to its finalize request; `patience`
//!                            is only a safety net)
//!   stop()  (on app shutdown)
//! ```

#![forbid(unsafe_code)]

pub mod assemblyai;
mod connection;
pub mod deepgram;
pub mod failover;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

use std::time::{Duration, Instant};

use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::{mpsc, watch};

/// Events the active backend pushes to the app independently of any
/// individual press (connection loss, recovery, async errors). Per-session
/// finals are returned synchronously by [`Stt::end_session`].
#[derive(Debug, Clone)]
pub enum BackendEvent {
    /// Connection (or local-model load) lost. UI may show error tint.
    SocketLost(String),
    /// Connection re-established after a previous loss.
    SocketBack,
    /// Async error inside the backend that doesn't tear down the
    /// connection (e.g. one bad message, send failure).
    Error(String),
}

/// What [`Stt::end_session`] returns.
#[derive(Debug, Clone)]
pub struct SessionResult {
    /// The final text (may be empty). Always empty unless `end` is
    /// [`PressEnd::Complete`]: half a text is worse than none.
    pub transcript: String,
    pub finalize_latency: Duration,
    pub end: PressEnd,
}

/// How the wait for the text of a press ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressEnd {
    /// The service has finished the press.
    Complete,
    /// It had its time and did not finish: a failure.
    Unanswered,
    /// Nobody needs the text any more. Says nothing about the service.
    GivenUp,
}

/// How long [`Stt::end_session`] waits before giving up.
#[derive(Debug, Clone, Copy)]
pub struct Patience {
    /// For a service that has not reacted to the press at all.
    pub silent: Duration,
    /// For the final text of a press it is working on.
    pub total: Duration,
    /// After this the text is of no use, whatever the service does.
    pub until: Instant,
}

/// Why a service could not turn speech into text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// It reported an error, dropped the connection or cannot be reached.
    NotAnswering,
    KeyRefused,
    NoCredit,
}

impl Fault {
    pub(crate) fn from_http(status: u16) -> Self {
        match status {
            401 | 403 => Fault::KeyRefused,
            402 => Fault::NoCredit,
            _ => Fault::NotAnswering,
        }
    }

    /// Worth trying again without the user changing anything?
    pub fn is_temporary(self) -> bool {
        self == Fault::NotAnswering
    }
}

/// How a service is doing, as seen by its connection.
#[derive(Debug, Clone, Default)]
pub struct Health {
    /// Failed connections and sessions so far.
    pub failures: u64,
    /// What went wrong last; cleared once the service has worked.
    pub fault: Option<Fault>,
    /// No new connection is tried before this. Set by a failure that cost
    /// something, cleared once the service has worked.
    pub retry_at: Option<Instant>,
    /// There is a connection right now.
    pub open: bool,
}

#[derive(Debug, Error)]
pub enum SttError {
    #[error("API key not configured for {0}")]
    MissingKey(&'static str),
    #[error("network error: {0}")]
    Network(String),
    #[error("backend protocol error: {0}")]
    Protocol(String),
    #[error("backend not started")]
    NotStarted,
    #[error("internal: {0}")]
    Internal(String),
}

/// The unified backend interface. Methods MUST be cheap; reconnect /
/// keepalive logic belongs inside the implementation.
#[async_trait]
pub trait Stt: Send + Sync {
    /// Static label for log lines (e.g. `"assemblyai"`).
    fn name(&self) -> &'static str;

    /// Spawn the connection task and open the first session. Called
    /// once at app start.
    async fn start(&self, events: mpsc::Sender<BackendEvent>) -> Result<(), SttError>;

    /// Reset per-session state. Called on F9 press.
    async fn begin_session(&self);

    /// Forward a 25 ms PCM frame. Errors are absorbed (logged via
    /// `BackendEvent::Error`) to keep the audio thread fast.
    async fn send_audio(&self, pcm: &[u8]);

    /// Ask the server to finalize the press and wait for its final text
    /// (never a partial hypothesis, never half of it). `patience` is a
    /// safety net for a reply that never comes.
    /// Called on F9 release. Dropping the future gives the press up.
    async fn end_session(&self, patience: Patience) -> SessionResult;

    /// Failures are published here.
    fn health(&self) -> watch::Receiver<Health>;

    /// Close the connection and wait until it is closed. Called on app
    /// stop and when the other service takes over; `start` opens it again.
    async fn stop(&self);
}

/// Both cloud backends get 16 kHz mono s16le PCM: the audio crate
/// down-mixes and resamples the device's native stream to that.
pub const STT_SAMPLE_RATE: u32 = 16_000;
