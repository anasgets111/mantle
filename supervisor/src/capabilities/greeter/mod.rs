//! `mantle.greeter`: a login screen for greetd. [`crate::pam::greetd`] owns the socket; this owns the
//! config's state. `supervisor.rs` holds it beside `lock` and `polkit`, whose PAM [`Dialogue`] it shares.

mod sessions;
pub mod trust;

use std::path::PathBuf;

use shared::action::GreeterAction;
use shared::state::conversation::{PamNotice, PamPrompt};
pub use shared::state::greeter::GreeterState;
use shared::{PamMessage, PamOutcome, Zeroizing, error, info, warn};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use crate::pam::Events;
use crate::pam::conversation::{Dialogue, Heard, PamFields};
use crate::pam::greetd::{Greetd, Started};
use sessions::Session;

/// Set by greetd for its greeter only, never for a user's session.
pub const GREETD_SOCK: &str = "GREETD_SOCK";

/// What greetd answered.
pub enum Event {
    Pam(u64, PamMessage),
    Started(Started),
}

pub struct GreeterController {
    state: GreeterState,
    dialogue: Dialogue,
    sessions: Vec<Session>,
    /// `None` outside greetd.
    greetd: Option<Greetd>,
    events_tx: Events,
    events: UnboundedReceiver<(u64, PamMessage)>,
    started_tx: tokio::sync::mpsc::UnboundedSender<Started>,
    started: UnboundedReceiver<Started>,
}

impl PamFields for GreeterState {
    fn pam(&mut self) -> (&mut Option<PamPrompt>, &mut Vec<PamNotice>, &mut bool) {
        (&mut self.prompt, &mut self.messages, &mut self.authenticating)
    }
}

impl GreeterController {
    pub fn new() -> Self {
        let (events_tx, events) = unbounded_channel();
        let (started_tx, started) = unbounded_channel();
        let (state, mut dialogue, sessions): (_, Dialogue, _) = Default::default();
        dialogue.early_lines_stay = true;
        Self { state, dialogue, sessions, greetd: None, events_tx, events, started_tx, started }
    }

    /// The config named `greeter`: reads the session files and takes greetd's `socket`. Again on
    /// each reload, which must not disturb a login.
    pub fn open(&mut self, socket: Option<PathBuf>) {
        let data_dirs = std::env::var("XDG_DATA_DIRS").ok();
        // Never the greeter's own data directory: it could offer a session of its own.
        let dirs = shared::xdg_data_dirs(None, data_dirs.as_deref());
        let path = std::env::var_os("PATH").unwrap_or_default();
        let locale = crate::capabilities::applications::entry::current_locale();
        self.offer(sessions::scan(&dirs, locale.as_deref(), &path, &trust::refuse_editable_session));
        if self.greetd.is_none() {
            self.greetd = socket.map(Greetd::new);
            self.state.available = self.greetd.is_some();
        }
    }

    fn offer(&mut self, sessions: Vec<Session>) {
        self.state.sessions = sessions.iter().map(|session| session.shown.clone()).collect();
        self.sessions = sessions;
    }

    pub fn snapshot(&self) -> GreeterState {
        self.state.clone()
    }

    /// The next event for [`Self::hear`]. Cancel-safe, and pending for good outside greetd.
    pub async fn next(&mut self) -> Event {
        tokio::select! {
            Some((serial, message)) = self.events.recv() => Event::Pam(serial, message),
            Some(started) = self.started.recv() => Event::Started(started),
        }
    }

    /// Returns whether state changed.
    pub fn dispatch(&mut self, envelope: &shared::CommandEnvelope) -> bool {
        let Some(action) = crate::parse_action::<GreeterAction>(&envelope.params) else { return false };
        if self.greetd.is_none() || self.state.starting {
            warn!("ignoring {}: greetd did not start this shell, or a session is starting", envelope.params.action);
            return false;
        }
        match action {
            // The name stays out of the log: people type passwords into that field.
            GreeterAction::Login { user } => {
                let Some(request_id) = super::next_request_id() else { return false };
                self.reset();
                (self.state.user, self.state.request_id) = (user, request_id);
                true
            }
            GreeterAction::Begin => self.begin(),
            GreeterAction::Cancel => {
                self.reset();
                true
            }
            GreeterAction::StartSession { id } => self.start_session(&id),
        }
    }

