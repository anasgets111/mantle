//! Real PAM conversation, closing ADR-0015: the Supervisor's half. [`worker`] is the re-exec'd
//! other half (ADR-0028), sharing `shared::PamMessage`/`PamOutcome` over `shared::framing`.
//! [`start_lock_conversation`] re-execs it via
//! [`crate::process::spawn_group_leader_stdio_piped`] and reports each frame to `main.rs`, the
//! only unlock authority (ADR-0052). [`start_polkit_conversation`] uses polkit's root helper
//! instead ([`polkit_helper`]): polkitd accepts the agent response only from uid 0 (ADR-0114).
//! It does not reuse `RendererFrame`/`SupervisorFrame`, which cross a different boundary.

pub mod conversation;
mod polkit_helper;
mod worker;

use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use nix::sys::signal::Signal;
use nix::unistd::Pid;
use shared::{error, warn};
use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedSender;

use crate::process::{SELF_EXE, signal_group_best_effort};
use polkit_helper::{open_helper, read_helper_lines};
pub use worker::{FINGERPRINT, PASSWORD, WORKER_ENV, fingerprint_installed, run_worker};
use worker::{MODE_ENV, USERNAME_ENV};

/// Ceiling on PAM's reply once an answer is sent, until its next prompt or verdict. It never runs
/// while a prompt waits for the user, who may take minutes (ADR-0381); it bounds a wedged module
/// holding plaintext. A `Message` frame leaves it running: only a prompt hands the turn back.
const PAM_REPLY_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn username_for(uid: u32) -> Result<String, String> {
    match nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid)) {
        Ok(Some(user)) => Ok(user.name),
        Ok(None) => Err(format!("uid {uid} has no passwd entry")),
        Err(err) => Err(format!("failed to resolve uid {uid}: {err}")),
    }
}

/// A running conversation: the lock's worker or polkit's helper. Dropping it ends the conversation,
/// by SIGTERM to the worker or by closing the helper's socket, never by answering.
pub struct Conversation {
    answers: UnboundedSender<shared::Zeroizing<Vec<u8>>>,
    frozen: Arc<Notify>,
}

impl Conversation {
    /// Answers the prompt the conversation is waiting on. A closed channel means the task already
    /// ended, and its `Outcome` is on the way.
    pub fn answer(&self, secret: shared::Zeroizing<Vec<u8>>) {
        let _ = self.answers.send(secret);
    }

    /// Stops the lock's worker where it is (SIGSTOP) until the conversation is dropped.
    pub fn freeze(&self) {
        self.frozen.notify_one();
    }

    #[cfg(test)]
    pub fn frozen(&self) -> Arc<Notify> {
        self.frozen.clone()
    }

    /// A conversation with no task behind it, and the receiver its answers reach.
    #[cfg(test)]
    pub fn detached() -> (Self, tokio::sync::mpsc::UnboundedReceiver<shared::Zeroizing<Vec<u8>>>) {
        let (answers, received) = tokio::sync::mpsc::unbounded_channel();
        (Self { answers, frozen: Arc::default() }, received)
    }
}

/// Each frame a conversation relays, tagged with the serial it was started under, so the receiver
/// drops what a killed one says late.
pub type Events = UnboundedSender<(u64, shared::PamMessage)>;

/// Starts the lock's worker for `uid` in `mode` (ADR-0381). The worker begins PAM at once, so its
/// prompt is on screen before anything is typed.
pub fn start_lock_conversation(uid: u32, mode: &'static str, serial: u64, events: Events) -> Conversation {
    let (answers, received) = tokio::sync::mpsc::unbounded_channel();
    let frozen = Arc::<Notify>::default();
    crate::task::spawn(lock_conversation(uid, mode, serial, events, received, frozen.clone()));
    Conversation { answers, frozen }
}

