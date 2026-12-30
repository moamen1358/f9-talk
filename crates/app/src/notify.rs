//! Tells the user, in one desktop notification for each outage, that a
//! speech service has failed and what happens now.
//!
//! Sent over D-Bus (`org.freedesktop.Notifications`), which every desktop
//! has, on its own thread so a slow desktop never holds up dictation.

use std::time::Duration;

use dbus::arg::{PropMap, Variant};
use dbus::blocking::Connection;
use f9_talk_stt::failover::Notice;
use f9_talk_stt::Fault;
use tracing::{info, warn};

use crate::config::Backend;

const TIMEOUT: Duration = Duration::from_secs(3);

/// Show `notice` on the desktop, without waiting for it.
pub fn show(notice: &Notice) {
    let (title, body) = message(notice);
    info!("telling the user: {title} {body}");
    std::thread::spawn(move || {
        let sent = Connection::new_session().and_then(|bus| send(&bus, &title, &body));
        if let Err(e) = sent {
            warn!("could not show a desktop notification: {e}");
        }
    });
}

fn send(bus: &Connection, title: &str, body: &str) -> Result<(), dbus::Error> {
    let desktop = bus.with_proxy(
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        TIMEOUT,
    );
    let mut hints = PropMap::new();
    let entry = Variant(Box::new("f9-talk".to_string()) as Box<dyn dbus::arg::RefArg>);
    hints.insert("desktop-entry".into(), entry);
    let (_id,): (u32,) = desktop.method_call(
        "org.freedesktop.Notifications",
        "Notify",
        (
            "F9 Talk",
            0u32, // replaces no earlier one
            "f9-talk",
            title,
            body,
            Vec::<&str>::new(), // no buttons
            hints,
            -1i32, // the desktop's usual time
        ),
    )?;
    Ok(())
}

/// The title and the body of the notification.
pub fn message(n: &Notice) -> (String, String) {
    let down = n.failed.iter().all(|(_, f)| *f == Fault::NotAnswering);
    let title = match n.failed.as_slice() {
        [] => "The text came too late.".into(),
        [(a, _), (b, _)] if down => {
            format!(
                "{} and {} are not answering.",
                service_name(a),
                service_name(b)
            )
        }
        failed => failed
            .iter()
            .map(|(service, fault)| what_happened(service_name(service), *fault))
            .collect::<Vec<_>>()
            .join(" "),
    };

    let mut body = Vec::new();
    if n.failed.is_empty() {
        return (title, "Nothing was typed. Say it again.".into());
    }
    if let Some(service) = n.using {
        body.push(format!("F9 Talk now uses {}.", service_name(service)));
    }
    if n.lost {
        body.push(match (n.typed, n.using) {
            (true, _) => "Some words were not typed. Say them again.".into(),
            (false, Some(_)) => "Nothing was typed. Say it again.".into(),
            (false, None) => "Nothing was typed.".into(),
        });
    }
    if !down {
        body.push("To fix it, open Settings.".into());
    } else if n.using.is_none() {
        body.push(match n.failed.len() {
            1 => "Try again in a minute.".into(),
            _ => "Check your internet connection and try again.".into(),
        });
    }
    (title, body.join(" "))
}

fn what_happened(service: &str, fault: Fault) -> String {
    match fault {
        Fault::NotAnswering => format!("{service} is not answering."),
        Fault::KeyRefused => format!("{service} refused your key."),
        Fault::NoCredit => format!("Your {service} credit is used up."),
    }
}

