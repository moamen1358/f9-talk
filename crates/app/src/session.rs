//! The dictation loop: F9 down, audio to the speech service, F9 up, text
//! at the cursor.

use std::sync::Arc;
use std::time::{Duration, Instant};

use f9_talk_audio::Frame;
use f9_talk_input::HotkeyEvent;
use f9_talk_stt::failover::{Failover, Notice, Outcome};
use f9_talk_stt::BackendEvent;
use f9_talk_ui::IndicatorState;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::{ipc, settings_ui, tidy_transcript};

/// After the indicator hides on release, give the compositor this long to
/// hand keyboard focus back to the user's app before anything is typed.
const FOCUS_SETTLE: Duration = Duration::from_millis(100);

type TypeText = dyn FnMut(&str) -> anyhow::Result<()> + Send;

/// What the loop does to the desktop, and how it gets its speech services
/// (tests swap all of it).
pub struct Hooks {
    pub type_text: Box<TypeText>,
    pub notify: Box<dyn Fn(&Notice) + Send>,
    /// Build the speech services from the settings and keys as they are
    /// now. `None` when there is no key.
    pub build: Box<dyn FnMut() -> Option<Failover> + Send>,
    /// Open the Settings window (`true`: no key yet).
    pub open_settings: Box<dyn Fn(bool) + Send>,
}

/// F9 and the microphone in one stream, in the order things happened.
#[derive(Debug)]
enum Input {
    Pressed(Instant),
    /// Only while F9 is held.
    Frame(Vec<u8>),
    Released(Instant),
}

/// Keeps reading while the loop waits for a text, so a press made in the
/// meantime loses nothing. The stream ends when F9 or the mic is gone.
fn merge(
    mut hotkey_rx: mpsc::Receiver<HotkeyEvent>,
    mut frame_rx: mpsc::Receiver<Frame>,
) -> mpsc::UnboundedReceiver<Input> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut held = false;
        loop {
            let input = tokio::select! {
                biased;
                evt = hotkey_rx.recv() => match evt {
                    Some(HotkeyEvent::Pressed) => {
                        held = true;
                        Input::Pressed(Instant::now())
                    }
                    Some(HotkeyEvent::Released) => {
                        held = false;
                        // Frames captured before the key-up can still be
                        // queued: without them the tail of the last word
                        // is cut.
                        while let Ok(f) = frame_rx.try_recv() {
                            let _ = tx.send(Input::Frame(f.bytes));
                        }
                        Input::Released(Instant::now())
                    }
                    None => {
                        warn!("hotkey channel closed; exiting");
                        return;
                    }
                },
                frame = frame_rx.recv() => match frame {
                    Some(f) if held => Input::Frame(f.bytes),
                    Some(_) => continue,
                    None => {
                        warn!("mic channel closed; exiting");
                        return;
                    }
                },
            };
            if tx.send(input).is_err() {
                return;
            }
        }
    });
    rx
}

struct Press {
    press_at: Instant,
    first_byte_sent: Option<Instant>,
    frames_sent: u32,
}

/// Build the speech services and open the first connection.
async fn start(hooks: &mut Hooks, events: &mpsc::Sender<BackendEvent>) -> Option<Failover> {
    let mut speech = (hooks.build)()?;
    if let Err(e) = speech.start(events.clone()).await {
        warn!("could not start speech-to-text: {e}");
        return None;
    }
    Some(speech)
}

/// Type the text and tell the user what they need to know.
fn deliver(hooks: &mut Hooks, outcome: &Outcome) {
    let text = tidy_transcript(&outcome.text);
    if text.is_empty() {
        info!("(no speech detected)");
    } else if let Err(e) = (hooks.type_text)(&text) {
        warn!("typer failed: {e}");
    }
    if let Some(notice) = &outcome.notice {
        (hooks.notify)(notice);
    }
}

/// The same for a press whose service failed only after it had ended.
fn deliver_late(hooks: &mut Hooks, outcome: &Outcome) {
    info!(
        target: "f9_talk::press",
        "the last press, after its service failed: backend={} transcript={:?}",
        outcome.service,
        outcome.text,
    );
    deliver(hooks, outcome);
}

