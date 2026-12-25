//! Wayland selection for plain-field copy and bounded paste into either field kind.

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use shared::{Zeroize, Zeroizing};
use smithay_client_toolkit::data_device_manager::data_device::{DataDevice, DataDeviceHandler};
use smithay_client_toolkit::data_device_manager::data_offer::{DataOfferHandler, DragOffer};
use smithay_client_toolkit::data_device_manager::data_source::{CopyPasteSource, DataSourceHandler};
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, ReadPipe, WritePipe};
use wayland_client::protocol::wl_data_device::WlDataDevice;
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::wl_data_source::WlDataSource;
use wayland_client::protocol::wl_surface::WlSurface;

use super::*;

pub(super) const MIME: &str = "text/plain;charset=utf-8";
pub(super) const FALLBACK_MIME: &str = "text/plain";
pub(super) const MAX_TEXT_BYTES: usize = 64 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_WRITERS: usize = 4;

/// The seat's `wl_data_device` and every transfer through it: copies and the drag this client
/// offers, the paste being read, and a drag hovering or dropped on a shell surface.
pub(in crate::wayland) struct Transfer {
    pub(in crate::wayland) manager: Option<DataDeviceManagerState>,
    pub(in crate::wayland) device: Option<DataDevice>,
    /// The seat `device` belongs to.
    pub(super) device_seat: Option<wl_seat::WlSeat>,
    sources: Vec<ClipboardSource>,
    writers: Arc<AtomicUsize>,
    pub(super) paste: Option<PendingPaste>,
    pub(super) drag_over: Option<super::DragOver>,
    pub(super) pending_drop: Option<super::PendingDrop>,
    pub(super) drag_out_armed: Option<super::ArmedDragOut>,
    pub(super) drag_out: Option<super::DragOut>,
    /// The serial of the last `xdg_popup.grab`.
    pub(in crate::wayland) popup_grab_serial: Option<u32>,
}

impl Transfer {
    pub(in crate::wayland) fn bind(globals: &GlobalList, qh: &QueueHandle<App>) -> Self {
        Self {
            manager: DataDeviceManagerState::bind(globals, qh).ok(),
            device: None,
            device_seat: None,
            sources: Vec::new(),
            writers: Arc::new(AtomicUsize::new(0)),
            paste: None,
            drag_over: None,
            pending_drop: None,
            drag_out_armed: None,
            drag_out: None,
            popup_grab_serial: None,
        }
    }
}

pub(in crate::wayland) struct ClipboardSource {
    source: CopyPasteSource,
    text: Arc<str>,
}

#[derive(Clone, PartialEq, Eq)]
enum PasteTarget {
    Plain { surface_id: String, id: layout::scene::NodeId },
    Masked(FocusedField),
}

pub(in crate::wayland) struct PendingPaste {
    target: PasteTarget,
    edits: u64,
    offer: wayland_client::protocol::wl_data_offer::WlDataOffer,
    result: std::sync::mpsc::Receiver<Option<Zeroizing<Vec<u8>>>>,
}

/// Up to [`MAX_TEXT_BYTES`] from `pipe` within [`IO_TIMEOUT`], `None` past either; paste and drop both read
/// another client's offer through it.
pub(super) fn read_bounded(mut pipe: ReadPipe) -> Option<shared::SecureBuffer> {
    use std::os::fd::AsFd;
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut bytes = shared::SecureBuffer::new();
    let mut chunk = Zeroizing::new([0u8; 4096]);
    loop {
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return None;
        }
        let mut fds = [nix::poll::PollFd::new(pipe.as_fd(), nix::poll::PollFlags::POLLIN)];
        if nix::poll::poll(&mut fds, crate::wake::poll_timeout(timeout)).ok()? == 0 {
            return None;
        }
        let n = pipe.read(&mut chunk[..]).ok()?;
        if n == 0 {
            return Some(bytes);
        }
        if bytes.len() + n > MAX_TEXT_BYTES {
            return None;
        }
        bytes.push_bytes(&chunk[..n]);
        chunk.zeroize();
    }
}

/// The offered text, refused whole for a control character; a `multiline` field takes newlines, as `\n`.
fn read_offer(pipe: ReadPipe, multiline: bool) -> Option<Zeroizing<Vec<u8>>> {
    let mut bytes = read_bounded(pipe)?;
    let text = std::str::from_utf8(bytes.expose_secret()).ok()?;
    let text = if multiline { crate::lua::focus::normalize_newlines(text) } else { text.into() };
    let result = (!crate::lua::focus::refuses(&text, multiline)).then(|| Zeroizing::new(text.as_bytes().to_vec()));
    drop(text);
    bytes.zeroize();
    result
}