    /// Forgets the login here and at greetd, which would otherwise keep an accepted one.
    fn reset(&mut self) {
        self.dialogue.stop(&mut self.state);
        if let Some(greetd) = &self.greetd {
            greetd.cancel();
        }
        let sessions = std::mem::take(&mut self.state.sessions);
        self.state = GreeterState { available: self.state.available, sessions, ..Default::default() };
    }

    fn begin(&mut self) -> bool {
        let Some(greetd) = self.greetd.as_ref().filter(|_| self.may_authenticate() && !self.dialogue.is_live()) else {
            return false;
        };
        self.state.error.clear();
        self.state.messages.clear();
        self.dialogue.start(|serial| greetd.login(self.state.user.clone(), serial, self.events_tx.clone()));
        true
    }

    fn may_authenticate(&self) -> bool {
        !self.state.request_id.is_empty() && !self.state.authenticated
    }

    /// `secure_submit(greeter, authenticate)`. The first submit starts PAM, as does the one after a
    /// failure, and is held for the password prompt. Refuses an answer typed for another login.
    pub fn submit(&mut self, request_id: Option<&str>, secret: Zeroizing<Vec<u8>>) -> bool {
        if request_id != Some(self.state.request_id.as_str()) {
            return false;
        }
        // Enter alone answers only a prompt PAM shows. An account without a password gets in on `begin`,
        // and at a hidden prompt an empty answer would cost an attempt toward pam_faillock's lockout.
        if secret.is_empty() && !self.state.prompt.as_ref().is_some_and(|prompt| prompt.echo) {
            return self.begin();
        }
        let Some(greetd) = self.greetd.as_ref().filter(|_| self.may_authenticate()) else { return false };
        self.state.error.clear();
        let (user, events) = (self.state.user.clone(), self.events_tx.clone());
        self.dialogue.submit(&mut self.state, secret, |serial| greetd.login(user, serial, events))
    }

    /// Only a listed session starts, so the config names no command of its own.
    fn start_session(&mut self, id: &str) -> bool {
        let session = self.sessions.iter().find(|session| session.shown.id == id);
        let (Some(session), Some(greetd), true) = (session, &self.greetd, self.state.authenticated) else {
            warn!("ignoring start_session({id:?}): no login was accepted yet, or no such session is installed");
            return false;
        };
        info!("asking greetd to start {id}");
        self.state.starting = true;
        greetd.start_session(session.cmd.clone(), session.env.clone(), self.started_tx.clone());
        true
    }

