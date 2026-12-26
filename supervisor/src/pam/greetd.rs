//! greetd's socket, the third conversation beside the lock's worker and polkit's helper. greetd runs
//! PAM as root and answers one JSON request at a time (`greetd-ipc(7)`).
//!
//! Hand-written rather than the `greetd_ipc` crate: its `response: Option<String>` and its codec
//! leave the password in heap nothing scrubs.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::{Answers, Conversation, Events, Exchange, PAM_REPLY_TIMEOUT, ReportOnDrop};
use shared::{PamMessage, PamNoticeKind, PamOutcome, warn};

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Request<'a> {
    CreateSession {
        username: &'a str,
    },
    /// greetd fails PAM when an info or error line gets any `response`, even an empty one.
    PostAuthMessageResponse {
        #[serde(skip_serializing_if = "Option::is_none")]
        response: Option<&'a str>,
    },
    StartSession {
        cmd: &'a [String],
        env: &'a [String],
    },
    CancelSession,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Reply {
    Success,
    Error { error_type: String, description: String },
    AuthMessage { auth_message_type: Style, auth_message: String },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Style {
    Visible,
    Secret,
    Info,
    Error,
}

/// What a start came to: greetd accepted, or why not.
pub type Started = Result<(), String>;

enum Job {
    Login { user: String, serial: u64, events: Events, answers: Answers },
    Cancel,
    Start { cmd: Vec<String>, env: Vec<String>, started: UnboundedSender<Started> },
}

/// One task runs every job in order. greetd holds one login for all its connections, so a late
/// cancel from an abandoned login would otherwise end the next one.
pub struct Greetd(UnboundedSender<Job>);

impl Greetd {
    pub fn new(socket: PathBuf) -> Self {
        let (jobs, queue) = unbounded_channel();
        crate::task::spawn(serve(socket, queue));
        Self(jobs)
    }

    /// Dropping the [`Conversation`] abandons the login; the next login cancels it at greetd.
    pub fn login(&self, user: String, serial: u64, events: Events) -> Conversation {
        let (sender, answers) = unbounded_channel();
        let _ = self.0.send(Job::Login { user, serial, events, answers });
        Conversation { answers: sender, frozen: Default::default() }
    }

    pub fn cancel(&self) {
        let _ = self.0.send(Job::Cancel);
    }

    /// Starts the authenticated login's session, which greetd runs once its greeter exits.
    pub fn start_session(&self, cmd: Vec<String>, env: Vec<String>, started: UnboundedSender<Started>) {
        let _ = self.0.send(Job::Start { cmd, env, started });
    }
}

/// What greetd may hold. It keeps a login past an error, an accepted password and a lost greeter, and
/// refuses a second, so a cancel precedes every create.
enum Held {
    Login,
    /// One cancel, asked since the last create, does for every job until it is answered: greetd answers
    /// none while PAM waits for a finger.
    Cancelling(Asked),
    Nothing,
}

impl Held {
    /// Asks greetd to drop its login, without waiting for the answer.
    async fn cancel(&mut self, socket: &Path) -> std::io::Result<()> {
        if let Self::Login = self {
            *self = Self::Cancelling(exchange(UnixStream::connect(socket).await?, &Request::CancelSession, None)?);
        }
        Ok(())
    }

    /// [`Self::cancel`], then waits until greetd holds nothing. Its reply is not checked: cancelling a
    /// worker that already failed is itself an error.
    async fn clear(&mut self, socket: &Path) -> std::io::Result<()> {
        self.cancel(socket).await?;
        if let Self::Cancelling(asked) = self {
            let answered = tokio::time::timeout(PAM_REPLY_TIMEOUT, asked).await.map_err(|_| late())?;
            *self = if answered.is_ok() { Self::Nothing } else { Self::Login };
            answered?;
        }
        Ok(())
    }
}

fn late() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "greetd did not answer in time")
}