/// `assemblyai` as the user knows it.
fn service_name(id: &str) -> &str {
    [Backend::AssemblyAi, Backend::Deepgram]
        .into_iter()
        .find(|b| b.id() == id)
        .map_or(id, |b| b.name())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    use dbus::channel::{Channel, MatchingReceiver};
    use dbus::message::MatchRule;

    fn text(
        failed: &[(&'static str, Fault)],
        using: Option<&'static str>,
        typed: bool,
        lost: bool,
    ) -> String {
        let (title, body) = message(&Notice {
            failed: failed.to_vec(),
            using,
            typed,
            lost,
        });
        format!("{title} {body}")
    }

    #[test]
    fn it_says_what_happened_and_what_to_do() {
        use Fault::*;
        let aai = |f| [("assemblyai", f)];
        assert_eq!(
            text(&aai(NotAnswering), Some("deepgram"), true, false),
            "AssemblyAI is not answering. F9 Talk now uses Deepgram."
        );
        assert_eq!(
            text(&aai(NotAnswering), Some("deepgram"), false, true),
            "AssemblyAI is not answering. F9 Talk now uses Deepgram. \
             Nothing was typed. Say it again."
        );
        assert_eq!(
            text(&aai(NotAnswering), Some("deepgram"), true, true),
            "AssemblyAI is not answering. F9 Talk now uses Deepgram. \
             Some words were not typed. Say them again."
        );
        assert_eq!(
            text(&aai(NotAnswering), None, false, true),
            "AssemblyAI is not answering. Nothing was typed. Try again in a minute."
        );
        assert_eq!(
            text(&aai(KeyRefused), None, false, true),
            "AssemblyAI refused your key. Nothing was typed. To fix it, open Settings."
        );
        assert_eq!(
            text(&[("deepgram", NoCredit)], Some("assemblyai"), true, false),
            "Your Deepgram credit is used up. F9 Talk now uses AssemblyAI. \
             To fix it, open Settings."
        );
        assert_eq!(
            text(&[], None, false, true),
            "The text came too late. Nothing was typed. Say it again."
        );
        let both = [("assemblyai", NotAnswering), ("deepgram", NotAnswering)];
        assert_eq!(
            text(&both, None, false, true),
            "AssemblyAI and Deepgram are not answering. Nothing was typed. \
             Check your internet connection and try again."
        );
        let mixed = [("assemblyai", NotAnswering), ("deepgram", KeyRefused)];
        assert_eq!(
            text(&mixed, None, false, true),
            "AssemblyAI is not answering. Deepgram refused your key. \
             Nothing was typed. To fix it, open Settings."
        );
    }

    fn connect(address: &str) -> Connection {
        let mut channel = Channel::open_private(address).unwrap();
        channel.register().unwrap();
        channel.into()
    }

    /// The real call, received by a stand-in for the desktop on a private
    /// bus: nothing shows on the screen of whoever runs the tests.
    #[test]
    fn the_desktop_gets_the_notification() {
        let Ok(mut daemon) = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .spawn()
        else {
            eprintln!("skipped: no dbus-daemon here");
            return;
        };
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let address = address.trim().to_string();

        let desktop = connect(&address);
        desktop
            .request_name("org.freedesktop.Notifications", false, true, false)
            .unwrap();
        let (tx, rx) = mpsc::channel();
        desktop.start_receive(
            MatchRule::new_method_call(),
            Box::new(move |msg, bus| {
                let mut args = msg.iter_init();
                let app: String = args.read().unwrap();
                let _replaces: u32 = args.read().unwrap();
                let icon: String = args.read().unwrap();
                let title: String = args.read().unwrap();
                let body: String = args.read().unwrap();
                tx.send([app, icon, title, body]).unwrap();
                use dbus::channel::Sender;
                bus.send(msg.method_return().append1(1u32)).unwrap();
                false
            }),
        );
        let sender = std::thread::spawn(move || {
            send(
                &connect(&address),
                "Deepgram is not answering.",
                "Try again in a minute.",
            )
        });
        while !sender.is_finished() {
            desktop.process(Duration::from_millis(50)).unwrap();
        }
        let _ = daemon.kill();
        let _ = daemon.wait();
        sender.join().unwrap().unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            [
                "F9 Talk",
                "f9-talk",
                "Deepgram is not answering.",
                "Try again in a minute."
            ]
        );
    }
}