    /// Applies one event. Returns whether greetd accepted the session, which ends this shell.
    pub fn hear(&mut self, event: Event) -> bool {
        match event {
            Event::Started(Ok(())) => return true,
            // The refusal ended the login too.
            Event::Started(Err(why)) => {
                error!("greetd did not start the session: {why}");
                (self.state.starting, self.state.authenticated) = (false, false);
                self.state.error = format!("the session did not start: {why}");
            }
            Event::Pam(serial, message) => match self.dialogue.hear(&mut self.state, serial, message) {
                Heard::Ended { outcome: PamOutcome::Success, .. } => self.state.authenticated = true,
                Heard::Ended { outcome, .. } => self.state.error = super::lock::error_for_outcome(&outcome),
                Heard::Stale | Heard::Changed => {}
            },
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use shared::{Capability, SecureAction, SecureSubmit};

    use super::*;
    use crate::capabilities::test_support::{envelope, private_bus, within};
    use crate::pam::greetd::fake;
    use crate::supervisor::Supervisor;
    use crate::supervisor::tests::booted;

    fn act(supervisor: &mut Supervisor, action: &str, arguments: &[&str]) {
        let arguments = arguments.iter().map(|&argument| argument.into()).collect();
        supervisor.dispatch_capability_command(Capability::Greeter, &envelope(Capability::Greeter, action, arguments));
    }

    async fn submit(supervisor: &mut Supervisor, request_id: &str, secret: &str) {
        let (target, name) = (SecureAction::GreeterAuthenticate, Some(request_id.to_string()));
        supervisor.route_secure_submit(SecureSubmit { generation_id: 0, target, name, secret: secret.into() }).await;
    }

    /// Applies events until the login waits for the config, and returns what the config sees.
    async fn settled(supervisor: &mut Supervisor) -> GreeterState {
        loop {
            let event = within(supervisor.greeter.next()).await;
            let waits = matches!(event, Event::Pam(_, PamMessage::Prompt { .. } | PamMessage::Outcome(_)));
            assert!(!supervisor.record_greeter_event(event));
            let state = supervisor.greeter.snapshot();
            if waits && !state.authenticating {
                return state;
            }
        }
    }

    fn sent(requests: &fake::Requests) -> Vec<serde_json::Value> {
        std::mem::take(&mut *requests.lock().unwrap())
    }

    fn kinds(requests: &fake::Requests) -> Vec<String> {
        sent(requests).iter().map(|request| request["type"].as_str().unwrap().replace("_session", "")).collect()
    }

    /// A Supervisor over a double of greetd that offers one session.
    async fn greeter(dir: &std::path::Path) -> (Supervisor, fake::Requests, Box<dyn std::any::Any>) {
        let bus = private_bus().await;
        let (mut supervisor, _started, open) = booted(&bus, dir).await;
        let socket = dir.join("greetd.sock");
        let requests = fake::greetd(&socket);
        supervisor.greeter.open(Some(socket));
        std::fs::create_dir(dir.join("wayland-sessions")).unwrap();
        std::fs::write(dir.join("wayland-sessions/way.desktop"), "[Desktop Entry]\nName=Way\nExec=way --session")
            .unwrap();
        supervisor.greeter.offer(sessions::scan(&[dir.into()], None, "".as_ref(), &|_| Ok(())));
        (supervisor, requests, Box::new((bus, open)))
    }

    #[tokio::test]
    async fn a_login_runs_from_the_secure_field_to_an_accepted_session() {
        let dir = tempfile::tempdir().unwrap();
        let (mut supervisor, requests, _open) = greeter(dir.path()).await;

        act(&mut supervisor, "login", &["mallory"]);
        let stale = supervisor.greeter.snapshot().request_id;
        act(&mut supervisor, "login", &["alice"]);
        let id = supervisor.greeter.snapshot().request_id;
        submit(&mut supervisor, &stale, "right").await;
        assert!(!supervisor.greeter.snapshot().authenticating, "an answer typed for another login is dropped");

        submit(&mut supervisor, &id, "wrong").await;
        let state = settled(&mut supervisor).await;
        assert_eq!((state.user.as_str(), state.error.as_str()), ("alice", "authentication failed"));
        assert_eq!(kinds(&requests), ["cancel", "create", "post_auth_message_response"]);

        submit(&mut supervisor, &id, "right").await;
        assert_eq!(supervisor.greeter.snapshot().error, "", "a new attempt clears the last failure");
        let state = settled(&mut supervisor).await;
        assert!(state.prompt.is_some_and(|prompt| prompt.echo));
        assert_eq!(state.messages[0].text, "One more step");
        act(&mut supervisor, "start_session", &["wayland-sessions/way"]);
        assert!(!supervisor.greeter.snapshot().starting, "nothing starts before PAM accepts");
        submit(&mut supervisor, &id, "9").await;
        assert!(settled(&mut supervisor).await.authenticated);
        submit(&mut supervisor, &id, "9").await;
        assert!(!supervisor.greeter.snapshot().authenticating, "an accepted login takes no more answers");

        act(&mut supervisor, "start_session", &["sh -c evil"]);
        assert!(!supervisor.greeter.snapshot().starting, "only an installed session starts");
        act(&mut supervisor, "start_session", &["wayland-sessions/way"]);
        assert!(supervisor.greeter.snapshot().starting);
        act(&mut supervisor, "cancel", &[]);
        assert!(supervisor.greeter.snapshot().starting, "a starting session is past cancelling");
        let event = within(supervisor.greeter.next()).await;
        assert!(supervisor.record_greeter_event(event), "Mantle exits for the session");

        let sent = sent(&requests);
        assert_eq!(
            sent[3],
            json!({ "type": "post_auth_message_response" }),
            "an info line is answered without a response"
        );
        assert_eq!(
            sent.last().unwrap()["cmd"],
            json!(["'/usr/bin/env'", "'XDG_SESSION_CLASS=user'", "'way'", "'--session'"])
        );
        let published = String::from_utf8(supervisor.last_snapshots[&Capability::Greeter].payload.to_vec()).unwrap();
        assert!(!published.contains("right"), "no answer reaches a snapshot: {published}");
        supervisor.reap().await;
    }

    #[tokio::test]
    async fn pam_starts_on_begin_or_enter_and_a_cancel_or_refused_start_ends_the_login() {
        let dir = tempfile::tempdir().unwrap();
        let (mut supervisor, requests, _open) = greeter(dir.path()).await;
        let begin = envelope(Capability::Greeter, "begin", vec![]);
        assert!(!supervisor.greeter.dispatch(&begin), "nobody to log in yet");
        submit(&mut supervisor, "", "").await;
        act(&mut supervisor, "login", &["mallory"]);
        act(&mut supervisor, "begin", &[]);
        act(&mut supervisor, "login", &["alice"]);
        let id = supervisor.greeter.snapshot().request_id;
        submit(&mut supervisor, &id, "").await;
        assert!(!supervisor.greeter.dispatch(&begin), "PAM already runs");
        assert_eq!(settled(&mut supervisor).await.prompt.unwrap().text, "Password: ");
        assert_eq!(kinds(&requests), ["cancel", "create"], "one login, and Enter alone sent no password");
        submit(&mut supervisor, &id, "").await;
        assert!(supervisor.greeter.snapshot().prompt.is_some(), "Enter alone spends no attempt at a hidden prompt");
        submit(&mut supervisor, &id, "right").await;
        assert!(settled(&mut supervisor).await.prompt.unwrap().echo);
        submit(&mut supervisor, &id, "").await;
        assert_eq!(settled(&mut supervisor).await.error, "authentication failed", "but does answer a visible one");
        let refusal = PamNotice { kind: shared::PamNoticeKind::Error, text: "2 attempts left".into() };
        supervisor.greeter.state.messages.push(refusal);
        submit(&mut supervisor, &id, "").await;
        assert!(supervisor.greeter.snapshot().messages.is_empty(), "a new attempt starts clean");
        settled(&mut supervisor).await;

        act(&mut supervisor, "login", &["broken"]);
        act(&mut supervisor, "begin", &[]);
        let error = settled(&mut supervisor).await.error;
        assert!(error.contains("no PAM service"), "a broken setup is not a wrong password: {error}");

        // Accepted, then lost at greetd: the refusal is shown and the login is over.
        act(&mut supervisor, "login", &["nopasswd"]);
        act(&mut supervisor, "begin", &[]);
        assert!(settled(&mut supervisor).await.authenticated);
        fake::forget(&dir.path().join("greetd.sock")).await;
        act(&mut supervisor, "start_session", &["wayland-sessions/way"]);
        let event = within(supervisor.greeter.next()).await;
        assert!(!supervisor.record_greeter_event(event));
        let state = supervisor.greeter.snapshot();
        assert_eq!(state.error, "the session did not start: no session active");
        assert!(!state.starting && !state.authenticated);

        act(&mut supervisor, "login", &["nopasswd"]);
        act(&mut supervisor, "begin", &[]);
        assert!(settled(&mut supervisor).await.authenticated);
        sent(&requests);
        act(&mut supervisor, "login", &["alice"]);
        act(&mut supervisor, "begin", &[]);
        settled(&mut supervisor).await;
        assert_eq!(kinds(&requests), ["cancel", "create"], "a switch drops the accepted login");

        act(&mut supervisor, "cancel", &[]);
        let state = supervisor.greeter.snapshot();
        assert_eq!((state.user.as_str(), state.request_id.as_str(), state.error.as_str()), ("", "", ""));
        assert!(state.available && state.sessions.len() == 1);
        supervisor.reap().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_frozen_greetd_fails_each_attempt_once_however_often_the_user_switched() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("greetd.sock");
        // Connections queue and nothing reads them.
        let _frozen = tokio::net::UnixListener::bind(&socket).unwrap();
        let mut greeter = GreeterController::new();
        greeter.open(Some(socket));
        for _ in 0..2 {
            for user in ["alice", "bob", "carol"] {
                assert!(greeter.dispatch(&envelope(Capability::Greeter, "login", vec![user.into()])));
                assert!(greeter.begin());
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            greeter.dispatch(&envelope(Capability::Greeter, "cancel", vec![]));
            greeter.dispatch(&envelope(Capability::Greeter, "login", vec!["alice".into()]));
            let began = tokio::time::Instant::now();
            let id = greeter.snapshot().request_id;
            assert!(greeter.submit(Some(&id), Zeroizing::new(b"right".to_vec())));
            while greeter.snapshot().error.is_empty() {
                let event = greeter.next().await;
                greeter.hear(event);
            }
            assert!(began.elapsed().as_secs() <= 31, "waited {:?}", began.elapsed());
        }
    }

    #[tokio::test]
    async fn nothing_happens_outside_greetd() {
        let mut greeter = GreeterController::new();
        greeter.open(None);
        assert!(!greeter.dispatch(&envelope(Capability::Greeter, "login", vec!["alice".into()])));
        assert!(!greeter.snapshot().available);
    }
}