/// Resolves when a press that got no text needs another look.
async fn late(speech: &Option<Failover>) {
    match speech {
        Some(s) => s.wait_late().await,
        None => std::future::pending().await,
    }
}

pub async fn run(
    hotkey_rx: mpsc::Receiver<HotkeyEvent>,
    frame_rx: mpsc::Receiver<Frame>,
    mut control_rx: mpsc::Receiver<ipc::Control>,
    indicator: Arc<IndicatorState>,
    mut hooks: Hooks,
) {
    let (event_tx, mut event_rx) = mpsc::channel::<BackendEvent>(64);
    let mut gate = settings_ui::OpenGate::new();
    let mut speech = start(&mut hooks, &event_tx).await;
    if speech.is_none() && gate.allow() {
        info!("no API key yet; opening Settings");
        (hooks.open_settings)(true);
    }
    let mut inputs = merge(hotkey_rx, frame_rx);
    let mut press: Option<Press> = None;
    let mut reload_pending = false;

    loop {
        tokio::select! {
            input = inputs.recv() => match input {
                Some(Input::Pressed(press_at)) => {
                    let Some(speech) = speech.as_mut() else {
                        if gate.allow() {
                            info!("F9 pressed but no API key is set; opening Settings");
                            (hooks.open_settings)(true);
                        }
                        continue;
                    };
                    // The press before this one may have just turned out
                    // to need the other service: its words go first.
                    if let Some(outcome) = speech.late().await {
                        deliver_late(&mut hooks, &outcome);
                    }
                    speech.press().await;
                    indicator.set_recording(true);
                    indicator.set_status_text(None);
                    info!("🎙  recording…");
                    press = Some(Press {
                        press_at,
                        first_byte_sent: None,
                        frames_sent: 0,
                    });
                }
                Some(Input::Frame(bytes)) => {
                    if let (Some(p), Some(speech)) = (press.as_mut(), speech.as_mut()) {
                        p.first_byte_sent.get_or_insert_with(Instant::now);
                        p.frames_sent += 1;
                        // The press before this one, if its service has
                        // failed only now.
                        if let Some(outcome) = speech.audio(&bytes).await {
                            deliver_late(&mut hooks, &outcome);
                        }
                    }
                }
                Some(Input::Released(release_at)) => {
                    let (Some(p), Some(speech_now)) = (press.take(), speech.as_mut()) else {
                        continue;
                    };
                    // Hide the indicator first so the compositor returns
                    // keyboard focus to the user's app before the typer's
                    // keys (or paste) land. The finalize request goes out
                    // at once; the focus hand-back overlaps the wait.
                    indicator.set_recording(false);
                    indicator.set_status_text(None);
                    let hidden_at = Instant::now();
                    let outcome = speech_now.release(release_at).await;
                    let final_at = Instant::now();
                    let settled = hidden_at.elapsed();
                    if settled < FOCUS_SETTLE {
                        tokio::time::sleep(FOCUS_SETTLE - settled).await;
                    }
                    info!(
                        target: "f9_talk::press",
                        "backend={} press_to_release={:.0?} frames={} first_byte_sent={:?} release_to_final={:.0?} transcript={:?}",
                        outcome.service,
                        release_at.duration_since(p.press_at),
                        p.frames_sent,
                        p.first_byte_sent.map(|t| t.duration_since(p.press_at)),
                        final_at.duration_since(release_at),
                        outcome.text,
                    );
                    deliver(&mut hooks, &outcome);
                    if std::mem::take(&mut reload_pending) {
                        reload(&mut speech, &mut hooks, &event_tx).await;
                    }
                }
                None => break,
            },
            _ = late(&speech) => {
                let Some(speech) = speech.as_mut() else { continue };
                if let Some(outcome) = speech.late().await {
                    deliver_late(&mut hooks, &outcome);
                }
            }
            ctl = control_rx.recv() => {
                if ctl == Some(ipc::Control::Reload) {
                    if press.is_some() {
                        // Never swap backends under a held F9: the press
                        // finishes on the old one, then this reload runs.
                        info!("settings changed during a dictation; reloading after it");
                        reload_pending = true;
                    } else {
                        reload(&mut speech, &mut hooks, &event_tx).await;
                    }
                }
            }
            evt = event_rx.recv() => {
                match evt {
                    Some(BackendEvent::SocketLost(msg)) => warn!("STT socket lost: {msg}"),
                    Some(BackendEvent::SocketBack) => info!("STT socket reconnected"),
                    Some(BackendEvent::Error(e)) => warn!("STT error: {e}"),
                    None => {}
                }
            }
            _ = tokio::signal::ctrl_c() => {
                info!("Ctrl-C received; shutting down");
                break;
            }
        }
    }
    if let Some(mut speech) = speech {
        speech.stop().await;
    }
}