async fn serve(socket: PathBuf, mut queue: UnboundedReceiver<Job>) {
    // An earlier greeter may have left one.
    let mut held = Held::Login;
    while let Some(job) = queue.recv().await {
        match job {
            Job::Login { user, serial, events, answers } => {
                let mut guard = ReportOnDrop { pending: Some((serial, events.clone())) };
                let ended =
                    login(&socket, &mut held, &user, serial, &events, answers).await.unwrap_or_else(Exchange::Failed);
                guard.finish(ended, "greetd");
            }
            Job::Cancel => {
                if let Err(err) = held.cancel(&socket).await {
                    warn!("could not cancel the greetd login: {err}");
                }
            }
            Job::Start { cmd, env, started } => {
                let result = match request(&socket, &Request::StartSession { cmd: &cmd, env: &env }).await {
                    Ok(Reply::Success) => Ok(()),
                    Ok(Reply::Error { description, .. }) => Err(description),
                    Ok(Reply::AuthMessage { .. }) => Err("greetd asked a question instead of starting".to_string()),
                    Err(err) => Err(err.to_string()),
                };
                let _ = started.send(result);
            }
        }
    }
}

async fn login(
    socket: &Path,
    held: &mut Held,
    user: &str,
    serial: u64,
    events: &Events,
    mut answers: Answers,
) -> std::io::Result<Exchange> {
    tokio::select! {
        biased;
        // Abandoned, perhaps while it queued.
        None = answers.recv() => return Ok(Exchange::Cancelled),
        cleared = held.clear(socket) => cleared?,
    }
    *held = Held::Login;
    let create = Request::CreateSession { username: user };
    let mut asked = exchange(UnixStream::connect(socket).await?, &create, Some(PAM_REPLY_TIMEOUT))?;
    loop {
        let (stream, reply) = tokio::select! {
            biased;
            // Abandoned, which must not wait for a finger. Nothing answers before a prompt.
            None = answers.recv() => return Ok(Exchange::Cancelled),
            replied = asked => replied?,
        };
        let (style, text) = match reply {
            Reply::Success => return Ok(Exchange::Verdict(PamOutcome::Success)),
            Reply::Error { error_type, .. } if error_type == "auth_error" => {
                return Ok(Exchange::Verdict(PamOutcome::AuthFailed));
            }
            Reply::Error { description, .. } => return Ok(Exchange::Verdict(PamOutcome::PamError(description))),
            Reply::AuthMessage { auth_message_type, auth_message } => (auth_message_type, auth_message),
        };
        let echo = match style {
            Style::Visible => true,
            Style::Secret => false,
            Style::Info | Style::Error => {
                let kind = if matches!(style, Style::Info) { PamNoticeKind::Info } else { PamNoticeKind::Error };
                let _ = events.send((serial, PamMessage::Message { kind, text }));
                // Unbounded after either: pam_fprintd waits for a finger after its info line, and sends
                // each "try again" as an error while it still waits.
                asked = exchange(stream, &Request::PostAuthMessageResponse { response: None }, None)?;
                continue;
            }
        };
        let _ = events.send((serial, PamMessage::Prompt { text, echo }));
        let Some(secret) = answers.recv().await else { return Ok(Exchange::Cancelled) };
        let response =
            Some(std::str::from_utf8(&secret).map_err(|_| std::io::Error::other("the answer is not UTF-8"))?);
        asked = exchange(stream, &Request::PostAuthMessageResponse { response }, Some(PAM_REPLY_TIMEOUT))?;
    }
}

async fn request(socket: &Path, request: &Request<'_>) -> std::io::Result<Reply> {
    let stream = UnixStream::connect(socket).await?;
    Ok(exchange(stream, request, Some(PAM_REPLY_TIMEOUT))?.await?.1)
}

type Asked = Pin<Box<dyn Future<Output = std::io::Result<(UnixStream, Reply)>> + Send>>;

/// Sends one request; the future is its reply, or an error after `limit`. The socket stays open until
/// greetd replies even when nobody waits any more: greetd ends a login whose reply it cannot
/// deliver, and aborts if that login has failed by then.
fn exchange(mut stream: UnixStream, request: &Request<'_>, limit: Option<Duration>) -> std::io::Result<Asked> {
    let mut json = shared::framing::ScrubbingWriter(shared::SecureBuffer::with_capacity(256));
    serde_json::to_writer(&mut json, request).map_err(|_| std::io::Error::other("could not encode the request"))?;
    let (replied, reply) = tokio::sync::oneshot::channel();
    crate::task::spawn(async move {
        let reply = deliver(&mut stream, json.0).await;
        let _ = replied.send(reply.map(|reply| (stream, reply)));
    });
    Ok(Box::pin(async move {
        let reply = async { reply.await.unwrap_or_else(|_| Err(std::io::Error::other("the greetd request died"))) };
        let Some(limit) = limit else { return reply.await };
        tokio::time::timeout(limit, reply).await.map_err(|_| late())?
    }))
}

