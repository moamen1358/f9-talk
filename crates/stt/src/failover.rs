//! The service the user chose, with the other one behind it.
//!
//! - Every press goes to the chosen service. The other one has no
//!   connection at all while the chosen one works.
//! - When the service fails while F9 is held, or up to [`RESCUE_WINDOW`]
//!   after it is let go, the press's audio goes to the other service and
//!   that one's text is used. After that the press is reported as lost.
//! - Only a finished text is typed, and only within [`TYPE_WITHIN`] of the
//!   release. Otherwise nothing is typed and the user is told.
//! - The other service then takes every press for [`REST`]. The next press
//!   after that goes to both: the chosen one gets its chance, and if it
//!   fails again the other one has the text already.
//! - A failure that costs nobody a press (an idle session that ends) is no
//!   outage. A press with sound but no text might be one, so its audio is
//!   kept until the service has had time to fail ([`LATE_FAILURE`]).
//! - Each outage is reported once, with the first press it touches, and
//!   again when words are lost [`TELL_AGAIN`] later.
//!
//! None of this is stored: `config.toml` keeps the user's choice, and a
//! Save in Settings builds a new `Failover` that starts with it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::{BackendEvent, Fault, Health, Patience, PressEnd, SessionResult, Stt, SttError};

/// A text is typed only this long after F9 was let go: later, another
/// window may be open. Of 3,009 texts in the user's log 99.9% came within
/// 2 s. Both services take kept audio at about 1.25 times real time, so a
/// long press that moves late cannot make it.
pub const TYPE_WITHIN: Duration = Duration::from_secs(5);
/// How long after F9 is let go a failure can still move the press to the
/// other service. On 30 December 2026 the errors came 2.0 to 2.1 s after.
pub const RESCUE_WINDOW: Duration = Duration::from_millis(2500);
/// A service that has not reacted at all this long after F9 is let go has
/// failed (when there is another one to ask).
const NO_REACTION: Duration = Duration::from_secs(2);
/// A failure this long after a press without text is blamed for it.
const LATE_FAILURE: Duration = Duration::from_secs(10);
/// In a lasting outage, say again that nothing was typed after this. A
/// little under the "Try again in a minute" of the message.
const TELL_AGAIN: Duration = Duration::from_secs(45);
/// How long the chosen service is left alone after a failure.
pub const REST: Duration = Duration::from_secs(15 * 60);

const CHOSEN: usize = 0;
const OTHER: usize = 1;

/// What became of a press.
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    /// The text to type; may be empty.
    pub text: String,
    /// The service that had the press last.
    pub service: &'static str,
    /// Something the user should be told.
    pub notice: Option<Notice>,
}

/// An outage, or words that were not typed.
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    /// The services that do not work, and why. Empty when the text only
    /// came too late.
    pub failed: Vec<(&'static str, Fault)>,
    /// The service that has taken over.
    pub using: Option<&'static str>,
    /// This press gave text.
    pub typed: bool,
    /// Something that was said has not been typed.
    pub lost: bool,
}

struct Service {
    stt: Arc<dyn Stt>,
    health: watch::Receiver<Health>,
    running: bool,
    /// `Health::failures` when the current press started.
    seen: u64,
    outage: Option<Outage>,
}

struct Outage {
    fault: Fault,
    told: bool,
}

impl Service {
    fn new(stt: Arc<dyn Stt>) -> Self {
        Self {
            health: stt.health(),
            stt,
            running: false,
            seen: 0,
            outage: None,
        }
    }

    /// The failure since the current press started, if any.
    fn failed(&self) -> Option<Fault> {
        let h = self.health.borrow();
        (h.failures > self.seen).then(|| h.fault.unwrap_or(Fault::NotAnswering))
    }

    /// False while it sits out the wait after a failure.
    fn ready(&self) -> bool {
        let retry_at = self.health.borrow().retry_at;
        retry_at.map_or(true, |t| Instant::now() >= t)
    }

    fn note_outage(&mut self, fault: Fault) {
        self.outage.get_or_insert(Outage { fault, told: false });
    }
}

struct Press {
    on: usize,
    audio: Vec<u8>,
    sound: bool,
    /// Loudness of each audio frame.
    levels: Vec<f32>,
    /// When F9 was let go; with the audio of earlier presses, the first
    /// of those releases.
    released_at: Instant,
    /// It has already been handed from one service to the other.
    moved: bool,
    /// The chosen service is on trial: the other one gets the audio too.
    trial: bool,
    lost: bool,
}

impl Press {
    fn new(on: usize) -> Self {
        Self {
            on,
            audio: Vec::new(),
            sound: false,
            levels: Vec::new(),
            released_at: Instant::now(),
            moved: false,
            trial: false,
            lost: false,
        }
    }
}

/// Why there is no text for a press.
enum Miss {
    Failed(Fault),
    /// The service is at work, but the text would come too late.
    TooLate,
}

/// A press with sound that got no text, although nothing had failed yet.
struct Kept {
    audio: Vec<u8>,
    released_at: Instant,
}

impl Kept {
    /// Can it still move to the other service?
    fn is_recent(&self) -> bool {
        self.released_at.elapsed() <= RESCUE_WINDOW
    }
}

pub struct Failover {
    services: Vec<Service>,
    events: Option<mpsc::Sender<BackendEvent>>,
    /// The longest wait for the final text of a press.
    timeout: Duration,
    rest: Duration,
    /// Set while the other service stands in: when to try the chosen one.
    rest_until: Option<Instant>,
    press: Option<Press>,
    /// Belong to the service `kept_on`.
    kept: Vec<Kept>,
    kept_on: usize,
    /// When the user was last told that something was not typed.
    loss_told_at: Option<Instant>,
    tell_again: Duration,
}

impl Failover {
    /// `timeout` is the longest wait for the final text of a press.
    pub fn new(chosen: Arc<dyn Stt>, other: Option<Arc<dyn Stt>>, timeout: Duration) -> Self {
        Self {
            services: std::iter::once(chosen)
                .chain(other)
                .map(Service::new)
                .collect(),
            events: None,
            timeout,
            rest: REST,
            rest_until: None,
            press: None,
            kept: Vec::new(),
            kept_on: CHOSEN,
            loss_told_at: None,
            tell_again: TELL_AGAIN,
        }
    }