/// Starts polkit's helper for `uid` and `cookie` (ADR-0114, ADR-0381). Called on the first submit,
/// not on the challenge: closing a helper that is waiting on a prompt fails its PAM conversation,
/// and `pam_faillock` would count every cancel.
pub fn start_polkit_conversation(uid: u32, cookie: String, serial: u64, events: Events) -> Conversation {
    let (answers, received) = tokio::sync::mpsc::unbounded_channel();
    crate::task::spawn(polkit_conversation(uid, cookie, serial, events, received));
    Conversation { answers, frozen: Arc::default() }
}

type Answers = tokio::sync::mpsc::UnboundedReceiver<shared::Zeroizing<Vec<u8>>>;

async fn lock_conversation(uid: u32, mode: &str, serial: u64, events: Events, answers: Answers, frozen: Arc<Notify>) {
    let mut guard = ReportOnDrop { pending: Some((serial, events.clone())) };
    let ended = match username_for(uid).and_then(|name| spawn_worker(&name, mode).map_err(|err| err.to_string())) {
        Err(reason) => Exchange::Verdict(shared::PamOutcome::StartFailed(reason)),
        Ok(child) => converse_with_worker(child, serial, &events, answers, &frozen, PAM_REPLY_TIMEOUT).await,
    };
    guard.finish(ended, "pam");
}

async fn polkit_conversation(uid: u32, cookie: String, serial: u64, events: Events, answers: Answers) {
    let mut guard = ReportOnDrop { pending: Some((serial, events.clone())) };
    let ended = match open_helper(uid, &cookie).await {
        Err(reason) => Exchange::Verdict(shared::PamOutcome::StartFailed(reason)),
        Ok((reader, mut writer)) => {
            let (frames_tx, frames) = tokio::sync::mpsc::unbounded_channel();
            let lines = crate::task::spawn(read_helper_lines(reader, frames_tx));
            let ended = converse(frames, &mut writer, Wire::Lines, serial, &events, answers, PAM_REPLY_TIMEOUT).await;
            lines.abort();
            ended
        }
    };
    guard.finish(ended, "polkit");
}

/// How a conversation ended, before it becomes the reported [`shared::PamOutcome`].
enum Exchange {
    Verdict(shared::PamOutcome),
    Failed(std::io::Error),
    /// The [`Conversation`] was dropped; nobody is waiting for a verdict.
    Cancelled,
}

/// How an answer goes onto the wire.
enum Wire {
    /// The worker's `shared::framing` `Response`.
    Framed,
    /// One line for polkit's helper, which reads with `fgets`.
    Lines,
}

impl Wire {
    async fn send(
        &self,
        writer: &mut (impl tokio::io::AsyncWrite + Unpin),
        mut secret: shared::Zeroizing<Vec<u8>>,
    ) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;
        match self {
            Wire::Framed => {
                let response =
                    shared::Zeroizing::new(shared::PamMessage::Response { secret: std::mem::take(&mut *secret) });
                shared::framing::write_json_frame(writer, &*response).await.map_err(std::io::Error::other)
            }
            // A line break would end the answer early and turn the rest into the next one.
            Wire::Lines if secret.contains(&b'\n') => {
                Err(std::io::Error::other("an answer with a line break cannot reach polkit's helper"))
            }
            Wire::Lines => {
                writer.write_all(&secret).await?;
                writer.write_all(b"\n").await?;
                writer.flush().await
            }
        }
    }
}