/// A paste lands on the field it was asked for, unless that field was edited, moved its caret,
/// changed mask or lost focus since: `asked` and `now` are `App::field_edits`, which counts those.
fn paste_lands(
    target: &PasteTarget,
    (asked, now): (u64, u64),
    secure: Option<&FocusedField>,
    plain: Option<&FocusedTextField>,
) -> bool {
    asked == now
        && match target {
            PasteTarget::Masked(field) => secure == Some(field),
            PasteTarget::Plain { surface_id, id } => plain.is_some_and(|f| f.surface_id == *surface_id && f.id == *id),
        }
}

fn selected_text(field: &FocusedTextField) -> Option<Arc<str>> {
    let (a, b) = field.selection;
    let (from, to) = (a.min(b), a.max(b));
    (from < to).then(|| Arc::from(&field.buffer[from..to]))
}

fn write_copy(mut fd: WritePipe, text: Arc<str>) {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use std::os::fd::AsFd;
    let Ok(flags) = fcntl(&fd, FcntlArg::F_GETFL) else { return };
    if fcntl(&fd, FcntlArg::F_SETFL(OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK)).is_err() {
        return;
    }
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut remaining = text.as_bytes();
    while !remaining.is_empty() {
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return;
        }
        let mut fds = [nix::poll::PollFd::new(fd.as_fd(), nix::poll::PollFlags::POLLOUT)];
        if nix::poll::poll(&mut fds, crate::wake::poll_timeout(timeout)).ok() != Some(1) {
            return;
        }
        match fd.write(&remaining[..remaining.len().min(4096)]) {
            Ok(0) | Err(_) => return,
            Ok(n) => remaining = &remaining[n..],
        }
    }
}

fn claim_writer(active: &AtomicUsize) -> bool {
    active.try_update(Ordering::AcqRel, Ordering::Acquire, |count| (count < MAX_WRITERS).then_some(count + 1)).is_ok()
}

impl App {
    /// Writes `text` to another client on its own thread; past [`MAX_WRITERS`] the pipe just closes.
    pub(super) fn write_to(&self, fd: WritePipe, text: Arc<str>) {
        if !claim_writer(&self.transfer.writers) {
            return;
        }
        // A failed spawn drops the closure, and the permit with it.
        let permit = std::mem::DropGuard::new(Arc::clone(&self.transfer.writers), |active| {
            active.fetch_sub(1, Ordering::AcqRel);
        });
        let _ = std::thread::Builder::new().name("mantle-copy".into()).spawn(move || {
            let _permit = permit;
            write_copy(fd, text);
        });
    }

    /// Whether the selection reached the clipboard.
    pub(super) fn copy_selection(&mut self, serial: u32) -> bool {
        if self.focus.secure.is_some() {
            return false;
        }
        let Some(field) = self.focus.text_field.as_ref().filter(|field| self.text_field_takes_keys(field)) else {
            return false;
        };
        let Some(text) = selected_text(field) else { return false };
        let (Some(manager), Some(device)) = (&self.transfer.manager, &self.transfer.device) else { return false };
        let source = manager.create_copy_paste_source(&self.queue_handle, [MIME, FALLBACK_MIME]);
        source.set_selection(device, serial);
        self.transfer.sources.push(ClipboardSource { source, text });
        true
    }

    /// Ctrl+X: the copy, then one erase of the selection, so one undo step and one `on_change`.
    pub(super) fn cut_selection(&mut self, serial: u32) {
        if self.copy_selection(serial) {
            self.apply_plain_action_inner(
                super::keyboard::KeyAction::Erase(super::keyboard::Motion::Left),
                None,
                false,
            );
        }
    }