    /// Open the chosen service's connection.
    pub async fn start(&mut self, events: mpsc::Sender<BackendEvent>) -> Result<(), SttError> {
        self.services[CHOSEN].stt.start(events.clone()).await?;
        self.services[CHOSEN].running = true;
        self.events = Some(events);
        Ok(())
    }

    /// F9 went down.
    pub async fn press(&mut self) {
        let now = Instant::now();
        let mut press = match self.rest_until {
            Some(until) if now < until => Press::new(OTHER),
            Some(_) => {
                info!(
                    "trying {} again (with {} alongside)",
                    self.name(CHOSEN),
                    self.name(OTHER)
                );
                Press {
                    trial: true,
                    ..Press::new(CHOSEN)
                }
            }
            None => Press::new(CHOSEN),
        };
        if !press.trial && self.services.len() > 1 {
            let (on, to) = (press.on, 1 - press.on);
            if !self.services[on].ready() && self.services[to].ready() {
                let fault = self.services[on].health.borrow().fault;
                self.switch(&mut press, fault.unwrap_or(Fault::NotAnswering));
            }
        }
        if press.on != self.kept_on || press.trial {
            self.kept.clear();
        }
        self.open(press.on).await;
        if press.trial {
            self.open(OTHER).await;
        }
        self.press = Some(press);
    }

    /// A microphone frame, while F9 is held. Returns what became of the
    /// press before this one, when the service turns out to have failed it.
    pub async fn audio(&mut self, pcm: &[u8]) -> Option<Outcome> {
        let mut press = self.press.take()?;
        press.audio.extend_from_slice(pcm);
        press.levels.push(level(pcm));
        self.services[press.on].stt.send_audio(pcm).await;
        if press.trial {
            self.services[OTHER].stt.send_audio(pcm).await;
        }
        let mut before = None;
        if let Some(fault) = self.services[press.on].failed() {
            let can_move = self.services.len() > 1 && !press.moved;
            if can_move && self.kept.iter().any(Kept::is_recent) {
                // It is on its own clock, so it does not wait for F9.
                before = self.late().await;
            }
            self.hand_over(&mut press, fault).await;
        }
        self.press = Some(press);
        before
    }

    /// F9 was let go at `released_at`: wait for the text.
    pub async fn release(&mut self, released_at: Instant) -> Outcome {
        let Some(mut press) = self.press.take() else {
            return Outcome::default();
        };
        press.sound |= has_sound(&press.levels);
        press.released_at = released_at;
        if press.trial {
            self.finish_trial(press).await
        } else {
            self.finish(press).await
        }
    }

    /// The last press had sound but no text, and its service still has
    /// time to fail.
    pub fn undecided(&self) -> bool {
        !self.kept.is_empty()
    }

    /// Resolves when [`Failover::late`] has something to do.
    pub async fn wait_late(&self) {
        let (None, Some(last)) = (&self.press, self.kept.last()) else {
            return std::future::pending().await;
        };
        let service = &self.services[self.kept_on];
        let mut health = service.health.clone();
        let expiry = last.released_at + LATE_FAILURE;
        tokio::select! {
            _ = health.wait_for(|h| h.failures > service.seen) => {}
            _ = tokio::time::sleep_until(expiry.into()) => {}
        }
    }

    /// The service failed after a press that had got no text: rescue the
    /// press when it is recent enough, else report it as lost.
    pub async fn late(&mut self) -> Option<Outcome> {
        if self.press.is_some() || self.kept.is_empty() {
            return None;
        }
        let Some(fault) = self.services[self.kept_on].failed() else {
            self.kept.retain(|k| k.released_at.elapsed() < LATE_FAILURE);
            return None;
        };
        let mut press = Press {
            sound: true,
            released_at: self.kept.last()?.released_at,
            ..Press::new(self.kept_on)
        };
        let moved = self.hand_over(&mut press, fault).await;
        if moved && !press.audio.is_empty() {
            return Some(self.finish(press).await);
        }
        Some(self.outcome(&press, String::new()))
    }

    /// Close every connection and wait until they are closed.
    pub async fn stop(&mut self) {
        let running = self.services.iter_mut().filter(|s| s.running);
        futures_util::future::join_all(running.map(|s| {
            s.running = false;
            s.stt.stop()
        }))
        .await;
    }