/// Relays `frames` as events and writes each answer, until a verdict, a failure, the reply
/// timeout, or the [`Conversation`] being dropped. Frames arrive over a channel, not a read in the
/// `select!`, because a frame read is not cancel-safe.
async fn converse(
    mut frames: tokio::sync::mpsc::UnboundedReceiver<std::io::Result<shared::PamMessage>>,
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    wire: Wire,
    serial: u64,
    events: &Events,
    mut answers: Answers,
    reply_timeout: Duration,
) -> Exchange {
    let mut deadline = None;
    loop {
        tokio::select! {
            frame = frames.recv() => match frame {
                Some(Ok(shared::PamMessage::Outcome(outcome))) => return Exchange::Verdict(outcome),
                Some(Ok(shared::PamMessage::Response { .. })) => {
                    return Exchange::Failed(std::io::Error::other("the worker sent a Response, which is the Supervisor's to send"));
                }
                Some(Ok(message)) => {
                    if matches!(message, shared::PamMessage::Prompt { .. }) {
                        deadline = None;
                    }
                    let _ = events.send((serial, message));
                }
                Some(Err(err)) => return Exchange::Failed(err),
                None => return Exchange::Failed(std::io::Error::other("the conversation closed without a verdict")),
            },
            answer = answers.recv() => match answer {
                Some(secret) => {
                    if let Err(err) = wire.send(writer, secret).await {
                        return Exchange::Failed(err);
                    }
                    deadline = Some(tokio::time::Instant::now() + reply_timeout);
                }
                None => return Exchange::Cancelled,
            },
            () = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)), if deadline.is_some() => {
                return Exchange::Failed(std::io::Error::new(std::io::ErrorKind::TimedOut, "pam did not reply within the timeout"));
            }
        }
    }
}

/// [`converse`] over the worker's pipes, then reaps it. The SIGTERM lands while stdin is still
/// open, so a module waiting on an answer is killed rather than failed. A failed exchange carries
/// [`post_mortem`]'s account of how the worker died, because the reap already knows and the lock
/// screen otherwise reports an I/O error with no subject.
async fn converse_with_worker(
    mut child: tokio::process::Child,
    serial: u64,
    events: &Events,
    answers: Answers,
    frozen: &Notify,
    reply_timeout: Duration,
) -> Exchange {
    let mut stdin = child.stdin.take().expect("spawn_group_leader_stdio_piped always pipes stdin");
    let mut stdout = child.stdout.take().expect("spawn_group_leader_stdio_piped always pipes stdout");
    let (frames_tx, frames) = tokio::sync::mpsc::unbounded_channel();
    let reader = crate::task::spawn(async move {
        loop {
            let frame = shared::framing::read_json_frame(&mut stdout).await.map_err(std::io::Error::other);
            let last = !matches!(frame, Ok(shared::PamMessage::Prompt { .. } | shared::PamMessage::Message { .. }));
            if frames_tx.send(frame).is_err() || last {
                return;
            }
        }
    });
    let ended = {
        let mut exchange = pin!(converse(frames, &mut stdin, Wire::Framed, serial, events, answers, reply_timeout));
        loop {
            tokio::select! {
                ended = &mut exchange => break ended,
                // Unreaped until the exchange ends, so the pgid is still the worker's.
                () = frozen.notified() => if let Some(pid) = child.id()
                    && let Err(err) = signal_group_best_effort(Pid::from_raw(pid as i32), Signal::SIGSTOP)
                {
                    warn!("failed to freeze pam worker: {err}");
                }
            }
        }
    };
    let reaped = crate::process::reap_process_group(&mut child, crate::process::DEFAULT_REAP_GRACE).await;
    reader.abort();
    drop(stdin);
    if let Err(err) = &reaped {
        warn!("failed to reap pam worker: {err}");
    }
    match ended {
        // A worker that did not answer leaves the lock screen saying only "early eof" (the 2026-09-08
        // lockout had no other evidence), so log how it died, not just the on-screen error text.
        Exchange::Failed(err) if err.kind() == std::io::ErrorKind::TimedOut => {
            warn!("the worker timed out: {err}");
            Exchange::Failed(err)
        }
        Exchange::Failed(err) => {
            let post_mortem = post_mortem(&reaped);
            error!("pam worker exchange failed: {err}; the worker {post_mortem}");
            Exchange::Verdict(shared::PamOutcome::StartFailed(format!(
                "pam worker failed: {err}; the worker {post_mortem}"
            )))
        }
        other => other,
    }
}

