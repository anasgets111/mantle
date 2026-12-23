//! `mantle.outputs`: every connected screen, and changes to them that revert unless kept. ADR-0206
//! left display power to the config; a countdown has to outlive a Renderer crash, so this is here.

mod engine;
mod journal;
mod kept;
mod model;
mod wlr;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use shared::action::OutputsAction;
use shared::state::outputs::OutputsState;
use shared::warn;
use tokio::sync::mpsc::UnboundedSender;

use crate::capabilities::publish;
use crate::compositor::{CompositorKind, ReloadBell};
use engine::{Engine, Event, Screens};
pub use model::{Change, Head, Mode, Outcome};
use wlr::Wlr;

enum Message {
    Event(Event),
    /// The Supervisor is stopping: undo what is unconfirmed, then drop the sender.
    Stop(tokio::sync::oneshot::Sender<()>),
}

/// The compositor the engine drives. Everyone lists screens over the protocol; Hyprland, niri and sway
/// take changes over IPC, where those merge into the user's settings.
struct Live {
    wlr: Wlr,
    messages: Sender<Message>,
    compositor: Option<CompositorKind>,
}

impl Screens for Live {
    fn apply(&mut self, ticket: u64, heads: &[Head], changes: &[(String, Change)]) {
        let messages = self.messages.clone();
        let done = Box::new(move |outcome: Outcome| drop(messages.send(Message::Event(Event::Done(ticket, outcome)))));
        if !self.compositor.is_some_and(|kind| kind.backend().apply_outputs(heads, changes, done)) {
            self.wlr.apply(ticket, heads, changes);
        }
    }

    fn power(&mut self, name: &str, on: bool) {
        self.wlr.power(name, on);
    }

    fn power_all(&mut self, on: bool) -> bool {
        self.compositor.is_some_and(|kind| kind.backend().power_outputs(on))
    }

    fn read(&mut self) -> Option<std::io::Result<Vec<Head>>> {
        self.compositor?.backend().read_outputs()
    }

    fn announces_reload(&self) -> bool {
        self.compositor.is_some_and(|kind| kind.backend().announces_reload())
    }
}

/// In the runtime directory: a new login has nothing to undo.
fn journal_path() -> Option<PathBuf> {
    let name = journal::name(&crate::compositor::instance());
    shared::runtime_root().ok().map(|root| root.join(name))
}

/// Whether an earlier Supervisor left this compositor a change to undo or a screen turned off. Boot then
/// starts `outputs` before any config reads it.
pub fn left_behind() -> bool {
    journal_path().is_some_and(|path| path.exists())
}

pub struct OutputsController {
    state: Arc<Mutex<Option<OutputsState>>>,
    messages: Sender<Message>,
}

impl OutputsController {
    /// Runs on its own thread: connecting and Hyprland's reads block.
    pub fn new(compositor: Option<CompositorKind>, reloads: &ReloadBell, events: UnboundedSender<()>) -> Self {
        let state = Arc::new(Mutex::new(None));
        let (messages, inbox) = channel();
        let on_reload = messages.clone();
        reloads.answer(move || drop(on_reload.send(Message::Event(Event::Reloaded))));
        let controller = Self { state: Arc::clone(&state), messages: messages.clone() };
        std::thread::spawn(move || {
            let Some(journal) = journal_path() else { return warn!("no $XDG_RUNTIME_DIR; screen settings disabled") };
            let Some(wlr) = Wlr::connect(messages.clone()) else { return };
            let live = Live { wlr, messages, compositor };
            if let Some(dir) = journal.parent() {
                journal::sweep(dir, &journal, Path::new("/proc"));
            }
            let mut engine = Engine::new(live, journal, crate::compositor::instance(), Instant::now());
            let mut stopping = None;
            loop {
                // Never disconnected: the Wayland thread and `Live` hold senders as long as the process runs.
                let message = match engine.wait(Instant::now()) {
                    Some(wait) => inbox.recv_timeout(wait).ok(),
                    None => inbox.recv().ok(),
                };
                let now = Instant::now();
                match message {
                    Some(Message::Event(event)) => engine.handle(event, now),
                    Some(Message::Stop(done)) => {
                        engine.handle(Event::Action(OutputsAction::Revert), now);
                        stopping = Some(done);
                    }
                    None => engine.tick(now),
                }
                // A read that timed out took a while.
                publish(&state, &events, engine.state(Instant::now()));
                if engine.undone() {
                    drop(stopping.take());
                }
            }
        });
        controller
    }

    /// The state under its lock, `None` before the compositor listed its screens.
    pub fn snapshot(&self) -> MutexGuard<'_, Option<OutputsState>> {
        self.state.lock().expect("outputs state mutex poisoned")
    }

    /// The file `keep` writes.
    pub fn open(&self, path: PathBuf) {
        let _ = self.messages.send(Message::Event(Event::File(path)));
    }

    /// Undoes an unconfirmed change and waits until the screens show it, for 3 s at most.
    pub async fn stop(&self) {
        let (done, stopped) = tokio::sync::oneshot::channel();
        if self.messages.send(Message::Stop(done)).is_ok() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), stopped).await;
        }
    }
}

/// `mantle.outputs` action dispatch (ADR-0037).
pub fn dispatch(controller: &OutputsController, envelope: &shared::CommandEnvelope) {
    let Some(action) = crate::parse_action::<OutputsAction>(&envelope.params) else { return };
    let _ = controller.messages.send(Message::Event(Event::Action(action)));
}