    fn name(&self, i: usize) -> &'static str {
        self.services[i].stt.name()
    }

    /// Get service `i` ready for a new press.
    async fn open(&mut self, i: usize) {
        let service = &mut self.services[i];
        if !service.running {
            let Some(events) = self.events.clone() else {
                return;
            };
            match service.stt.start(events).await {
                Ok(()) => service.running = true,
                Err(e) => warn!("could not start {}: {e}", service.stt.name()),
            }
        }
        service.seen = service.health.borrow().failures;
        service.stt.begin_session().await;
    }

    /// Close service `i` without waiting for it.
    fn close(&mut self, i: usize) {
        let service = &mut self.services[i];
        if std::mem::take(&mut service.running) {
            // One poll hands the stop to the connection task, which says
            // goodbye to the server on its own time.
            let _ = service.stt.stop().now_or_never();
        }
    }

    /// Point the press, and the ones after it, at the other service.
    fn switch(&mut self, press: &mut Press, fault: Fault) {
        let (from, to) = (press.on, 1 - press.on);
        warn!(
            "{} failed ({fault:?}); using {}",
            self.name(from),
            self.name(to)
        );
        self.services[from].note_outage(fault);
        self.close(from);
        self.rest_until = (from == CHOSEN).then(|| Instant::now() + self.rest);
        press.on = to;
        press.moved = true;
    }

    /// The press's service failed: give its audio, and that of recent
    /// presses the service left without an answer, to the other one.
    /// False when there is no other one (left) to try.
    async fn hand_over(&mut self, press: &mut Press, fault: Fault) -> bool {
        let kept = std::mem::take(&mut self.kept);
        if press.moved || self.services.len() == 1 {
            // The connection itself tries again while F9 is held.
            let service = &mut self.services[press.on];
            service.note_outage(fault);
            if fault.is_temporary() {
                service.seen = service.health.borrow().failures;
            }
            self.rest_until = None;
            press.lost |= !kept.is_empty();
            press.sound |= press.lost;
            return false;
        }
        self.switch(press, fault);
        let mut earlier = Vec::new();
        for k in kept {
            if k.is_recent() {
                press.released_at = press.released_at.min(k.released_at);
                earlier.extend(k.audio);
            } else {
                press.lost = true;
            }
        }
        if !earlier.is_empty() {
            press.sound = true;
            press.audio.splice(0..0, earlier);
        }
        // On trial the other service has had the audio all along.
        if !std::mem::take(&mut press.trial) && !press.audio.is_empty() {
            self.open(press.on).await;
            self.services[press.on].stt.send_audio(&press.audio).await;
        }
        true
    }

    /// Get the text of a press that has ended, from the other service if
    /// need be.
    async fn finish(&mut self, mut press: Press) -> Outcome {
        let text = loop {
            match self.answer(&press).await {
                Ok(text) => {
                    if text.is_empty() && press.sound && !press.moved {
                        self.kept_on = press.on;
                        self.kept.push(Kept {
                            audio: std::mem::take(&mut press.audio),
                            released_at: press.released_at,
                        });
                    } else if !text.is_empty() {
                        self.kept.clear();
                        self.works(press.on);
                    }
                    break text;
                }
                Err(Miss::TooLate) => {
                    press.lost = true;
                    break String::new();
                }
                Err(Miss::Failed(fault)) => {
                    if press.released_at.elapsed() > RESCUE_WINDOW {
                        press.audio.clear();
                    }
                    if !self.hand_over(&mut press, fault).await || press.audio.is_empty() {
                        press.lost = true;
                        break String::new();
                    }
                }
            }
        };
        self.outcome(&press, text)
    }

    /// The end of a press that both services heard.
    async fn finish_trial(&mut self, mut press: Press) -> Outcome {
        let other = self.services[OTHER].stt.clone();
        let patience = Patience {
            silent: self.timeout,
            total: self.timeout,
            until: press.released_at + TYPE_WITHIN,
        };
        let other = tokio::spawn(async move { other.end_session(patience).await });
        let chosen = self.answer(&press).await;
        if let Ok(text) = &chosen {
            if !text.is_empty() {
                info!("{} works again", self.name(CHOSEN));
                // Wait until it has let go of the connection: its goodbye
                // must not reach the next one.
                other.abort();
                let _ = other.await;
                self.works(CHOSEN);
                return self.outcome(&press, text.clone());
            }
        }
        // No text from the chosen one: what the other one heard counts.
        let (text, end) = match other.await {
            Ok(r) => (r.transcript, r.end),
            Err(_) => (String::new(), PressEnd::Unanswered),
        };
        let heard = !text.is_empty();
        let missed = chosen.is_err();
        match chosen {
            Err(Miss::Failed(fault)) => self.switch(&mut press, fault),
            Ok(_) if heard => self.switch(&mut press, Fault::NotAnswering),
            // Nothing was said, or there was no time: still on trial.
            _ => {
                self.close(CHOSEN);
                press.on = OTHER;
            }
        }
        if heard {
            self.works(OTHER);
        } else if missed && end != PressEnd::Complete {
            press.lost = true;
            if end == PressEnd::Unanswered {
                self.services[OTHER].note_outage(Fault::NotAnswering);
                self.rest_until = None;
            }
        }
        self.outcome(&press, text)
    }

    /// Wait for the text of the press from the service it is on.
    async fn answer(&self, press: &Press) -> Result<String, Miss> {
        let service = &self.services[press.on];
        let can_move = self.services.len() > 1 && !press.moved;
        let started = Instant::now();
        let patience = Patience {
            // A service that has just been given the audio of the whole
            // press may need all the time there is.
            silent: match (can_move, press.moved) {
                (true, _) => NO_REACTION,
                (false, true) => TYPE_WITHIN,
                (false, false) => self.timeout,
            },
            total: match (press.trial, press.moved) {
                // The other service has the text by then.
                (true, _) => NO_REACTION,
                (false, true) => TYPE_WITHIN,
                (false, false) => self.timeout,
            },
            until: press.released_at + TYPE_WITHIN,
        };
        let failure = async {
            let mut health = service.health.clone();
            let mut later = service.health.clone();
            if can_move {
                let _ = health.wait_for(|h| h.failures > service.seen).await;
            } else {
                // Nobody else to ask: leave the connection the time for
                // one more try, unless trying again is pointless.
                tokio::select! {
                    _ = health.wait_for(|h| {
                        h.failures > service.seen && h.fault.is_some_and(|f| !f.is_temporary())
                    }) => {}
                    _ = async {
                        tokio::time::sleep_until((started + NO_REACTION).into()).await;
                        let _ = later.wait_for(|h| !h.open && h.retry_at.is_some()).await;
                    } => {}
                }
            }
        };
        let end = tokio::select! {
            biased;
            r = service.stt.end_session(patience) => {
                let SessionResult { transcript, end, .. } = r;
                if end == PressEnd::Complete {
                    return Ok(transcript);
                }
                end
            }
            _ = failure => PressEnd::Unanswered,
        };
        let health = service.health.borrow();
        let unreachable = !health.open && started.elapsed() >= NO_REACTION;
        if end == PressEnd::GivenUp && !unreachable {
            return Err(Miss::TooLate);
        }
        Err(Miss::Failed(health.fault.unwrap_or(Fault::NotAnswering)))
    }

    /// Service `i` gave text: its outage is over.
    fn works(&mut self, i: usize) {
        self.services[i].outage = None;
        if i == CHOSEN {
            self.rest_until = None;
            if self.services.len() > 1 {
                self.close(OTHER);
            }
        }
    }

    /// The last look at a text before it is typed.
    fn outcome(&mut self, press: &Press, mut text: String) -> Outcome {
        let service = self.name(press.on);
        let mut lost = press.lost;
        if !text.is_empty() && press.released_at.elapsed() > TYPE_WITHIN {
            warn!("the text came too late to be typed");
            text.clear();
            lost = true;
        }
        let typed = !text.is_empty();
        let up = self.services[press.on].outage.is_none();

        // A press without sound has nothing to miss: the first one with
        // sound brings the news.
        let news = |s: &Service| s.outage.as_ref().is_some_and(|o| !o.told);
        let outage_is_news = (press.sound || typed) && self.services.iter().any(news);
        let loss_is_news = lost
            && press.sound
            && self.loss_told_at.map_or(true, |at| {
                // In an outage the user knows; otherwise the last message
                // covers the presses made before it.
                at.elapsed() > self.tell_again || (up && press.released_at > at)
            });
        let notice = (outage_is_news || loss_is_news).then(|| {
            let mut failed = Vec::new();
            for s in &mut self.services {
                if let Some(o) = &mut s.outage {
                    o.told = true;
                    failed.push((s.stt.name(), o.fault));
                }
            }
            Notice {
                using: (up && !failed.is_empty()).then_some(service),
                failed,
                typed,
                lost: lost || !typed,
            }
        });
        if notice.as_ref().is_some_and(|n| n.lost) {
            self.loss_told_at = Some(Instant::now());
        }
        Outcome {
            text,
            service,
            notice,
        }
    }
}