/// The task's `Drop` backstop: reports once if dropped before [`Self::finish`].
///
/// The controller sets `authenticating` and only an outcome clears it; missing a send would create
/// a one-way latch, leaving the lock screen stuck until a VT switch. `UnboundedSender::send` is
/// synchronous, so `Drop::drop` can send while unwinding.
struct ReportOnDrop {
    pending: Option<(u64, Events)>,
}

impl ReportOnDrop {
    /// Sends the outcome this conversation owes, or nothing for a cancelled one. `label` names the
    /// caller because the two paths log under their own names.
    fn finish(&mut self, ended: Exchange, label: &str) {
        let outcome = match ended {
            Exchange::Verdict(outcome) => outcome,
            // A slow second factor is a retry, not a broken PAM stack: `StartFailed` tells the user to
            // repair it from a terminal.
            Exchange::Failed(err) if err.kind() == std::io::ErrorKind::TimedOut => {
                shared::PamOutcome::PamError("the module did not answer in time; try again".to_string())
            }
            Exchange::Failed(err) => shared::PamOutcome::StartFailed(err.to_string()),
            Exchange::Cancelled => {
                self.pending = None;
                return;
            }
        };
        if let Some((tag, tx)) = self.pending.take()
            && tx.send((tag, shared::PamMessage::Outcome(outcome))).is_err()
        {
            // A closed channel means `main.rs`'s loop is gone.
            warn!("{label}: the outcome channel is closed; dropping an authentication result");
        }
    }
}

impl Drop for ReportOnDrop {
    fn drop(&mut self) {
        if let Some((tag, tx)) = self.pending.take() {
            // Reached by a panic or a dropped future, not by any ordinary `.finish()` call: the
            // security decision this authentication owed was lost, not just delayed.
            error!("an authentication task ended without ever reporting a PAM outcome");
            let outcome =
                shared::PamOutcome::PamError("pam authentication task ended without reporting an outcome".to_string());
            let _ = tx.send((tag, shared::PamMessage::Outcome(outcome)));
        }
    }
}

/// Re-execs this binary as a PAM worker for `username` in `mode`.
fn spawn_worker(username: &str, mode: &str) -> std::io::Result<tokio::process::Child> {
    crate::process::spawn_group_leader_stdio_piped(
        SELF_EXE,
        &[],
        &[
            (WORKER_ENV.to_string(), "1".to_string()),
            (USERNAME_ENV.to_string(), username.to_string()),
            (MODE_ENV.to_string(), mode.to_string()),
        ],
    )
}