/// Settings were saved: close the old connections, then start from the new
/// settings and keys. Whatever had failed before gets a fresh start.
async fn reload(
    speech: &mut Option<Failover>,
    hooks: &mut Hooks,
    events: &mpsc::Sender<BackendEvent>,
) {
    info!("settings changed; reloading the speech-to-text backend");
    if let Some(mut old) = speech.take() {
        old.stop().await;
    }
    *speech = start(hooks, events).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use f9_talk_stt::test_support::{
        assemblyai, deepgram, fail_after, spawn_mock, text_after, voice, MockServer, AAI_BEGIN,
        AAI_CANCELLED,
    };
    use parking_lot::Mutex;

    use crate::config::{Backend, Settings};
    use crate::notify;

    type Lines = Arc<Mutex<Vec<String>>>;

    /// The loop with a fake key, microphone, keyboard and screen.
    struct Bench {
        keys: mpsc::Sender<HotkeyEvent>,
        mic: mpsc::Sender<Frame>,
        control: mpsc::Sender<ipc::Control>,
        typed: Lines,
        told: Lines,
        builds: Arc<AtomicUsize>,
    }

    impl Bench {
        fn new(backend: Backend, aai: &MockServer, dg: &MockServer) -> Self {
            let (keys, hotkey_rx) = mpsc::channel(8);
            let (mic, frame_rx) = mpsc::channel(64);
            let (control, control_rx) = mpsc::channel(8);
            let (typed, told, builds) = (Lines::default(), Lines::default(), Arc::default());
            let endpoints = crate::Endpoints {
                assemblyai: Some(aai.url.clone()),
                deepgram: Some(dg.url.clone()),
            };
            let secrets = [Backend::AssemblyAi, Backend::Deepgram]
                .map(|b| (b.key_var().to_string(), "test-key".to_string()))
                .into();
            let settings = Settings {
                backend,
                ..Settings::default()
            };
            let (typed_c, told_c) = (typed.clone(), told.clone());
            let builds_c: Arc<AtomicUsize> = Arc::clone(&builds);
            let hooks = Hooks {
                type_text: Box::new(move |t| {
                    typed_c.lock().push(t.to_string());
                    Ok(())
                }),
                notify: Box::new(move |n| {
                    let (title, body) = notify::message(n);
                    told_c.lock().push(format!("{title} {body}"));
                }),
                build: Box::new(move || {
                    builds_c.fetch_add(1, Ordering::SeqCst);
                    crate::build_speech(&settings, &secrets, vec![], &endpoints)
                        .ok()
                        .map(|(speech, _)| speech)
                }),
                open_settings: Box::new(|_| panic!("no Settings window in tests")),
            };
            let indicator = Arc::new(IndicatorState::new(Arc::default()));
            tokio::spawn(run(hotkey_rx, frame_rx, control_rx, indicator, hooks));
            Self {
                keys,
                mic,
                control,
                typed,
                told,
                builds,
            }
        }

        async fn speak(&self, ms: u64) {
            let mut tick = tokio::time::interval(Duration::from_millis(25));
            for frame in voice(ms).chunks(800) {
                tick.tick().await;
                let bytes = frame.to_vec();
                self.mic.send(Frame { bytes }).await.unwrap();
            }
        }

        async fn press(&self, ms: u64) {
            self.keys.send(HotkeyEvent::Pressed).await.unwrap();
            self.speak(ms).await;
            self.keys.send(HotkeyEvent::Released).await.unwrap();
        }

        fn typed(&self) -> Vec<String> {
            self.typed.lock().clone()
        }

        fn told(&self) -> Vec<String> {
            self.told.lock().clone()
        }
    }

    async fn sleep(ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }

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

    #[tokio::test]
    async fn a_failed_press_is_typed_by_the_other_service_and_told_once() {
        // Silent until 1.5 s after the key is let go.
        let (aai, dg) = (cancelling(2500).await, deepgram().await);
        let b = Bench::new(Backend::AssemblyAi, &aai, &dg);
        b.press(1000).await;
        sleep(1200).await;
        assert_eq!((b.typed().len(), b.told().len()), (0, 0));
        sleep(1000).await;
        assert_eq!(b.typed(), ["heard 32000"]);
        assert_eq!(
            b.told(),
            ["AssemblyAI is not answering. F9 Talk now uses Deepgram."]
        );
        b.press(500).await;
        sleep(500).await;
        assert_eq!(b.typed(), ["heard 32000", "heard 16000"]);
        assert_eq!(b.told().len(), 1);

        // A Save starts again with the service he chose.
        b.control.send(ipc::Control::Reload).await.unwrap();
        sleep(400).await;
        assert_eq!(b.builds.load(Ordering::SeqCst), 2);
        assert_eq!(aai.connection_count(), 2);
    }

    /// He presses again right after the failure, while the first press is
    /// on its way to the other service: both are typed, once, in order.
    #[tokio::test]
    async fn a_press_during_the_rescue_waits_its_turn() {
        let (aai, dg) = (cancelling(2500).await, deepgram().await);
        let b = Bench::new(Backend::AssemblyAi, &aai, &dg);
        b.press(1000).await;
        sleep(1600).await;
        assert!(b.typed().is_empty());
        b.press(600).await;
        sleep(500).await;
        assert_eq!(b.typed(), ["heard 32000", "heard 19200"]);
        assert_eq!(b.told().len(), 1);
    }

    #[tokio::test]
    async fn nothing_is_typed_long_after_the_key_was_let_go() {
        let (aai, dg) = (cancelling(3500).await, deepgram().await);
        let b = Bench::new(Backend::AssemblyAi, &aai, &dg);
        b.press(500).await;
        sleep(4000).await;
        assert!(b.typed().is_empty());
        assert_eq!(
            b.told(),
            ["AssemblyAI is not answering. F9 Talk now uses Deepgram. \
              Nothing was typed. Say it again."]
        );
        assert_eq!(dg.connection_count(), 0);
    }

    /// A press made while the loop still waits for the one before it keeps
    /// all its audio (the mic queue alone holds 1.6 s).
    #[tokio::test]
    async fn a_press_during_the_wait_for_another_is_heard_in_full() {
        // Deepgram never answers, which takes 2 s to find out.
        let mute = spawn_mock(|_| vec![], |_, _| vec![]).await;
        let aai = assemblyai().await;
        let b = Bench::new(Backend::Deepgram, &aai, &mute);
        b.press(300).await;
        b.press(2200).await;
        sleep(600).await;
        assert_eq!(b.typed(), ["heard 9600", "heard 70400"]);
        assert_eq!(b.told().len(), 1);
    }

    #[tokio::test]
    async fn sound_is_only_sent_while_f9_is_held() {
        let (aai, dg) = (assemblyai().await, deepgram().await);
        let b = Bench::new(Backend::AssemblyAi, &aai, &dg);
        b.speak(200).await;
        sleep(50).await;
        b.press(300).await;
        b.speak(400).await;
        sleep(300).await;
        assert_eq!(b.typed(), ["heard 9600"]);
        assert_eq!(aai.audio_frames().iter().sum::<usize>(), 9600);
        assert!(b.told().is_empty());
        assert_eq!(dg.connection_count(), 0);
    }
}