    pub(super) fn start_paste(&mut self) {
        if self.transfer.paste.is_some() {
            return;
        }
        let target = if let Some(field) = self.focus.secure.as_ref().filter(|_| self.secure_field_takes_keys()) {
            PasteTarget::Masked((**field).clone())
        } else if let Some(field) = self.focus.text_field.as_ref().filter(|field| self.text_field_takes_keys(field)) {
            PasteTarget::Plain { surface_id: field.surface_id.clone(), id: field.id }
        } else {
            return;
        };
        let Some(device) = &self.transfer.device else { return };
        let Some(offer) = device.data().selection_offer() else { return };
        let mime = offer.with_mime_types(|types| {
            [MIME, FALLBACK_MIME]
                .into_iter()
                .find(|mime| types.iter().any(|offered| offered == mime))
                .map(str::to_owned)
        });
        let Some(mime) = mime else { return };
        let multiline = match &target {
            PasteTarget::Plain { surface_id, id } => self.field_multiline(surface_id, *id).is_some(),
            PasteTarget::Masked(_) => false,
        };
        let Ok(pipe) = offer.receive(mime) else { return };
        // Best effort: the event loop's flush sends what a full socket refused, and ends the shell on a dead one.
        let _ = self.conn.flush();
        let (tx, rx) = std::sync::mpsc::channel();
        let waker = self.waker.clone();
        if std::thread::Builder::new()
            .name("mantle-paste".into())
            .spawn(move || {
                let _ = tx.send(read_offer(pipe, multiline));
                waker.wake();
            })
            .is_err()
        {
            return;
        }
        self.transfer.paste =
            Some(PendingPaste { target, edits: self.field_edits, offer: offer.inner().clone(), result: rx });
    }

    pub(in crate::wayland) fn finish_paste(&mut self) {
        if self.transfer.paste.is_none() {
            return;
        }
        self.prune_secure_focus();
        self.prune_text_field_focus();
        let Some(paste) = &self.transfer.paste else { return };
        let Ok(result) = paste.result.try_recv() else { return };
        let Some(paste) = self.transfer.paste.take() else { return };
        let offer_current = self
            .transfer
            .device
            .as_ref()
            .and_then(|device| device.data().selection_offer())
            .is_some_and(|offer| offer.inner() == &paste.offer);
        let (secure, plain) = (self.focus.secure.as_deref(), self.focus.text_field.as_ref());
        if !offer_current || !paste_lands(&paste.target, (paste.edits, self.field_edits), secure, plain) {
            return;
        }
        let Some(bytes) = result else { return };
        let Ok(text) = std::str::from_utf8(&bytes) else { return };
        if text.is_empty() {
            return;
        }
        match paste.target {
            PasteTarget::Masked(_) if self.secure_field_takes_keys() => {
                self.push_secure_text(text);
                self.mark_focused_secure_submit_changed();
            }
            PasteTarget::Plain { .. }
                if self.focus.text_field.as_ref().is_some_and(|field| self.text_field_takes_keys(field)) =>
            {
                self.apply_plain_action_inner(super::keyboard::KeyAction::Append(text), None, false);
            }
            _ => {}
        }
    }
}

impl DataDeviceHandler for App {
    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, x: f64, y: f64, surface: &WlSurface) {
        self.drag_moved(Some(surface), (x, y));
    }
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {
        self.drag_left();
    }
    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, x: f64, y: f64) {
        self.drag_moved(None, (x, y));
    }
    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {
        self.drag_dropped();
    }
}

impl DataOfferHandler for App {
    fn source_actions(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &mut DragOffer, _: DndAction) {}
    fn selected_action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &mut DragOffer, _: DndAction) {}
}

impl DataSourceHandler for App {
    fn accept_mime(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: Option<String>) {}
    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &WlDataSource,
        mime: String,
        fd: WritePipe,
    ) {
        if self.is_drag_out(source) {
            return self.send_drag_out(&mime, fd);
        }
        if mime != MIME && mime != FALLBACK_MIME {
            return;
        }
        let Some(copy) = self.transfer.sources.iter().find(|copy| copy.source.inner() == source) else { return };
        self.write_to(fd, Arc::clone(&copy.text));
    }
    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self.is_drag_out(source) {
            return self.drag_out_event(Some(super::pointer::DragResult::Cancelled));
        }
        self.transfer.sources.retain(|copy| copy.source.inner() != source);
    }
    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self.is_drag_out(source) {
            self.drag_out_event(None);
        }
    }
    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self.is_drag_out(source) {
            self.drag_out_event(Some(super::pointer::DragResult::Dropped));
        }
    }
    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: DndAction) {}
}

#[cfg(test)]
mod tests {
    use wayland_client::{EventQueue, Proxy};

    use super::super::keyboard::{ControlKind, FocusedControl};
    use super::*;
    use crate::wayland::test_support::MockWayland;