/// How the worker died, for a [`converse_with_worker`] that failed.
///
/// `reap_process_group` sends `SIGTERM` before waiting, so a live worker dies by our hand and
/// reports signal 15. That is not the ambiguity it looks like: this runs only when the pipe already
/// closed, which a live process does not do, so in practice the status is the worker's own.
fn post_mortem(reaped: &std::io::Result<std::process::ExitStatus>) -> String {
    match reaped {
        // The worker prints its own reason to the inherited stderr before exiting non-zero, so a code
        // here points at that line rather than telling the whole story.
        Ok(status) => crate::generation::classify_departure(*status).to_string(),
        Err(err) => format!("could not be reaped, so how it died is unknown: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::worker::write_frame;
    use super::*;
    use crate::capabilities::test_support::{poll_until, within};

    /// Upper bound for ordinary paths, never waited on in a passing run. Distinct from [`PAM_REPLY_TIMEOUT`].
    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    /// A frame as the worker writes it: 4-byte big-endian length, then JSON.
    fn frame_bytes(message: &shared::PamMessage) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, message).unwrap();
        bytes
    }

    /// A fake worker: `sh` printing `frames`, then running `then`.
    fn fake_worker(frames: &[shared::PamMessage], then: &str) -> tokio::process::Child {
        let octal: String = frames.iter().flat_map(frame_bytes).map(|byte| format!("\\{byte:03o}")).collect();
        let script = format!("printf '{octal}'; {then}");
        crate::process::spawn_group_leader_stdio_piped("sh", &crate::process::sh_args(&script), &[])
            .expect("failed to spawn the fake worker")
    }

    async fn with_worker(child: tokio::process::Child, timeout: Duration) -> (Exchange, Vec<shared::PamMessage>) {
        let (events, mut heard) = tokio::sync::mpsc::unbounded_channel();
        // Held so the exchange is never cancelled.
        let (_answer_tx, answers) = tokio::sync::mpsc::unbounded_channel();
        let ended = within(converse_with_worker(child, 7, &events, answers, &Notify::new(), timeout)).await;
        let mut seen = Vec::new();
        while let Ok((serial, message)) = heard.try_recv() {
            assert_eq!(serial, 7, "every frame carries the conversation's serial");
            seen.push(message);
        }
        (ended, seen)
    }

    fn verdict(ended: Exchange) -> shared::PamOutcome {
        match ended {
            Exchange::Verdict(outcome) => outcome,
            Exchange::Failed(err) => panic!("expected a verdict, got failure {err}"),
            Exchange::Cancelled => panic!("expected a verdict, got a cancel"),
        }
    }

    // Real libpam re-exec needs a real PAM stack; unit-test the wire protocol with a fake shell
    // worker instead.

    #[tokio::test]
    async fn the_worker_s_messages_are_relayed_and_its_outcome_ends_the_conversation() {
        let info = shared::PamMessage::Message { kind: shared::PamNoticeKind::Info, text: "Place your finger".into() };
        let child = fake_worker(&[info.clone(), shared::PamMessage::Outcome(shared::PamOutcome::Success)], "");
        let (ended, seen) = with_worker(child, TEST_TIMEOUT).await;
        assert_eq!(verdict(ended), shared::PamOutcome::Success);
        assert_eq!(seen, [info]);
    }

    #[tokio::test]
    async fn an_undecodable_frame_fails_and_the_worker_is_still_reaped() {
        let script = r#"printf '\000\000\000\004evil'; sleep 30"#;
        let child = crate::process::spawn_group_leader_stdio_piped("sh", &crate::process::sh_args(script), &[])
            .expect("failed to spawn the fake worker");
        let pid = child.id().expect("freshly spawned child has a pid");
        let (ended, _) = with_worker(child, TEST_TIMEOUT).await;
        assert!(matches!(verdict(ended), shared::PamOutcome::StartFailed(_)));
        assert!(crate::process::exited(&[pid]).await, "the worker (pid {pid}) should be reaped, not left sleeping");
    }

    /// A module that takes over the reply timeout to check a second factor is a retry, not a PAM
    /// stack that needs repair.
    #[tokio::test]
    async fn a_worker_slow_to_reply_after_an_answer_asks_for_a_retry() {
        let prompt = shared::PamMessage::Prompt { text: "Password:".into(), echo: false };
        let child = fake_worker(&[prompt], "sleep 30");
        let (events, mut heard) = tokio::sync::mpsc::unbounded_channel();
        let (answer_tx, answers) = tokio::sync::mpsc::unbounded_channel();
        let frozen = Notify::new();
        let exchange = converse_with_worker(child, 7, &events, answers, &frozen, Duration::from_millis(200));
        let answer = async {
            heard.recv().await.expect("the prompt reaches the controller");
            answer_tx.send(shared::Zeroizing::new(b"hunter2".to_vec())).unwrap();
            answer_tx
        };
        let (ended, answer_tx) = within(async { tokio::join!(exchange, answer) }).await;

        assert!(matches!(reported(ended), shared::PamMessage::Outcome(shared::PamOutcome::PamError(_))));
        drop(answer_tx);
    }

    /// What the controller hears once a conversation ended this way; polkit's helper has no worker.
    fn reported(ended: Exchange) -> shared::PamMessage {
        let (events, mut heard) = tokio::sync::mpsc::unbounded_channel();
        ReportOnDrop { pending: Some((7, events)) }.finish(ended, "test");
        heard.try_recv().expect("an outcome is owed").1
    }

    /// A frozen worker stays stopped, its pipes open, until the conversation is dropped, then dies.
    #[tokio::test]
    async fn a_frozen_worker_stops_until_the_conversation_is_dropped() {
        let child = crate::process::spawn_group_leader_stdio_piped("sleep", &["30".into()], &[]).unwrap();
        let pid = child.id().unwrap();
        let (events, _heard) = tokio::sync::mpsc::unbounded_channel();
        let (conversation, answers) = Conversation::detached();
        let frozen = conversation.frozen();
        let exchange =
            tokio::spawn(async move { converse_with_worker(child, 7, &events, answers, &frozen, TEST_TIMEOUT).await });
        conversation.freeze();
        let stat = format!("/proc/{pid}/stat");
        poll_until(|| std::fs::read_to_string(&stat).unwrap().contains(") T ").then_some(())).await;
        assert!(!exchange.is_finished());
        drop(conversation);
        assert!(matches!(within(exchange).await.unwrap(), Exchange::Cancelled));
        assert!(crate::process::exited(&[pid]).await);
    }

    /// The 2026-09-08 lockout: the worker vanished and "early eof" was the entire diagnosis.
    #[tokio::test]
    async fn a_worker_that_dies_without_answering_reports_how_it_died() {
        for (script, expected) in [("exit 3", "exited with code 3"), ("kill -KILL $$", "was killed by signal 9")] {
            let child = crate::process::spawn_group_leader_stdio_piped("sh", &crate::process::sh_args(script), &[])
                .expect("failed to spawn the fake worker");
            let (ended, _) = with_worker(child, TEST_TIMEOUT).await;
            let shared::PamOutcome::StartFailed(message) = verdict(ended) else { panic!("{script}: not StartFailed") };
            assert!(message.contains(expected), "`{script}` should report `{expected}`, got: {message}");
        }
    }

    /// A prompt waits for the user with no limit; once an answer is written, PAM owes a reply within
    /// the timeout, and info lines do not buy it more time.
    #[tokio::test(start_paused = true)]
    async fn the_reply_timeout_runs_only_after_an_answer_and_a_message_does_not_pause_it() {
        let (frames_tx, frames) = tokio::sync::mpsc::unbounded_channel();
        let (answer_tx, answers) = tokio::sync::mpsc::unbounded_channel();
        let (events, mut heard) = tokio::sync::mpsc::unbounded_channel();
        let timeout = Duration::from_secs(30);
        let mut writer = Vec::new();
        let task = async { converse(frames, &mut writer, Wire::Lines, 1, &events, answers, timeout).await };
        let driver = async {
            frames_tx.send(Ok(shared::PamMessage::Prompt { text: "Password:".into(), echo: false })).unwrap();
            tokio::time::sleep(timeout * 10).await;
            assert!(heard.try_recv().is_ok(), "the prompt reached the controller and is still waiting");
            answer_tx.send(shared::Zeroizing::new(b"hunter2".to_vec())).unwrap();
            for _ in 0..10 {
                tokio::time::sleep(timeout / 5).await;
                let line = shared::PamMessage::Message { kind: shared::PamNoticeKind::Info, text: "...".into() };
                if frames_tx.send(Ok(line)).is_err() {
                    break;
                }
            }
            std::future::pending::<()>().await
        };
        let ended = tokio::select! { ended = task => ended, () = driver => unreachable!() };
        assert!(matches!(&ended, Exchange::Failed(err) if err.kind() == std::io::ErrorKind::TimedOut));
        assert!(matches!(reported(ended), shared::PamMessage::Outcome(shared::PamOutcome::PamError(_))));
        assert_eq!(writer, b"hunter2\n");
    }

    /// Dropping the [`Conversation`] cancels without an answer and without a verdict.
    #[tokio::test]
    async fn dropping_the_conversation_cancels_without_writing_anything() {
        let (_frames_tx, frames) = tokio::sync::mpsc::unbounded_channel();
        let (answer_tx, answers) = tokio::sync::mpsc::unbounded_channel();
        let (events, _heard) = tokio::sync::mpsc::unbounded_channel();
        drop(answer_tx);
        let mut writer = Vec::new();
        let ended = within(converse(frames, &mut writer, Wire::Framed, 1, &events, answers, TEST_TIMEOUT)).await;
        assert!(matches!(ended, Exchange::Cancelled));
        assert!(writer.is_empty());
    }

    #[tokio::test]
    async fn an_answer_with_a_line_break_never_reaches_the_helper() {
        let mut writer = Vec::new();
        let sent = Wire::Lines.send(&mut writer, shared::Zeroizing::new(b"one\ntwo".to_vec())).await;
        assert!(sent.is_err());
        assert!(writer.is_empty());
    }

    #[test]
    fn username_for_names_the_passwd_entry_or_refuses() {
        assert_eq!(username_for(0).as_deref(), Ok("root"));
        assert!(username_for(UNMAPPED_UID).unwrap_err().contains("no passwd entry"));
    }

    /// Far above any login or `systemd-homed` range, so no passwd entry exists.
    const UNMAPPED_UID: u32 = 3_999_999_999;

    #[tokio::test]
    async fn a_conversation_that_cannot_start_reports_once_under_its_serial() {
        let (events, mut heard) = tokio::sync::mpsc::unbounded_channel();
        let _lock = start_lock_conversation(UNMAPPED_UID, PASSWORD, 7, events.clone());
        let _polkit = start_polkit_conversation(UNMAPPED_UID, "cookie".into(), 8, events);
        let mut serials = Vec::new();
        for _ in 0..2 {
            let (serial, message) = within(heard.recv()).await.expect("every conversation reports");
            serials.push(serial);
            assert!(
                matches!(&message, shared::PamMessage::Outcome(shared::PamOutcome::StartFailed(reason)) if reason.contains("no passwd entry")),
                "{message:?}"
            );
        }
        serials.sort();
        assert_eq!(serials, [7, 8]);
        assert!(within(heard.recv()).await.is_none(), "exactly one report each, then the tasks are gone");
    }

    #[tokio::test]
    async fn a_panicking_task_still_reports_a_fallback_outcome_via_the_drop_guard() {
        // `tokio::spawn` catches an FFI panic, but locals, including `ReportOnDrop`, still drop;
        // this pins that fallback send.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = tokio::spawn(async move {
            let _guard = ReportOnDrop { pending: Some((7, tx)) };
            panic!("simulated panic before the task's own explicit send");
        });
        assert!(handle.await.is_err(), "the task did panic");

        let (serial, message) = rx.try_recv().expect("the drop guard must still report a fallback outcome");
        assert!(matches!(message, shared::PamMessage::Outcome(shared::PamOutcome::PamError(_))));
        assert_eq!(serial, 7, "tagged with its serial, or the controller cannot place it");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_finished_or_cancelled_conversation_sends_no_fallback() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut guard = ReportOnDrop { pending: Some((7, tx.clone())) };
        guard.finish(Exchange::Verdict(shared::PamOutcome::Success), "test");
        drop(guard);
        assert_eq!(rx.try_recv(), Ok((7, shared::PamMessage::Outcome(shared::PamOutcome::Success))));
        let mut guard = ReportOnDrop { pending: Some((8, tx)) };
        guard.finish(Exchange::Cancelled, "test");
        drop(guard);
        assert!(rx.try_recv().is_err(), "a cancelled conversation owes nobody a verdict");
    }
}