/// Each way a native-endian length and JSON. The serialized answer is scrubbed once it is written.
async fn deliver(stream: &mut UnixStream, json: shared::SecureBuffer) -> std::io::Result<Reply> {
    let len = json.expose_secret().len() as u32;
    stream.write_all(&len.to_ne_bytes()).await?;
    stream.write_all(json.expose_secret()).await?;
    drop(json);

    let mut len = [0; 4];
    stream.read_exact(&mut len).await?;
    let len = u32::from_ne_bytes(len) as usize;
    if len > shared::framing::SMALL_FRAME_LEN {
        return Err(std::io::Error::other(format!("greetd announced a {len}-byte reply")));
    }
    let mut reply = vec![0; len];
    stream.read_exact(&mut reply).await?;
    serde_json::from_slice(&reply).map_err(std::io::Error::other)
}

/// greetd's `server.rs` and `context.rs` as far as a greeter can tell them apart from `fakegreet`,
/// which forgives what greetd refuses: a login outlives an error and a closed connection, a second
/// `create_session` is refused, and an info line must be answered with no `response`.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};

    use super::*;

    /// Every request, in order, over all connections.
    pub(crate) type Requests = Arc<Mutex<Vec<Value>>>;

    /// Asks for a password (`right`), shows an info line, then asks an echo-on code (`9`). `nopasswd`
    /// is asked nothing, and `broken` finds PAM misconfigured.
    pub(crate) fn greetd(socket: &Path) -> Requests {
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let requests = Requests::default();
        let seen = Arc::clone(&requests);
        crate::task::spawn(async move {
            // The login's next step: 0 password, 1 info line, 2 code, 3 accepted, 4 failed.
            let step = Arc::new(Mutex::new(None));
            while let Ok((mut stream, _)) = listener.accept().await {
                let (seen, step) = (Arc::clone(&seen), Arc::clone(&step));
                crate::task::spawn(async move {
                    while let Ok(len) = stream.read_u32_le().await {
                        let mut body = vec![0; len as usize];
                        stream.read_exact(&mut body).await.unwrap();
                        let request: Value = serde_json::from_slice(&body).unwrap();
                        let reply = answer(&mut step.lock().unwrap(), &request).to_string();
                        seen.lock().unwrap().push(request);
                        stream.write_u32_le(reply.len() as u32).await.unwrap();
                        stream.write_all(reply.as_bytes()).await.unwrap();
                    }
                });
            }
        });
        requests
    }

    /// Ends the login behind the greeter's back.
    pub(crate) async fn forget(socket: &Path) {
        request(socket, &Request::CancelSession).await.unwrap();
    }

    fn answer(step: &mut Option<u8>, request: &Value) -> Value {
        let error = |kind: &str, why: &str| json!({ "type": "error", "error_type": kind, "description": why });
        *step = match (request["type"].as_str().unwrap(), *step) {
            ("cancel_session", _) => {
                *step = None;
                return json!({ "type": "success" });
            }
            ("create_session", None) if request["username"] == "broken" => return error("error", "no PAM service"),
            ("create_session", None) => Some(if request["username"] == "nopasswd" { 3 } else { 0 }),
            ("create_session", Some(_)) => return error("error", "a session is already being configured"),
            ("start_session", at) => {
                *step = None;
                return match at {
                    Some(3) => json!({ "type": "success" }),
                    Some(_) => error("error", "session is not ready"),
                    None => error("error", "no session active"),
                };
            }
            (_, Some(at @ 0..=2)) => {
                let expected = [json!("right"), Value::Null, json!("9")][at as usize].clone();
                let absent = at != 1 || request.get("response").is_none();
                Some(if request["response"] == expected && absent { at + 1 } else { 4 })
            }
            _ => return error("error", "no session under configuration"),
        };
        let ask = |style: &str, text: &str| json!({ "type": "auth_message", "auth_message_type": style, "auth_message": text });
        match *step {
            Some(0) => ask("secret", "Password: "),
            Some(1) => ask("info", "One more step"),
            Some(2) => ask("visible", "Code: "),
            Some(3) => json!({ "type": "success" }),
            _ => error("auth_error", "pam_authenticate: AUTH_ERR"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_reply_longer_than_a_small_frame_is_refused_before_it_is_read() {
        for (extra, accepted) in [(0, true), (1, false)] {
            let (greeter, mut greetd) = UnixStream::pair().unwrap();
            let len = shared::framing::SMALL_FRAME_LEN + extra;
            let mut reply = br#"{"type":"success"}"#.to_vec();
            reply.resize(len, b' ');
            let served = async {
                greetd.write_u32_le(len as u32).await.unwrap();
                let _ = greetd.write_all(&reply).await;
            };
            let asked = exchange(greeter, &Request::CancelSession, None).unwrap();
            let (reply, ()) = tokio::join!(asked, served);
            assert_eq!(reply.is_ok(), accepted, "{len} bytes");
        }
    }

    /// A greetd that answers what `answer` does and otherwise never replies, holding every socket open.
    fn stalling(socket: &Path, answer: fn(&str) -> Option<&'static str>) -> UnboundedReceiver<String> {
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let (seen, requests) = unbounded_channel();
        crate::task::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen = seen.clone();
                crate::task::spawn(async move {
                    while let Ok(len) = stream.read_u32_le().await {
                        let mut body = vec![0; len as usize];
                        stream.read_exact(&mut body).await.unwrap();
                        let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let kind = request["type"].as_str().unwrap();
                        seen.send(kind.to_string()).unwrap();
                        if let Some(reply) = answer(kind) {
                            stream.write_u32_le(reply.len() as u32).await.unwrap();
                            stream.write_all(reply.as_bytes()).await.unwrap();
                        }
                    }
                    let _ = seen.send("closed".into());
                });
            }
        });
        requests
    }

    #[tokio::test(start_paused = true)]
    async fn a_greetd_that_never_replies_fails_a_login_and_a_start() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("greetd.sock");
        let _requests = stalling(&socket, |_| None);
        let greetd = Greetd::new(socket);
        let (events, mut heard) = unbounded_channel();
        let _login = greetd.login("alice".into(), 1, events);
        let limit = PAM_REPLY_TIMEOUT * 2;
        let (_, outcome) = tokio::time::timeout(limit, heard.recv()).await.expect("the login fails").unwrap();
        assert!(matches!(outcome, PamMessage::Outcome(PamOutcome::PamError(_))), "{outcome:?}");
        let (started_tx, mut started) = unbounded_channel();
        greetd.start_session(vec![], vec![], started_tx);
        let started = tokio::time::timeout(limit, started.recv()).await.expect("the start fails").unwrap();
        assert_eq!(started, Err("greetd did not answer in time".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn abandoning_a_login_that_waits_for_a_finger_frees_the_next_job_and_keeps_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("greetd.sock");
        let mut requests = stalling(&socket, |kind| match kind {
            "create_session" => {
                Some(r#"{"type":"auth_message","auth_message_type":"info","auth_message":"Touch the reader"}"#)
            }
            "cancel_session" => Some(r#"{"type":"success"}"#),
            _ => None,
        });
        let greetd = Greetd::new(socket);
        let (events, mut heard) = unbounded_channel();
        let login = greetd.login("alice".into(), 1, events);
        assert!(matches!(heard.recv().await, Some((1, PamMessage::Message { .. }))));
        let mut seen = Vec::new();
        while seen.last().is_none_or(|kind| kind != "post_auth_message_response") {
            seen.push(requests.recv().await.unwrap());
        }
        assert!(tokio::time::timeout(PAM_REPLY_TIMEOUT * 4, heard.recv()).await.is_err(), "a finger may take long");

        drop(login);
        greetd.cancel();
        let next =
            tokio::time::timeout(PAM_REPLY_TIMEOUT / 2, requests.recv()).await.expect("nothing queues behind it");
        assert_eq!(next.unwrap(), "cancel_session", "not a closed socket, which can end greetd");
    }
}