    fn offered(bytes: &[u8], multiline: bool) -> Option<Zeroizing<Vec<u8>>> {
        let (read, write) = nix::unistd::pipe().unwrap();
        let data = bytes.to_vec();
        let writer = std::thread::spawn(move || {
            let mut file = std::fs::File::from(write);
            let _ = file.write_all(&data);
        });
        let result = read_offer(ReadPipe::from(read), multiline);
        writer.join().unwrap();
        result
    }

    #[test]
    fn paste_accepts_bounded_utf8_and_rejects_invalid_or_multiline_data() {
        assert_eq!(offered("héllo".as_bytes(), false).as_ref().map(|bytes| bytes.as_slice()), Some("héllo".as_bytes()));
        assert!(offered(&[0xff], false).is_none());
        assert!(offered(b"line\nnext", false).is_none());
        assert!(offered(&vec![b'a'; MAX_TEXT_BYTES + 1], false).is_none());
        // A multiline field keeps its newlines as LF and still refuses other controls.
        assert_eq!(offered(b"one\r\ntwo\rthree\n", true).unwrap().as_slice(), b"one\ntwo\nthree\n");
        assert!(offered(b"tab\there", true).is_none());
        assert!(offered(b"line\r\nnext", false).is_none());
    }

    /// A source that never closes its end is given up on, so a drop or paste never waits past 3 s.
    #[test]
    fn a_read_gives_up_at_the_timeout() {
        let (read, write) = nix::unistd::pipe().unwrap();
        let started = Instant::now();
        assert!(read_bounded(ReadPipe::from(read)).is_none());
        assert!(started.elapsed() >= IO_TIMEOUT);
        drop(write);
    }

    #[test]
    fn copy_writer_slots_are_bounded() {
        let active = AtomicUsize::new(0);
        for _ in 0..MAX_WRITERS {
            assert!(claim_writer(&active));
        }
        assert!(!claim_writer(&active));
        active.fetch_sub(1, Ordering::AcqRel);
        assert!(claim_writer(&active));
    }

    const PASTE_CONFIG: &str = r#"
        local function prompt(id, child)
            return panel { id = id, layer = "top", output = "active", width = 200, height = 80,
                keyboard_interactivity = "on_demand", child = child }
        end
        return {
            prompt("lock", textfield { secure_submit = { capability = "lock", action = "authenticate" } }),
            prompt("polkit", textfield { secure_submit = { capability = "polkit", action = "authenticate" } }),
            prompt("search", textfield { width = 100, autofocus = true, on_change = function() end }),
        }
    "#;

    /// A wire `App` whose seat has a data device holding a selection.
    fn paste_app() -> (App, tempfile::TempDir, EventQueue<App>, MockWayland) {
        let (mut app, dir, mut queue, mock) = App::test_app_with_wire(PASTE_CONFIG);
        let seat = app.seat_state.seats().next().unwrap();
        app.transfer.device = app.transfer.manager.as_ref().map(|m| m.get_data_device(&queue.handle(), &seat));
        offer_selection(&mut app, &mut queue, &mock, 0xff00_0000);
        (app, dir, queue, mock)
    }

    /// The compositor announcing a new selection as offer `id`, from the server's id range.
    fn offer_selection(app: &mut App, queue: &mut EventQueue<App>, mock: &MockWayland, id: u32) {
        let device = app.transfer.device.as_ref().unwrap().inner().id().protocol_id();
        mock.send(device, 0, &id.to_ne_bytes()); // wl_data_device.data_offer
        mock.send(device, 5, &id.to_ne_bytes()); // wl_data_device.selection
        queue.roundtrip(app).unwrap();
        let current = app.transfer.device.as_ref().unwrap().data().selection_offer();
        assert_eq!(current.map(|offer| offer.inner().id().protocol_id()), Some(id));
    }

    fn arm_on(app: &mut App, surface_id: &str) -> FocusedField {
        app.focus_secure_submit(None);
        app.focus.keyboard = Some(surface_id.to_string());
        let scope = app.keyboard_focus_scope();
        app.arm_secure_focus_if_the_scope_now_declares_one(&scope);
        (**app.focus.secure.as_ref().unwrap()).clone()
    }

    /// `text` read from the current selection for `target`, as `start_paste` leaves it.
    fn pending(app: &mut App, target: PasteTarget, text: &str) {
        let offer = app.transfer.device.as_ref().unwrap().data().selection_offer().unwrap().inner().clone();
        let (tx, result) = std::sync::mpsc::channel();
        tx.send(Some(Zeroizing::new(text.as_bytes().to_vec()))).unwrap();
        app.transfer.paste = Some(PendingPaste { target, edits: app.field_edits, offer, result });
    }