/// Loudness (RMS, 0 to 1) of s16le samples.
fn level(pcm: &[u8]) -> f32 {
    let samples = pcm
        .chunks_exact(2)
        .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0);
    let n = samples.len().max(1) as f32;
    (samples.map(|s| s * s).sum::<f32>() / n).sqrt()
}

/// Did somebody speak, going by the loudness of 25 ms frames? Speech rises
/// well above the quietest moments of the press; the hum of a room or a
/// fan does not, and neither does a tap on the key.
fn has_sound(levels: &[f32]) -> bool {
    const LOUD: f32 = 0.01;
    const ABOVE_QUIET: f32 = 2.5;
    const FRAMES: usize = 5;
    let mut sorted = levels.to_vec();
    sorted.sort_by(f32::total_cmp);
    let quiet = sorted.get(sorted.len() / 10).copied().unwrap_or(0.0);
    let bar = LOUD.max(quiet * ABOVE_QUIET);
    levels.iter().filter(|l| **l >= bar).count() >= FRAMES
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::test_support::{
        aai_final, assemblyai, close_after, deepgram, dg_final, fail_after, hanging_server,
        refusing_server, spawn_mock, text_after, voice, Ctx, MockIn, MockServer, Reply, AAI_BEGIN,
        AAI_CANCELLED, AAI_TOO_MANY,
    };

    const TIMEOUT: Duration = Duration::from_secs(4);

    fn aai(server: &MockServer) -> Arc<dyn Stt> {
        aai_at(&server.url)
    }

    fn aai_at(url: &str) -> Arc<dyn Stt> {
        let cfg = crate::assemblyai::Config {
            endpoint: url.into(),
            ..Default::default()
        };
        Arc::new(crate::assemblyai::AssemblyAi::new("aai-key", cfg).unwrap())
    }

    fn dg(server: &MockServer) -> Arc<dyn Stt> {
        dg_at(&server.url)
    }

    fn dg_at(url: &str) -> Arc<dyn Stt> {
        let cfg = crate::deepgram::Config {
            endpoint: url.into(),
            ..Default::default()
        };
        Arc::new(crate::deepgram::Deepgram::new("dg-key", cfg).unwrap())
    }

    async fn started(chosen: Arc<dyn Stt>, other: Option<Arc<dyn Stt>>) -> Failover {
        let mut f = Failover::new(chosen, other, TIMEOUT);
        let (tx, mut rx) = mpsc::channel(64);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        f.start(tx).await.unwrap();
        f
    }

    /// Hold F9 for `ms` and speak all the while.
    async fn hold(f: &mut Failover, ms: u64) {
        hold_with(f, voice(ms)).await;
    }

    async fn hold_with(f: &mut Failover, pcm: Vec<u8>) {
        f.press().await;
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        for frame in pcm.chunks(800) {
            tick.tick().await;
            assert_eq!(f.audio(frame).await, None);
        }
    }

    async fn dictate(f: &mut Failover, ms: u64) -> Outcome {
        hold(f, ms).await;
        f.release(Instant::now()).await
    }

    /// What the session loop does between presses: whatever comes late.
    async fn idle(f: &mut Failover, ms: u64) -> Option<Outcome> {
        let end = Instant::now() + Duration::from_millis(ms);
        while tokio::time::timeout_at(end.into(), f.wait_late())
            .await
            .is_ok()
        {
            if let Some(o) = f.late().await {
                return Some(o);
            }
        }
        None
    }

    /// A service that begins each session, takes the audio, says nothing
    /// and cancels the session `ms` later.
    async fn cancelling(ms: u64) -> MockServer {
        spawn_mock(
            move |_| {
                let mut replies = vec![text_after(5, AAI_BEGIN)];
                replies.extend(fail_after(ms, AAI_CANCELLED, 3005));
                replies
            },
            |_, _| vec![],
        )
        .await
    }

    fn moved(from: &'static str, to: &'static str) -> Notice {
        Notice {
            failed: vec![(from, Fault::NotAnswering)],
            using: Some(to),
            typed: true,
            lost: false,
        }
    }

    /// 30 December 2026: a press of 4 seconds, cancelled 5 seconds after
    /// its session began, then "Too many concurrent sessions" for every
    /// new one. The words are typed by the other service, the user is told
    /// once, and the failing service is left alone.
    #[tokio::test]
    async fn the_outage_of_30_december_costs_no_words() {
        // Session 0 was opened at the start of the app and never got any
        // sound; the press comes after that one was cancelled.
        let failing = spawn_mock(
            |connection| match connection {
                0 | 1 => {
                    let mut replies = vec![text_after(5, AAI_BEGIN)];
                    let ms = if connection == 0 { 300 } else { 5000 };
                    replies.extend(fail_after(ms, AAI_CANCELLED, 3005));
                    replies
                }
                _ => fail_after(15, AAI_TOO_MANY, 1008),
            },
            |_, _| vec![],
        )
        .await;
        let healthy = deepgram().await;
        let mut f = started(aai(&failing), Some(dg(&healthy))).await;

        // The idle session is cancelled: no outage, no reconnect.
        assert_eq!(idle(&mut f, 900).await, None);
        assert_eq!(failing.connection_count(), 1);
        assert_eq!(healthy.connection_count(), 0);

        // The press gets no text; its failure comes a second later.
        let first = dictate(&mut f, 4000).await;
        assert_eq!(first.text, "");
        assert_eq!(first.notice, None);
        let rescued = idle(&mut f, 3000).await.expect("the failure was missed");
        assert_eq!(rescued.text, "heard 128000"); // 4 s of audio, once
        assert_eq!(rescued.notice, Some(moved("assemblyai", "deepgram")));
        assert_eq!(idle(&mut f, 300).await, None);

        // The next presses go to the other service at once, quietly.
        for _ in 0..3 {
            let next = dictate(&mut f, 500).await;
            assert_eq!(next.text, "heard 16000");
            assert_eq!((next.service, next.notice), ("deepgram", None));
        }
        assert_eq!(failing.connection_count(), 2);
        assert_eq!(healthy.connection_count(), 1);
    }

    #[tokio::test]
    async fn a_failure_while_f9_is_held_moves_the_press() {
        let failing = cancelling(600).await;
        let healthy = deepgram().await;
        let mut f = started(aai(&failing), Some(dg(&healthy))).await;
        let o = dictate(&mut f, 1500).await;
        assert_eq!(o.text, "heard 48000");
        assert_eq!(o.notice, Some(moved("assemblyai", "deepgram")));
        assert_eq!(failing.connection_count(), 1);
        // The failing session was closed the way the service asks for.
        assert!(failing.texts().iter().any(|t| t.contains("Terminate")));
    }

    #[tokio::test]
    async fn a_failure_long_after_the_press_types_nothing() {
        let failing = cancelling(4200).await;
        let healthy = deepgram().await;
        let mut f = started(aai(&failing), Some(dg(&healthy))).await;
        assert_eq!(dictate(&mut f, 1000).await.text, "");
        let late = idle(&mut f, 4000).await.expect("the failure was missed");
        assert_eq!(late.text, "");
        let notice = late.notice.unwrap();
        assert_eq!(notice.using, Some("deepgram"));
        assert!(notice.lost && !notice.typed);
        // Nothing was sent anywhere; the next press goes to the other one.
        assert_eq!(healthy.connection_count(), 0);
        let next = dictate(&mut f, 500).await;
        assert_eq!((next.text.as_str(), next.notice), ("heard 16000", None));
    }

    /// The service was writing (a partial had come), then failed 3 s after
    /// F9 was let go: by now another window may be open.
    #[tokio::test]
    async fn a_half_finished_text_is_not_typed_late() {
        let failing = spawn_mock(
            |_| vec![text_after(5, AAI_BEGIN)],
            |_, msg| match msg {
                MockIn::Text(t) if t.contains("ForceEndpoint") => {
                    let partial = r#"{"type":"Turn","turn_order":0,"end_of_turn":false,"transcript":"half a"}"#;
                    let mut replies = vec![text_after(50, partial)];
                    replies.extend(fail_after(3000, AAI_CANCELLED, 3005));
                    replies
                }
                _ => vec![],
            },
        )
        .await;
        let healthy = deepgram().await;
        let mut f = started(aai(&failing), Some(dg(&healthy))).await;
        let o = dictate(&mut f, 500).await;
        assert_eq!(o.text, "");
        assert!(o.notice.unwrap().lost);
        assert_eq!(healthy.connection_count(), 0);
        assert_eq!(dictate(&mut f, 300).await.text, "heard 9600");
    }

    #[tokio::test]
    async fn a_press_before_the_failure_is_typed_first_and_once() {
        let failing = cancelling(1900).await;
        let healthy = deepgram().await;
        let mut f = started(aai(&failing), Some(dg(&healthy))).await;
        // Released at 0.5 s, no text at 1.2 s, F9 down again at once; the
        // failure lands in the second press, 1.4 s after the first.
        assert_eq!(dictate(&mut f, 500).await.text, "");
        f.press().await;
        let mut first = None;
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        for frame in voice(1200).chunks(800) {
            tick.tick().await;
            first = first.or(f.audio(frame).await);
        }
        let first = first.expect("the first press was not rescued");
        assert_eq!(first.text, "heard 16000");
        assert_eq!(first.notice, Some(moved("assemblyai", "deepgram")));
        let second = f.release(Instant::now()).await;
        assert_eq!((second.text.as_str(), second.notice), ("heard 38400", None));
    }

    /// Works through the audio of a press at 1.25 times real time, as both
    /// services document, and sends what it has on the way.
    async fn throttled_deepgram() -> MockServer {
        spawn_mock(
            |_| vec![],
            |ctx: &Ctx, msg: &MockIn| match msg {
                MockIn::Text(t) if t.contains("Finalize") => {
                    let ms = (ctx.audio_bytes / 40) as u64;
                    let piece = dg_final("half")
                        .replace("\"from_finalize\":true", "\"from_finalize\":false");
                    let mut replies: Vec<Reply> = (1..ms / 500)
                        .map(|i| text_after(i * 500, piece.clone()))
                        .collect();
                    replies.push(text_after(ms, dg_final("the end")));
                    replies
                }
                _ => vec![],
            },
        )
        .await
    }

    fn not_typed(failed: &[&'static str], using: Option<&'static str>) -> Notice {
        Notice {
            failed: failed.iter().map(|s| (*s, Fault::NotAnswering)).collect(),
            using,
            typed: false,
            lost: true,
        }
    }

    /// Eight seconds, handed over at the release: Deepgram would need 6.4.
    #[tokio::test]
    async fn a_press_the_other_service_cannot_finish_in_time_is_not_typed() {
        let failing = cancelling(7900).await;
        let slow = throttled_deepgram().await;
        let mut f = started(aai(&failing), Some(dg(&slow))).await;
        hold(&mut f, 8000).await;
        let released = Instant::now();
        let o = f.release(released).await;
        assert_eq!(o.text, "");
        assert_eq!(o.notice, Some(not_typed(&["assemblyai"], Some("deepgram"))));
        assert!(released.elapsed() < Duration::from_millis(5200));
        // Deepgram is fine: the next press stays there, and nothing of the
        // old one turns up in it.
        let next = dictate(&mut f, 1000).await;
        assert_eq!((next.text.as_str(), next.service), ("the end", "deepgram"));
        assert_eq!(next.notice, None);
        assert_eq!((slow.connection_count(), slow.most_open()), (2, 1));
        assert_eq!(failing.connection_count(), 1);
    }

    /// A failure 2.4 s after the release, then a slow second service.
    #[tokio::test]
    async fn nothing_is_typed_after_the_limit() {
        let failing = cancelling(2900).await;
        let slow = spawn_mock(
            |_| vec![],
            |_, msg: &MockIn| match msg {
                MockIn::Text(t) if t.contains("Finalize") => {
                    vec![text_after(3700, dg_final("too late"))]
                }
                _ => vec![],
            },
        )
        .await;
        let mut f = started(aai(&failing), Some(dg(&slow))).await;
        assert_eq!(dictate(&mut f, 500).await.text, "");
        let o = idle(&mut f, 5000).await.expect("the failure was missed");
        assert_eq!(o.text, "");
        assert_eq!(o.notice, Some(not_typed(&["assemblyai"], Some("deepgram"))));
    }

    /// The chosen service writes along but does not finish.
    #[tokio::test]
    async fn an_unfinished_text_of_a_slow_service_is_not_typed() {
        let slow = || async {
            spawn_mock(
                |_| vec![text_after(5, AAI_BEGIN)],
                |ctx: &Ctx, msg: &MockIn| match msg {
                    MockIn::Audio(_) if ctx.audio_bytes == 1600 => vec![text_after(
                        5,
                        r#"{"type":"Turn","turn_order":0,"end_of_turn":false,"transcript":"half a"}"#,
                    )],
                    _ => vec![],
                },
            )
            .await
        };
        let healthy = deepgram().await;
        let (one, two) = (slow().await, slow().await);
        let mut alone = started(aai(&one), None).await;
        let mut backed = started(aai(&two), Some(dg(&healthy))).await;
        let (a, b) = tokio::join!(dictate(&mut alone, 500), dictate(&mut backed, 500));
        assert_eq!((a.text.as_str(), b.text.as_str()), ("", ""));
        assert_eq!(a.notice, Some(not_typed(&["assemblyai"], None)));
        assert_eq!(b.notice, Some(not_typed(&["assemblyai"], Some("deepgram"))));
        assert_eq!(healthy.connection_count(), 0);
    }

    /// A press that waited too long behind others: its text is not used,
    /// the service is not blamed, and the next press starts clean.
    #[tokio::test]
    async fn a_press_that_waited_too_long_is_told_and_not_typed() {
        let chosen = assemblyai().await;
        let other = deepgram().await;
        let mut f = started(aai(&chosen), Some(dg(&other))).await;
        for age in [4950, 9000] {
            hold(&mut f, 300).await;
            let old = f.release(Instant::now() - Duration::from_millis(age)).await;
            assert_eq!(old.text, "");
            // Both were released before the first message.
            let told = (age == 4950).then(|| not_typed(&[], None));
            assert_eq!(old.notice, told);
        }
        let next = dictate(&mut f, 500).await;
        assert_eq!((next.text.as_str(), next.notice), ("heard 16000", None));
        assert_eq!(other.connection_count(), 0);
        assert_eq!(chosen.most_open(), 1);
    }

    #[tokio::test]
    async fn a_lasting_outage_is_told_again_after_a_while() {
        let nowhere = "ws://127.0.0.1:1/";
        let mut f = started(aai_at(nowhere), Some(dg_at(nowhere))).await;
        f.tell_again = Duration::from_millis(3500);
        let down = Some(not_typed(&["assemblyai", "deepgram"], None));
        assert_eq!(dictate(&mut f, 300).await.notice, down);
        assert_eq!(dictate(&mut f, 300).await.notice, None);
        assert_eq!(dictate(&mut f, 300).await.notice, down);
    }

    /// One key: the session breaks in the press, the next one hears no
    /// words in it.
    #[tokio::test]
    async fn with_one_key_it_always_says_that_nothing_was_typed() {
        let server = spawn_mock(
            |connection| {
                let mut replies = vec![text_after(5, AAI_BEGIN)];
                if connection == 0 {
                    replies.extend(fail_after(300, AAI_CANCELLED, 3005));
                }
                replies
            },
            |_, _| vec![],
        )
        .await;
        let mut f = started(aai(&server), None).await;
        let o = dictate(&mut f, 1500).await;
        assert_eq!((o.text.as_str(), server.connection_count()), ("", 2));
        assert_eq!(o.notice, Some(not_typed(&["assemblyai"], None)));
    }

    /// One key: an idle session was cancelled, then he coughs.
    #[tokio::test]
    async fn an_old_failure_is_not_taken_for_a_new_one() {
        let server = spawn_mock(
            |connection| {
                let mut replies = vec![text_after(5, AAI_BEGIN)];
                if connection == 0 {
                    replies.extend(fail_after(100, AAI_CANCELLED, 3005));
                }
                replies
            },
            |ctx: &Ctx, msg: &MockIn| match msg {
                MockIn::Audio(_) if ctx.audio_bytes == 1600 => {
                    vec![text_after(100, r#"{"type":"SpeechStarted"}"#)]
                }
                _ => vec![],
            },
        )
        .await;
        let mut f = started(aai(&server), None).await;
        assert_eq!(idle(&mut f, 400).await, None);
        let o = dictate(&mut f, 500).await;
        assert_eq!((o.text.as_str(), o.notice), ("", None));
        assert_eq!(server.connection_count(), 2);
    }

    #[tokio::test]
    async fn a_healthy_service_leaves_the_other_one_alone() {
        let chosen = assemblyai().await;
        let other = deepgram().await;
        let mut f = started(aai(&chosen), Some(dg(&other))).await;
        for _ in 0..2 {
            let o = dictate(&mut f, 500).await;
            assert_eq!((o.text.as_str(), o.notice), ("heard 16000", None));
        }
        // A noise without words stays quiet too.
        let silent = spawn_mock(|_| vec![text_after(5, AAI_BEGIN)], |_, _| vec![]).await;
        let mut g = started(aai(&silent), Some(dg(&other))).await;
        assert_eq!(dictate(&mut g, 500).await.notice, None);
        assert_eq!(idle(&mut g, 1000).await, None);
        assert_eq!(chosen.connection_count(), 1);
        assert_eq!(other.connection_count(), 0);
    }

    #[tokio::test]
    async fn the_chosen_service_gets_another_chance_after_the_rest() {
        // Fails twice, then works. It says nothing about the second press
        // until long after F9 is let go.
        let chosen = spawn_mock(
            |connection| {
                let mut replies = vec![text_after(5, AAI_BEGIN)];
                match connection {
                    0 => replies.extend(fail_after(200, AAI_CANCELLED, 3005)),
                    1 => replies.extend(fail_after(9000, AAI_CANCELLED, 3005)),
                    _ => {}
                }
                replies
            },
            |ctx: &Ctx, msg: &MockIn| match msg {
                MockIn::Text(t) if ctx.connection > 1 && t.contains("ForceEndpoint") => {
                    aai_final(ctx)
                }
                _ => vec![],
            },
        )
        .await;
        let other = deepgram().await;
        let mut f = started(aai(&chosen), Some(dg(&other))).await;
        f.rest = Duration::from_millis(1200);
        assert_eq!(dictate(&mut f, 500).await.service, "deepgram");

        // Still resting: the chosen one is not touched.
        assert_eq!(dictate(&mut f, 300).await.service, "deepgram");
        assert_eq!(chosen.connection_count(), 1);

        // Its first trial fails without a word: nothing lost, nothing
        // typed twice, nothing told again.
        tokio::time::sleep(Duration::from_millis(900)).await;
        let trial = dictate(&mut f, 500).await;
        assert_eq!(trial.text, "heard 16000");
        assert_eq!((trial.service, trial.notice), ("deepgram", None));
        assert_eq!(chosen.connection_count(), 2);
        assert_eq!(dictate(&mut f, 300).await.service, "deepgram");
        assert_eq!(chosen.connection_count(), 2);

        // The second one works: back to the user's choice.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let back = dictate(&mut f, 500).await;
        assert_eq!(
            (back.text.as_str(), back.service),
            ("heard 16000", "assemblyai")
        );
        assert_eq!(back.notice, None);
        let stays = dictate(&mut f, 300).await;
        assert_eq!(stays.service, "assemblyai");
        assert!(other.texts().iter().any(|t| t.contains("CloseStream")));
        assert_eq!(chosen.connection_count(), 3);
        assert_eq!(chosen.most_open(), 1);
    }

    /// The chosen service passes its trial and fails again at once: the
    /// other one, just let go, takes the next press in full.
    #[tokio::test]
    async fn the_end_of_a_trial_leaves_the_next_press_alone() {
        let chosen = assemblyai().await;
        // Slow, so it is still at work when the trial is over.
        let other = spawn_mock(
            |_| vec![],
            |ctx: &Ctx, msg: &MockIn| match msg {
                MockIn::Text(t) if t.contains("Finalize") => {
                    vec![text_after(
                        600,
                        dg_final(&format!("heard {}", ctx.audio_bytes)),
                    )]
                }
                _ => vec![],
            },
        )
        .await;
        let mut f = started(aai(&chosen), Some(dg(&other))).await;
        f.rest_until = Some(Instant::now());
        assert_eq!(dictate(&mut f, 300).await.service, "assemblyai");
        f.rest_until = Some(Instant::now() + REST);
        let next = dictate(&mut f, 500).await;
        assert_eq!(
            (next.text.as_str(), next.service),
            ("heard 16000", "deepgram")
        );
    }

    #[tokio::test]
    async fn it_works_the_other_way_round_too() {
        // Deepgram is chosen and drops the connection mid-press.
        let failing = spawn_mock(
            |_| vec![],
            |ctx: &Ctx, _: &MockIn| -> Vec<Reply> {
                if ctx.audio_bytes == 16_000 {
                    vec![close_after(0)]
                } else {
                    vec![]
                }
            },
        )
        .await;
        let healthy = assemblyai().await;
        let mut f = started(dg(&failing), Some(aai(&healthy))).await;
        let o = dictate(&mut f, 1000).await;
        assert_eq!(o.text, "heard 32000");
        assert_eq!(o.notice, Some(moved("deepgram", "assemblyai")));

        // Deepgram always answers a Finalize, so no answer is a failure.
        let mute = spawn_mock(|_| vec![], |_, _| vec![]).await;
        let mut f = started(dg(&mute), Some(aai(&healthy))).await;
        let o = dictate(&mut f, 500).await;
        assert_eq!(o.text, "heard 16000");
        assert_eq!(o.notice, Some(moved("deepgram", "assemblyai")));
    }

    #[tokio::test]
    async fn with_one_key_the_user_is_told_once_for_each_outage() {
        let down = Arc::new(AtomicBool::new(true));
        let down_c = down.clone();
        let server = spawn_mock(
            move |_| match down_c.load(Ordering::SeqCst) {
                true => fail_after(15, AAI_TOO_MANY, 1008),
                false => vec![text_after(5, AAI_BEGIN)],
            },
            |ctx: &Ctx, msg: &MockIn| match msg {
                // The second outage begins in a press of a second.
                MockIn::Audio(_) if ctx.audio_bytes == 32_000 => fail_after(0, AAI_CANCELLED, 3005),
                MockIn::Text(t) if t.contains("ForceEndpoint") => aai_final(ctx),
                _ => vec![],
            },
        )
        .await;
        let mut f = started(aai(&server), None).await;
        let news = Notice {
            failed: vec![("assemblyai", Fault::NotAnswering)],
            using: None,
            typed: false,
            lost: true,
        };
        hold(&mut f, 300).await;
        let released = Instant::now();
        let first = f.release(released).await;
        assert!(released.elapsed() < Duration::from_millis(2300));
        assert_eq!(
            (first.text.as_str(), first.notice),
            ("", Some(news.clone()))
        );
        // Told once, and pressing again and again connects no more often.
        let before = server.connection_count();
        for _ in 0..2 {
            let o = dictate(&mut f, 300).await;
            assert_eq!((o.text.as_str(), o.notice), ("", None));
        }
        let tries = server.connection_count() - before;
        assert!(tries <= 2, "{tries} connections in 5 s");

        // It works again: quietly.
        down.store(false, Ordering::SeqCst);
        let mut o = dictate(&mut f, 300).await;
        while o.text.is_empty() {
            assert_eq!(o.notice, None, "told twice");
            o = dictate(&mut f, 300).await;
        }
        assert_eq!((o.text.as_str(), o.notice), ("heard 9600", None));

        // A new outage is news again.
        down.store(true, Ordering::SeqCst);
        let again = dictate(&mut f, 1300).await;
        assert_eq!((again.text.as_str(), again.notice), ("", Some(news)));
        assert_eq!(server.most_open(), 1);
    }

    #[tokio::test]
    async fn without_any_connection_both_are_reported_in_one_notice() {
        // Nothing listens there: what a dropped Wi-Fi looks like.
        let nowhere = "ws://127.0.0.1:1/";
        let mut f = started(aai_at(nowhere), Some(dg_at(nowhere))).await;
        let o = dictate(&mut f, 500).await;
        assert_eq!(o.text, "");
        let notice = o.notice.unwrap();
        assert_eq!(notice.failed.len(), 2);
        assert_eq!(notice.using, None);
        assert_eq!(dictate(&mut f, 500).await.notice, None);
    }

    #[tokio::test]
    async fn a_refused_key_and_missing_credit_are_named() {
        let refused = r#"{"type":"Error","error_code":1008,"error":"Unauthorized Connection: Invalid API key"}"#;
        let server = spawn_mock(move |_| fail_after(5, refused, 1008), |_, _| vec![]).await;
        let mut f = started(aai(&server), None).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let t = Instant::now();
        let notice = dictate(&mut f, 1500).await.notice.unwrap();
        assert_eq!(notice.failed, [("assemblyai", Fault::KeyRefused)]);
        // Trying again is pointless, so the user hears it at once.
        assert!(t.elapsed() < Duration::from_millis(1700));
        assert_eq!(server.connection_count(), 2);

        let healthy = assemblyai().await;
        for (status, fault) in [(401, Fault::KeyRefused), (402, Fault::NoCredit)] {
            let url = refusing_server(status).await;
            let mut f = started(dg_at(&url), Some(aai(&healthy))).await;
            let o = dictate(&mut f, 300).await;
            assert_eq!(o.text, "heard 9600");
            assert_eq!(o.notice.unwrap().failed, [("deepgram", fault)]);
        }
    }

    #[tokio::test]
    async fn a_service_that_never_picks_up_is_given_two_seconds() {
        let url = hanging_server().await;
        let healthy = deepgram().await;
        let mut f = started(aai_at(&url), Some(dg(&healthy))).await;
        hold(&mut f, 300).await;
        let released = Instant::now();
        let o = f.release(released).await;
        assert_eq!(o.text, "heard 9600");
        assert_eq!(o.notice, Some(moved("assemblyai", "deepgram")));
        assert!(released.elapsed() < Duration::from_millis(2800));
    }

    #[tokio::test]
    async fn a_silent_press_is_no_news_but_the_next_one_with_sound_is() {
        let failing = cancelling(200).await;
        // Hears nothing in the first press, then answers as usual.
        let healthy = spawn_mock(
            |_| vec![],
            |ctx: &Ctx, msg: &MockIn| match msg {
                MockIn::Text(t) if t.contains("Finalize") => {
                    let heard = if ctx.finals == 0 { "" } else { "Hello." };
                    vec![text_after(100, dg_final(heard))]
                }
                _ => vec![],
            },
        )
        .await;
        let mut f = started(aai(&failing), Some(dg(&healthy))).await;
        hold_with(&mut f, vec![0; 16_000]).await;
        let quiet = f.release(Instant::now()).await;
        assert_eq!(quiet.notice, None);
        let o = dictate(&mut f, 300).await;
        assert_eq!(o.notice, Some(moved("assemblyai", "deepgram")));
    }

    #[test]
    fn speech_is_told_from_hum() {
        let levels = |pcm: &[u8]| pcm.chunks(800).map(level).collect::<Vec<_>>();
        assert!(has_sound(&levels(&voice(300))));
        assert!(!has_sound(&levels(&[0; 80_000])));
        assert!(!has_sound(&[]));
        // A steady fan, louder than quiet speech.
        assert!(!has_sound(&[0.02; 200]));
        // The recorded clips, also when spoken much more softly.
        for clip in ["dictation-en", "short-en", "pause-en", "env-en"] {
            let path = format!(
                "{}/../app/tests/fixtures/{clip}.wav",
                env!("CARGO_MANIFEST_DIR")
            );
            let pcm = std::fs::read(path).unwrap()[44..].to_vec();
            for divide_by in [1, 5] {
                let soft: Vec<u8> = pcm
                    .chunks_exact(2)
                    .flat_map(|b| (i16::from_le_bytes([b[0], b[1]]) / divide_by).to_le_bytes())
                    .collect();
                assert!(has_sound(&levels(&soft)), "{clip} / {divide_by}");
            }
        }
    }
}