    fn secure_len(app: &App) -> usize {
        app.focus.secure.as_ref().unwrap().typed().grapheme_count()
    }

    #[test]
    fn a_paste_reaches_only_the_secure_field_it_was_read_for_from_the_current_selection() {
        let (mut app, _dir, mut queue, mock) = paste_app();
        let polkit = arm_on(&mut app, "polkit");
        let lock = arm_on(&mut app, "lock");

        pending(&mut app, PasteTarget::Masked(lock.clone()), "pw");
        app.finish_paste();
        assert!(app.transfer.paste.is_none());
        assert!(app.focus.secure.as_ref().unwrap().typed().expose_secret() == b"pw", "the paste landed whole");

        pending(&mut app, PasteTarget::Masked(polkit), "x");
        app.finish_paste();
        assert_eq!(secure_len(&app), 2, "a paste read for the polkit field must not land in the lock field");

        pending(&mut app, PasteTarget::Masked(lock.clone()), "x");
        offer_selection(&mut app, &mut queue, &mock, 0xff00_0001);
        app.finish_paste();
        assert!(app.transfer.paste.is_none());
        assert_eq!(secure_len(&app), 2, "a selection replaced since the read is not what was pasted");

        // A focused button holds the keys against a paste as against typing.
        let root = app.client.scene().surface("lock").unwrap().id;
        app.set_control_focus(Some(FocusedControl { surface_id: "lock".into(), id: root, kind: ControlKind::Button }));
        pending(&mut app, PasteTarget::Masked(lock), "x");
        app.finish_paste();
        assert_eq!(secure_len(&app), 2, "a paste must not reach a field a focused button holds the keys from");
    }

    /// A copy is offered as a source the compositor reads until it cancels it, and Ctrl+V starts a
    /// read of the current selection.
    #[test]
    fn a_copy_serves_reads_until_cancelled_and_a_paste_starts_a_read() {
        let (mut app, _dir, mut queue, mock) = paste_app();
        app.focus.keyboard = Some("search".to_string());
        let scope = app.keyboard_focus_scope();
        app.arm_autofocus_if_unfocused(&scope);
        app.focus.text_field.as_mut().unwrap().buffer = "hi".into();
        assert!(!app.copy_selection(1), "nothing selected");
        app.focus.text_field.as_mut().unwrap().selection = (0, 2);
        assert!(app.copy_selection(1));
        let source = app.transfer.sources[0].source.inner().clone();

        let (conn, qh) = (app.conn.clone(), queue.handle());
        let (read, write) = nix::unistd::pipe().unwrap();
        DataSourceHandler::send_request(&mut app, &conn, &qh, &source, MIME.into(), WritePipe::from(write));
        assert_eq!(read_bounded(ReadPipe::from(read)).unwrap().expose_secret(), b"hi");
        DataSourceHandler::cancelled(&mut app, &conn, &qh, &source);
        assert!(app.transfer.sources.is_empty());

        // wl_data_offer.offer("text/plain"): a length with the NUL, then the bytes padded to 4.
        mock.send(0xff00_0000, 0, &[&11u32.to_ne_bytes()[..], b"text/plain\0\0"].concat());
        queue.roundtrip(&mut app).unwrap();
        app.start_paste();
        assert!(app.transfer.paste.is_some());
        app.keyboard_lost();
        assert!(app.transfer.paste.is_none(), "the paste's target lost focus with the keyboard");
    }

    #[test]
    fn a_paste_reaches_a_plain_field_only_while_its_surface_holds_the_keyboard() {
        let (mut app, _dir, _queue, _mock) = paste_app();
        app.focus.keyboard = Some("search".to_string());
        let scope = app.keyboard_focus_scope();
        app.arm_autofocus_if_unfocused(&scope);
        let field = app.focus.text_field.as_ref().unwrap();
        let target = PasteTarget::Plain { surface_id: field.surface_id.clone(), id: field.id };

        pending(&mut app, target.clone(), "hi");
        app.finish_paste();
        assert_eq!(app.focus.text_field.as_ref().unwrap().buffer, "hi");

        // The field keeps its draft off the keyboard (ADR-0108), and takes no paste there.
        app.focus.keyboard = Some("lock".to_string());
        pending(&mut app, target, "!");
        app.finish_paste();
        assert!(app.transfer.paste.is_none());
        assert_eq!(app.focus.text_field.as_ref().unwrap().buffer, "hi");
    }
}
