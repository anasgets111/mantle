//! Drags out of the shell: a left press on an `on_drag_out` node that moves [`THRESHOLD`] offers what
//! the handler returns to other clients. The drop side is in `drop`.

use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use mlua::Table;
use shared::debug;
use smithay_client_toolkit::data_device_manager::WritePipe;
use smithay_client_toolkit::data_device_manager::data_source::DragSource;
use smithay_client_toolkit::dispatch2::Dispatch2;
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::wl_data_source::WlDataSource;

use super::super::clipboard::{FALLBACK_MIME, MAX_TEXT_BYTES, MIME};
use super::drop::{MAX_URIS, URI_LIST, well_formed};
use super::target::PressTarget;
use super::*;
use crate::wayland::surface::{DragPicture, TrackedRole};

/// How far, in logical px, a press moves before it is a drag out and no click, and a finger before it
/// scrolls or drags: GTK's default.
pub(super) const THRESHOLD: f64 = 8.0;
/// How long a receiver may take to finish after the drop.
const FINISH_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the picture's next frame may take while the button is held: 18 refreshes at 60 Hz.
const HELD_TIMEOUT: Duration = Duration::from_millis(300);

/// A left press on an `on_drag_out` node, until it moves far enough or ends.
pub(in crate::wayland) struct ArmedDragOut {
    pub(super) surface_id: String,
    pub(super) serial: u32,
    pub(super) at: (f64, f64),
    pub(super) target: PressTarget,
}

/// What `on_drag_out` returned. The caps are `on_drop`'s, and a payload within them fits a pipe, so
/// a receiver slow to read never gets a cut one.
struct Offer {
    uris: Option<Arc<str>>,
    text: Option<Arc<str>>,
    picture: bool,
    on_end: Option<Function>,
}

/// The drag this client started. The node and a reload may go; this stays until the drag ends.
pub(in crate::wayland) struct DragOut {
    /// Every `start_drag` tried, at most one of them running.
    sources: Vec<DragSource>,
    offer: Offer,
    picture: Option<DragPicture>,
    surface_id: String,
    origin: wl_surface::WlSurface,
    /// The untried serial that opened the grabbing popup this drag leaves.
    popup_serial: Option<u32>,
    /// The finger that drags. The compositor may go on reporting its motion.
    finger: Option<i32>,
    /// The compositor has handled `start_drag`; motion before this may only be in flight.
    handled: Arc<AtomicBool>,
    /// The pointer left the surface, so the compositor took the drag.
    taken: bool,
    /// Set by the drop: when to stop waiting for the receiver.
    deadline: Option<Instant>,
    /// Hyprland said `finished` with no drop, as it does whenever a client discards the offer: when to
    /// take the button for released.
    let_go: Option<Instant>,
}

/// What `on_end` hears.
pub(in crate::wayland::input) enum DragResult {
    Dropped,
    Cancelled,
}

/// `wl_display.sync` answered.
struct Handled(Arc<AtomicBool>);

impl Dispatch2<WlCallback, App> for Handled {
    fn event(&self, _: &mut App, _: &WlCallback, _: wl_callback::Event, _: &Connection, _: &QueueHandle<App>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// The picture's frame came: Hyprland draws it only while the button is held.
struct StillHeld;

impl Dispatch2<WlCallback, App> for StillHeld {
    fn event(&self, app: &mut App, _: &WlCallback, _: wl_callback::Event, _: &Connection, _: &QueueHandle<App>) {
        if let Some(drag) = &mut app.transfer.drag_out {
            drag.let_go = None;
        }
    }
}

pub(super) fn on_drag_out(node: &layout::ResolvedNode) -> Option<Function> {
    pointer::on_drag_out.read(&node.properties).ok().flatten()
}

impl Offer {
    fn read(table: &Table) -> Result<Self, String> {
        crate::lua::marshal::only_keys(table, &["files", "uris", "text", "picture", "on_end"])?;
        fn field<T: mlua::FromLua>(table: &Table, key: &str) -> Result<Option<T>, String> {
            table.get(key).map_err(|err| format!("`{key}`: {err}"))
        }
        let files: Vec<mlua::LuaString> = field(table, "files")?.unwrap_or_default();
        let mut uris = Vec::with_capacity(files.len());
        for path in &files {
            let bytes = path.as_bytes();
            if !bytes.starts_with(b"/") || bytes.contains(&0) {
                return Err(format!("`files` takes absolute paths, got {:?}", path.to_string_lossy()));
            }
            uris.push(crate::image::thumbnails::file_uri(Path::new(std::ffi::OsStr::from_bytes(&bytes))));
        }
        for uri in field::<Vec<String>>(table, "uris")?.unwrap_or_default() {
            if !well_formed(&uri) {
                return Err(format!("`uris` takes URIs with a scheme and no spaces, got {uri:?}"));
            }
            uris.push(uri);
        }
        if uris.len() > MAX_URIS {
            return Err(format!("{} files and URIs; a drag carries at most {MAX_URIS}", uris.len()));
        }
        // RFC 2483: every line ends in CRLF.
        let uris: String = uris.into_iter().map(|uri| uri + "\r\n").collect();
        let text: String = field(table, "text")?.unwrap_or_default();
        for (what, bytes) in [("the files and URIs", uris.len()), ("`text`", text.len())] {
            if bytes > MAX_TEXT_BYTES {
                return Err(format!("{what}: {bytes} bytes; a drag carries at most {MAX_TEXT_BYTES}"));
            }
        }
        if uris.is_empty() && text.is_empty() {
            return Err("no `files`, `uris` or `text` to drag; return nil for no drag".into());
        }
        let picture = match table.get("picture") {
            Ok(Value::Nil) => true,
            Ok(Value::Boolean(on)) => on,
            _ => return Err("`picture` must be a boolean".into()),
        };
        let filled = |data: String| (!data.is_empty()).then(|| data.into());
        Ok(Self { uris: filled(uris), text: filled(text), picture, on_end: field(table, "on_end")? })
    }

    fn ended(&self, surface_id: &str, result: DragResult) {
        let result = match result {
            DragResult::Dropped => "dropped",
            DragResult::Cancelled => "cancelled",
        };
        if let Some(on_end) = &self.on_end {
            call_logged(on_end, result, format_args!("{surface_id}: on_drag_out's on_end"));
        }
    }

    fn mimes(&self) -> Vec<&'static str> {
        let text = self.text.iter().flat_map(|_| [MIME, FALLBACK_MIME]);
        self.uris.iter().map(|_| URI_LIST).chain(text).collect()
    }
}

impl App {
    /// Motion with the button held; `true` once this press became a drag.
    pub(super) fn try_drag_out(&mut self, index: usize, position: (f64, f64)) -> bool {
        let far = |armed: &mut ArmedDragOut| {
            armed.surface_id == self.surfaces[index].surface_id
                && (position.0 - armed.at.0).hypot(position.1 - armed.at.1) > THRESHOLD
        };
        if self.session_lock.is_some() || !self.transfer.drag_out_armed.as_mut().is_some_and(far) {
            return false;
        }
        // The other device's still runs, and a seat has one.
        if self.transfer.drag_out.as_ref().is_some_and(|drag| drag.deadline.is_none()) {
            return false;
        }
        // An earlier drop its receiver never finished. Still armed, this press keeps its popup open.
        self.end_drag_out(DragResult::Cancelled);
        let Some(ArmedDragOut { surface_id, serial, target, .. }) = self.transfer.drag_out_armed.take() else {
            return false;
        };
        let offer = match target.handler.call::<Option<Table>>(()) {
            Ok(None) => return false,
            Ok(Some(table)) => Offer::read(&table).map_err(mlua::Error::runtime),
            Err(err) => Err(err),
        };
        let offer = match offer {
            Ok(offer) => offer,
            Err(err) => {
                crate::lua::report_raised(&target.handler, format!("{surface_id}: on_drag_out"), &err);
                return false;
            }
        };
        let Some(origin) = self.surfaces[index].role.wl_surface().cloned() else {
            offer.ended(&surface_id, DragResult::Cancelled);
            return false;
        };
        let mut picture = offer.picture.then(|| self.create_drag_picture(target.at));
        let icon = picture.as_ref().map(|picture| &picture.surface);
        let Some((source, handled)) = self.start_drag(&offer, &origin, icon, serial) else {
            if let Some(picture) = picture {
                self.release_drag_picture(picture);
            }
            offer.ended(&surface_id, DragResult::Cancelled);
            return false;
        };
        // `start_drag` first: it gives the surface its role.
        if let Some(picture) = picture.as_mut() {
            let painted = self.paint_drag_picture(picture, index, target.id);
            let _ = painted.inspect_err(|err| warn!("{surface_id}: a drag has no picture: {err}"));
        }
        let in_grab = matches!(&self.surfaces[index].role, TrackedRole::Popup { spec, .. } if spec.grab);
        self.transfer.drag_out = Some(DragOut {
            sources: vec![source],
            offer,
            picture,
            surface_id: surface_id.clone(),
            origin,
            popup_serial: self.transfer.popup_grab_serial.filter(|_| in_grab),
            finger: self.finger.as_ref().map(|finger| finger.id),
            handled,
            taken: false,
            deadline: None,
            let_go: None,
        });
        self.pointer_taken(position);
        true
    }

    /// Copy only: offered a move too, Hyprland tells the receiver "move" and the source nothing.
    fn start_drag(
        &self,
        offer: &Offer,
        origin: &wl_surface::WlSurface,
        icon: Option<&wl_surface::WlSurface>,
        serial: u32,
    ) -> Option<(DragSource, Arc<AtomicBool>)> {
        let (manager, device) = (self.transfer.manager.as_ref()?, self.transfer.device.as_ref()?);
        let source = manager.create_drag_and_drop_source(&self.queue_handle, offer.mimes(), DndAction::Copy);
        source.start_drag(device, origin, icon, serial);
        let handled = Arc::new(AtomicBool::new(false));
        self.conn.display().sync(&self.queue_handle, Handled(Arc::clone(&handled)));
        Some((source, handled))
    }

    /// The pointer left: the compositor took the drag, or refused it in a popup, whose grab lets the
    /// pointer out while a button is held. wlroots and Hyprland send a taken drag's leave before they
    /// answer the sync. niri sends it with the next motion, but takes no drag from a popup before the
    /// second serial.
    /// ponytail: a leave that crossed a refused `start_drag` on the wire reads as taken, until the next
    /// press; upgrade: try both serials at once.
    pub(super) fn drag_out_left(&mut self) {
        match &mut self.transfer.drag_out {
            Some(drag) if drag.popup_serial.is_none() || !drag.handled.load(Ordering::Relaxed) => drag.taken = true,
            _ => self.retry_refused_drag_out(),
        }
    }

    /// Motion still reaching the surface after the compositor handled `start_drag`: it refused, and
    /// smithay (niri) says nothing. In a grabbing popup it knows only the serial that opened the popup
    /// (smithay#1845) where wlroots wants the press's, so that one gets a second try.
    pub(super) fn retry_refused_drag_out(&mut self) {
        let Some(drag) = &mut self.transfer.drag_out else { return };
        if drag.finger.is_some() || drag.taken || drag.deadline.is_some() || !drag.handled.load(Ordering::Relaxed) {
            return;
        }
        let serial = drag.popup_serial.take().filter(|_| drag.origin.is_alive());
        let retried = serial.zip(self.transfer.drag_out.as_ref()).and_then(|(serial, drag)| {
            let icon = drag.picture.as_ref().map(|picture| &picture.surface);
            self.start_drag(&drag.offer, &drag.origin, icon, serial)
        });
        match (retried, &mut self.transfer.drag_out) {
            (Some((source, handled)), Some(drag)) => {
                drag.sources.push(source);
                drag.handled = handled;
                if let Some(picture) = &drag.picture {
                    picture.place();
                }
            }
            _ => {
                debug!("the compositor refused a drag out of the shell");
                self.end_drag_out(DragResult::Cancelled);
            }
        }
    }

    /// The button is up, or down again. A drag the compositor took sends neither here, so one that still
    /// waits for a drop was refused, or started after the release and would hang on the pointer. Of a
    /// finger's drag the mouse says nothing, nor the other way round.
    pub(super) fn release_drag_out(&mut self) {
        self.transfer.drag_out_armed = None;
        let finger = self.finger_presses();
        let own = |drag: &&mut DragOut| drag.deadline.is_none() && drag.finger.is_some() == finger;
        if let Some(drag) = self.transfer.drag_out.as_mut().filter(own) {
            drag.taken = false;
            self.end_drag_out(DragResult::Cancelled);
        }
    }

    /// Whether a finger other than `id` still drags out. The compositor may go on sending the others here.
    pub(super) fn another_finger_drags_out(&self, id: i32) -> bool {
        let drag = self.transfer.drag_out.as_ref().filter(|drag| drag.deadline.is_none());
        drag.and_then(|drag| drag.finger).is_some_and(|finger| finger != id)
    }

    /// The finger that dragged lifted. Hyprland sends that before the receiver has answered the drop, and
    /// niri only for a drag it refused in silence, so it starts the receiver's clock. wlroots never does.
    pub(super) fn finger_left_drag_out(&mut self, id: i32) {
        if let Some(drag) = self.transfer.drag_out.as_mut().filter(|drag| drag.finger == Some(id)) {
            drag.deadline.get_or_insert(Instant::now() + FINISH_TIMEOUT);
        }
    }

    /// Ends the drag, once: its source and picture go, the popup it came from closes, `on_end` runs.
    fn end_drag_out(&mut self, result: DragResult) {
        let Some(DragOut { sources, offer, picture, surface_id, taken, .. }) = self.transfer.drag_out.take() else {
            return;
        };
        drop(sources);
        if let Some(picture) = picture {
            self.release_drag_picture(picture);
        }
        if taken {
            self.dismiss_dragged_popup(&surface_id);
        }
        offer.ended(&surface_id, result);
    }

    /// A drag takes the seat's grab, and wlroots and smithay then send no `popup_done` for a click
    /// outside, so the popup would stay open.
    fn dismiss_dragged_popup(&mut self, surface_id: &str) {
        let Some(index) = self.surfaces.iter().position(|surface| surface.surface_id == surface_id) else { return };
        if !matches!(&self.surfaces[index].role, TrackedRole::Popup { spec, .. } if spec.grab) {
            return;
        }
        // A press held now, in a popup opened since the drop perhaps, keeps its own chain open.
        let held = [
            self.transfer.drag_out_armed.as_ref().map(|armed| &armed.surface_id),
            self.armed.as_ref().map(|armed| &armed.instance_id),
            self.drag.as_ref().map(|drag| &drag.instance_id),
        ];
        let held = held.into_iter().flatten().next();
        let inside = held.and_then(|id| self.surfaces.iter().position(|surface| surface.surface_id == *id));
        let inside = inside.or_else(|| self.popup_ancestry(index).last().copied()).unwrap_or(index);
        self.dismiss_grabs_outside(inside, format_args!("the end of a drag out of it"));
    }

    pub(in crate::wayland::input) fn is_drag_out(&self, source: &WlDataSource) -> bool {
        self.transfer.drag_out.as_ref().is_some_and(|drag| drag.sources.iter().any(|own| own.inner() == source))
    }

    /// The source heard from the compositor: `None` for the drop, else how the drag ended.
    pub(in crate::wayland::input) fn drag_out_event(&mut self, end: Option<DragResult>) {
        let Some(drag) = &mut self.transfer.drag_out else { return };
        // A refusal's `cancelled` comes before the sync's answer.
        drag.taken |= drag.handled.load(Ordering::Relaxed);
        match end {
            // Zed discards a link or text that only passes over it, and Chromium one it has taken: the first
            // drag goes on, and Hyprland keeps the pointer in the second until its source goes.
            // ponytail: without a picture there is nothing to ask, so passing over Zed ends the drag.
            Some(DragResult::Dropped) if drag.deadline.is_none() && drag.picture.is_some() => {
                drag.let_go = Some(Instant::now() + HELD_TIMEOUT);
                if let Some(picture) = &drag.picture {
                    picture.surface.frame(&self.queue_handle, StillHeld);
                    picture.surface.commit();
                }
            }
            Some(result) => self.end_drag_out(result),
            None => drag.deadline = Some(Instant::now() + FINISH_TIMEOUT),
        }
    }

    /// For the session lock, from its request on: niri draws a drag's picture over the lock surfaces, and
    /// it can show a window preview. A finger still down would press what the lock hides.
    pub(in crate::wayland) fn cancel_drag_out(&mut self) {
        self.finger_cancel();
        self.end_drag_out(DragResult::Cancelled);
    }

    pub(in crate::wayland) fn drag_out_deadline(&self) -> Option<Instant> {
        let drag = self.transfer.drag_out.as_ref()?;
        drag.deadline.or(drag.let_go)
    }

    /// Gives up on a receiver that took the drop and never finished it, and ends a drag whose receiver
    /// discarded it after the release.
    pub(in crate::wayland) fn expire_drag_out(&mut self, now: Instant) {
        if self.drag_out_deadline().is_some_and(|due| due <= now) {
            let dropped = self.transfer.drag_out.as_ref().is_some_and(|drag| drag.deadline.is_none());
            self.end_drag_out(if dropped { DragResult::Dropped } else { DragResult::Cancelled });
        }
    }

    pub(in crate::wayland::input) fn send_drag_out(&self, mime: &str, fd: WritePipe) {
        let Some(DragOut { offer, .. }) = &self.transfer.drag_out else { return };
        let data = match mime {
            URI_LIST => &offer.uris,
            MIME | FALLBACK_MIME => &offer.text,
            _ => return,
        };
        if let Some(data) = data {
            self.write_to(fd, Arc::clone(data));
        }
    }
}

#[cfg(test)]
mod tests {
    use smithay_client_toolkit::data_device_manager::data_source::DataSourceHandler;

    use super::*;
    use crate::wayland::test_support::Wire;

    #[test]
    fn an_offer_escapes_its_paths_and_refuses_what_it_cannot_carry_whole() {
        let lua = Lua::new();
        let read = |code: &str| Offer::read(&lua.load(format!("return {code}")).eval().unwrap());
        let offer = read(r#"{ files = { "/a b#?%\n\xff.png" }, uris = { "https://x/?y" }, text = "é" }"#).unwrap();
        assert_eq!(offer.uris.as_deref(), Some("file:///a%20b%23%3F%25%0A%FF.png\r\nhttps://x/?y\r\n"));
        assert_eq!((offer.text.as_deref(), offer.picture, offer.on_end.is_none()), (Some("é"), true, true));
        assert_eq!(offer.mimes(), [URI_LIST, MIME, FALLBACK_MIME]);
        let offer = read(r#"{ text = ("x"):rep(65536), picture = false, on_end = print }"#).unwrap();
        assert_eq!((offer.mimes(), offer.picture, offer.on_end.is_some()), (vec![MIME, FALLBACK_MIME], false, true));
        let many = |n| {
            format!(r#"(function() local t = {{}} for i = 1, {n} do t[i] = "/f" end return {{ files = t }} end)()"#)
        };
        assert_eq!(read(&many(256)).unwrap().mimes(), [URI_LIST]);

        for (bad, why) in [
            (r#"{ files = { "rel" } }"#, r#"`files` takes absolute paths, got "rel""#),
            (r#"{ files = { "/a\0b" } }"#, "`files` takes absolute paths"),
            (r#"{ files = "/a" }"#, "`files`: "),
            (r#"{ uris = { "https://x/ y" } }"#, "`uris` takes URIs with a scheme"),
            (&many(257), "257 files and URIs; a drag carries at most 256"),
            (r#"{ files = { "/" .. ("a"):rep(65530) } }"#, "the files and URIs: 65540 bytes"),
            (r#"{ text = ("x"):rep(65537) }"#, "`text`: 65537 bytes; a drag carries at most 65536"),
            (r#"{ text = "" }"#, "no `files`, `uris` or `text`"),
            (r#"{ text = "a", picture = "no" }"#, "`picture` must be a boolean"),
            (r#"{ txt = "a" }"#, "unknown key `txt`"),
        ] {
            let err = read(bad).err().unwrap_or_else(|| panic!("{bad} was taken"));
            assert!(err.contains(why), "{bad}: {err}");
        }
    }

    const CANCELLED: u16 = 2;
    const DROP_PERFORMED: u16 = 3;
    const FINISHED: u16 = 4;

    /// A bar with an `on_drag_out` node (`gone` removes it) and a grabbing popup holding another, which can open a third.
    const CONFIG: &str = r##"
        log, gone, menu_open, sub_open, offer = {}, state("gone", false), state("menu", false), state("sub", false), nil
        local function tile(name)
            local function note(what) log[#log + 1] = name .. " " .. what end
            return rect { width = 100, height = 40, background = "#111111",
                on_click = function() note("click") end,
                on_drag = function(_, _, phase) if phase ~= "move" then note(phase) end end,
                on_drag_out = function()
                    note("out")
                    if offer == false then return nil end
                    return offer or { files = { "/f" }, text = "hi", on_end = note }
                end }
        end
        return {
            panel { id = "bar", layer = "top", output = "TEST", width = 200, height = 40,
                child = row { children = gone:map(function(g) return g and {} or { tile("bar") } end) } },
            popup { id = "menu", parent = "bar", anchor_rect = { x = 0, y = 0, width = 10, height = 10 },
                width = 100, height = 40, visible = menu_open, on_dismiss = function() log[#log + 1] = "dismissed" end,
                child = tile("menu") },
            popup { id = "sub", parent = "menu", anchor_rect = { x = 0, y = 0, width = 10, height = 10 },
                width = 100, height = 40, visible = sub_open, child = tile("sub") },
            lock { id = "lock", child = textfield {
                secure_submit = { capability = "lock", action = "authenticate" } } } }
    "##;

    fn wire() -> Wire {
        let mut wire = Wire::new(CONFIG);
        wire.app.set_surface_size(0, (200, 40));
        wire.app.map_on_configure(0);
        wire
    }

    impl Wire {
        /// How many `wl_data_device.start_drag` went out.
        fn started(&mut self) -> usize {
            self.roundtrip();
            self.requests(self.device(), 0).len()
        }

        fn at(&mut self, index: usize, x: f64, kind: PointerEventKind) {
            self.app.pointer_event(index, (x, 20.0), &kind, false);
        }

        fn press(&mut self, index: usize) {
            self.at(index, 50.0, PointerEventKind::Press { time: 0, button: BTN_LEFT, serial: 7 });
        }

        fn moved(&mut self, index: usize, x: f64) {
            self.at(index, x, PointerEventKind::Motion { time: 5 });
        }

        fn release(&mut self, index: usize, x: f64) {
            self.at(index, x, PointerEventKind::Release { time: 9, button: BTN_LEFT, serial: 8 });
        }

        /// A press dragged far enough, and the leave a compositor sends once it takes the drag.
        fn drag(&mut self, index: usize) {
            self.press(index);
            self.moved(index, 60.0);
            self.leave(index);
        }

        fn leave(&mut self, index: usize) {
            self.at(index, 60.0, PointerEventKind::Leave { serial: 9 });
        }

        /// Shows popup `name` with a grab from a click on `parent`.
        fn open(&mut self, name: &str, parent: &str) -> usize {
            self.lua(&format!("{name}_open:set(true)"));
            self.app.input_serial = Some(ArmedSerial { serial: 1, instance_id: parent.into() });
            self.app.apply_resolved_surface_state();
            self.app.input_serial = None;
            self.app.surfaces.iter().position(|surface| surface.surface_id == name).unwrap()
        }

        fn shown(&self, index: usize) -> bool {
            self.app.surfaces[index].role.wl_surface().is_some()
        }

        fn source(&self) -> WlDataSource {
            self.app.transfer.drag_out.as_ref().expect("a drag").sources.last().unwrap().inner().clone()
        }

        fn event(&mut self, opcode: u16) {
            self.roundtrip();
            self.mock.send(self.source().id().protocol_id(), opcode, &[]);
            self.roundtrip();
        }

        /// The config's log since the last call, joined.
        fn log(&self) -> String {
            let log = self.app.lua_log().join(", ");
            self.app.client.lua().load("log = {}").exec().unwrap();
            log
        }

        fn lua(&mut self, code: &str) {
            self.app.client.lua().load(code).exec().unwrap();
            self.app.client.re_resolve_if_dirty();
        }
    }

    #[test]
    fn a_press_drags_past_the_threshold_and_ends_once_without_its_node() {
        let mut wire = wire();
        wire.press(0);
        wire.moved(0, 58.0);
        wire.release(0, 58.0);
        assert_eq!((wire.log().as_str(), wire.started()), ("bar start, bar end, bar click", 0));

        wire.press(0);
        wire.moved(0, 58.5);
        assert!(wire.app.armed.is_none() && wire.app.armed_double.is_none());
        wire.leave(0);
        assert_eq!((wire.log().as_str(), wire.started()), ("bar start, bar out, bar end", 1));
        for (mime, want) in [(URI_LIST, "file:///f\r\n"), (MIME, "hi"), (FALLBACK_MIME, "hi"), ("image/png", "")] {
            let (read, write) = nix::unistd::pipe().unwrap();
            let (conn, qh, source) = (wire.app.conn.clone(), wire.app.queue_handle.clone(), wire.source());
            wire.app.send_request(&conn, &qh, &source, mime.into(), write.into());
            assert_eq!(std::io::read_to_string(std::fs::File::from(read)).unwrap(), want, "{mime}");
        }
        wire.lua("gone:set(true)");
        wire.event(DROP_PERFORMED);
        assert_eq!(wire.log(), "", "a drop is not the end");
        wire.event(FINISHED);
        assert_eq!(wire.log(), "bar dropped");
        assert!(wire.app.transfer.drag_out.is_none());
    }

    #[test]
    fn nil_a_refused_offer_and_an_injected_press_leave_the_press_alone() {
        let mut wire = wire();
        for offer in ["false", "{ text = '' }"] {
            wire.lua(&format!("offer = {offer}"));
            wire.press(0);
            wire.moved(0, 90.0);
            wire.moved(0, 95.0);
            wire.release(0, 90.0);
            assert_eq!(wire.log(), "bar start, bar out, bar end, bar click", "{offer}: asked once");
        }
        let press = |button| PointerEventKind::Press { time: 0, button, serial: 7 };
        wire.app.pointer_event(0, (50.0, 20.0), &press(BTN_LEFT), true);
        wire.moved(0, 90.0);
        wire.release(0, 90.0);
        wire.at(0, 50.0, press(BTN_RIGHT));
        wire.moved(0, 90.0);
        wire.press(0);
        wire.at(0, 50.0, PointerEventKind::Leave { serial: 9 });
        wire.moved(0, 90.0);
        assert!(!wire.log().contains("out"));
        assert_eq!(wire.started(), 0);
    }

    #[test]
    fn a_cancel_a_release_and_a_silent_receiver_each_end_the_drag_as_cancelled() {
        let mut wire = wire();
        let ended = |wire: &mut Wire| wire.app.transfer.drag_out.is_none() && wire.log().ends_with("bar cancelled");
        wire.drag(0);
        wire.event(CANCELLED);
        assert!(ended(&mut wire));

        // The release beat `start_drag`: Hyprland would drag on with no button held.
        wire.press(0);
        wire.moved(0, 60.0);
        wire.release(0, 60.0);
        assert!(ended(&mut wire));

        wire.drag(0);
        assert_eq!(wire.app.drag_out_deadline(), None, "a hover may take as long as it likes");
        wire.event(DROP_PERFORMED);
        wire.release(0, 60.0);
        let due = wire.app.drag_out_deadline().expect("the drop starts the clock");
        assert!(due.saturating_duration_since(Instant::now()) > Duration::from_secs(8));
        wire.app.expire_drag_out(due - Duration::from_millis(1));
        assert!(wire.app.transfer.drag_out.is_some());
        wire.app.expire_drag_out(due);
        assert!(ended(&mut wire));

        // The next drag ends an unfinished one before it asks for its own offer.
        wire.drag(0);
        wire.event(DROP_PERFORMED);
        wire.log();
        wire.drag(0);
        assert_eq!(wire.log(), "bar start, bar cancelled, bar out, bar end");
        assert!(wire.app.transfer.drag_out.is_some());
    }

    /// Motion that goes on after the sync answered is a silent refusal: a second try, then the end. A
    /// drag the compositor took closes the popup once it ends, a refused one leaves it.
    #[test]
    fn a_drag_out_of_a_grabbing_popup_retries_a_silent_refusal_and_closes_the_popup() {
        let mut wire = wire();
        let menu = wire.open("menu", "bar@TEST");
        wire.press(menu);
        wire.moved(menu, 60.0);
        wire.moved(menu, 61.0);
        assert_eq!(wire.started(), 1, "motion before the sync answers may only be in flight");
        wire.moved(menu, 62.0);
        assert_eq!(wire.started(), 2);
        // Smithay forgot the refused try's `wl_surface.offset`, opcode 10.
        let icon = wire.app.transfer.drag_out.as_ref().unwrap().picture.as_ref().unwrap().surface.id().protocol_id();
        assert!(wire.mock.requests.lock().unwrap().contains(&(icon, 10, -50i32 as u32)));
        wire.moved(menu, 63.0);
        assert_eq!((wire.log().as_str(), wire.started()), ("menu start, menu out, menu end, menu cancelled", 2));
        assert!(wire.mock.requests.lock().unwrap().iter().any(|r| (r.0, r.1) == (icon, 0)), "its picture stays");

        wire.drag(menu);
        assert_eq!(wire.started(), 3);
        wire.moved(menu, 64.0);
        assert_eq!(wire.started(), 3, "a taken drag is not retried");
        wire.event(DROP_PERFORMED);
        wire.log();
        wire.drag(menu);
        assert_eq!(wire.log(), "menu start, menu cancelled, menu out, menu end", "the popup dragged from stays");
        wire.event(DROP_PERFORMED);
        wire.event(FINISHED);
        assert_eq!(wire.log(), "dismissed, menu dropped");

        // Outside a grabbing popup there is no second serial.
        wire.press(0);
        wire.moved(0, 60.0);
        wire.roundtrip();
        wire.moved(0, 61.0);
        assert_eq!((wire.log().as_str(), wire.started()), ("bar start, bar out, bar end, bar cancelled", 5));
    }

    #[test]
    fn a_popups_refused_drag_is_retried_when_the_pointer_leaves() {
        let mut wire = wire();
        let refuse = |wire: &mut Wire, index| {
            wire.press(index);
            wire.moved(index, 60.0);
            wire.roundtrip();
            wire.leave(index);
        };
        // niri answers the sync before a taken drag's leave.
        refuse(&mut wire, 0);
        wire.event(DROP_PERFORMED);
        wire.event(FINISHED);
        assert_eq!((wire.log().as_str(), wire.started()), ("bar start, bar out, bar end, bar dropped", 1));

        let menu = wire.open("menu", "bar@TEST");
        refuse(&mut wire, menu);
        assert_eq!(wire.started(), 3, "with the popup's serial");
        wire.at(0, 50.0, PointerEventKind::Enter { serial: 10 });
        wire.moved(0, 51.0);
        assert_eq!(wire.log(), "menu start, menu out, menu end, menu cancelled", "refused again");

        refuse(&mut wire, menu);
        let first = wire.app.transfer.drag_out.as_ref().unwrap().sources[0].inner().id().protocol_id();
        wire.roundtrip();
        wire.mock.send(first, DROP_PERFORMED, &[]);
        wire.roundtrip();
        assert!(wire.app.drag_out_deadline().is_some(), "had the first try been taken after all, it still counts");
        wire.event(FINISHED);
        assert_eq!(wire.log(), "menu start, menu out, menu end, dismissed, menu dropped", "the retry was taken");
    }

    /// Hyprland's `finished` for a discarded offer comes with the button still held or already up; only
    /// the picture's next frame tells.
    #[test]
    fn a_finish_without_a_drop_ends_the_drag_once_its_picture_gets_no_frame() {
        let mut wire = wire();
        wire.drag(0);
        let icon = wire.app.transfer.drag_out.as_ref().unwrap().picture.as_ref().unwrap().surface.id().protocol_id();
        wire.event(FINISHED);
        assert!(wire.app.drag_out_deadline().is_some());
        // `wl_surface.frame`, once the server has read it, then its `wl_callback.done`.
        wire.roundtrip();
        let callback = wire.requests(icon, 3)[0];
        wire.mock.send(callback, 0, &0u32.to_ne_bytes());
        wire.roundtrip();
        assert_eq!(wire.app.drag_out_deadline(), None, "still held");
        assert_eq!(wire.log(), "bar start, bar out, bar end");

        wire.event(FINISHED);
        let due = wire.app.drag_out_deadline().unwrap();
        wire.app.expire_drag_out(due - Duration::from_millis(1));
        assert!(wire.app.transfer.drag_out.is_some());
        wire.app.expire_drag_out(due);
        assert_eq!(wire.log(), "bar dropped");

        wire.lua("offer = { text = 'x', picture = false, on_end = function(what) log[#log + 1] = what end }");
        wire.drag(0);
        wire.event(FINISHED);
        assert_eq!(wire.log(), "bar start, bar out, bar end, dropped", "no picture to ask");
    }

    #[test]
    fn a_press_on_a_field_selects_its_text_and_drags_nothing_out() {
        let mut wire = Wire::new(
            r#"log = {}
            return panel { id = "bar", layer = "top", output = "TEST", width = 200, height = 40, child = rect {
                width = 200, height = 40, on_drag_out = function() log[#log + 1] = "out" end,
                children = { textfield { width = 100, height = 40, on_change = function() end } } } }"#,
        );
        wire.app.set_surface_size(0, (200, 40));
        wire.app.map_on_configure(0);
        wire.press(0);
        wire.moved(0, 90.0);
        assert_eq!(wire.log(), "");
        wire.release(0, 90.0);
        wire.at(0, 150.0, PointerEventKind::Press { time: 0, button: BTN_LEFT, serial: 7 });
        wire.moved(0, 190.0);
        assert_eq!(wire.log(), "out", "beside the field the node drags");
    }

    /// A drag that looked taken and never was, its leave having crossed `start_drag` on the wire.
    #[test]
    fn a_press_ends_a_drag_that_cannot_be_running() {
        let mut wire = wire();
        wire.drag(0);
        wire.press(0);
        assert_eq!(wire.log(), "bar start, bar out, bar end, bar cancelled, bar start");
    }

    #[test]
    fn an_injected_click_leaves_the_users_drag_alone() {
        let mut wire = wire();
        let click = |wire: &mut Wire| {
            let press = PointerEventKind::Press { time: 0, button: BTN_LEFT, serial: 0 };
            let release = PointerEventKind::Release { time: 1, button: BTN_LEFT, serial: 0 };
            wire.app.pointer_event(0, (50.0, 20.0), &press, true);
            wire.app.pointer_event(0, (50.0, 20.0), &release, true);
        };
        wire.drag(0);
        click(&mut wire);
        assert!(wire.app.transfer.drag_out.is_some());
        wire.event(DROP_PERFORMED);
        wire.event(FINISHED);
        assert!(wire.log().ends_with("bar dropped"));

        wire.press(0);
        click(&mut wire);
        wire.moved(0, 60.0);
        assert!(wire.log().contains("out"), "the real press stays armed");
        wire.roundtrip();
        wire.app.pointer_event(0, (90.0, 20.0), &PointerEventKind::Motion { time: 2 }, true);
        wire.app.pointer_event(0, (90.0, 20.0), &PointerEventKind::Leave { serial: 0 }, true);
        assert!(wire.app.transfer.drag_out.is_some(), "injected motion proves no refusal");
        wire.moved(0, 61.0);
        assert_eq!(wire.log(), "bar cancelled", "nor does an injected leave prove a taken drag");

        wire.press(0);
        wire.app.pointer_event(0, (90.0, 20.0), &PointerEventKind::Motion { time: 2 }, true);
        assert!(!wire.log().contains("out"), "only the user's motion drags");
    }

    #[test]
    fn an_earlier_drags_end_spares_the_popup_pressed_now() {
        let mut wire = wire();
        let menu = wire.open("menu", "bar@TEST");
        wire.drag(menu);
        wire.event(DROP_PERFORMED);
        wire.log();
        let sub = wire.open("sub", "menu");
        assert!(wire.shown(sub));
        wire.drag(sub);
        assert_eq!(wire.log(), "sub start, menu cancelled, sub out, sub end");
        assert!(wire.shown(menu) && wire.app.transfer.drag_out.is_some());

        wire.event(DROP_PERFORMED);
        wire.press(sub);
        wire.app.expire_drag_out(wire.app.drag_out_deadline().unwrap());
        assert!(wire.shown(sub), "nor does the time limit close it");
    }

    #[test]
    fn an_offer_that_starts_no_drag_still_ends() {
        let mut wire = wire();
        wire.app.transfer.device = None;
        wire.drag(0);
        assert!(wire.log().contains("bar out, bar cancelled"));
    }

    #[test]
    fn the_data_device_follows_the_keyboards_seat_then_the_pointers() {
        let (mut app, _dir, mut queue, mock) = App::test_app_with_wire(CONFIG);
        mock.add_seat();
        queue.roundtrip(&mut app).unwrap();
        let seats: Vec<_> = app.seat_state.seats().collect();
        let [first, second] = &seats[..] else { panic!("{seats:?}") };
        for (seat, capabilities, holder) in
            [(first, 1u32, first), (second, 2, second), (second, 0, first), (second, 3, second)]
        {
            mock.send(seat.id().protocol_id(), 0, &capabilities.to_ne_bytes());
            queue.roundtrip(&mut app).unwrap();
            assert_eq!(app.transfer.device_seat.as_ref(), Some(holder), "{capabilities}");
        }
        mock.send(2, 1, &8u32.to_ne_bytes()); // wl_registry.global_remove of the first
        queue.roundtrip(&mut app).unwrap();
        assert_eq!(app.transfer.device_seat.as_ref(), Some(second));
        mock.send(2, 1, &14u32.to_ne_bytes());
        queue.roundtrip(&mut app).unwrap();
        assert!(app.transfer.device.is_none() && app.transfer.device_seat.is_none());
    }

    #[test]
    fn a_pointer_alone_brings_the_data_device_and_the_last_capability_takes_it() {
        let (mut app, _dir, mut queue, mock) = App::test_app_with_wire(CONFIG);
        let seat = app.seat_state.seats().next().unwrap().id().protocol_id();
        // `wl_seat.capabilities`: 1 is a pointer, 2 a keyboard.
        for (capabilities, device) in [(1u32, true), (3, true), (2, true), (3, true), (1, true), (0, false), (2, true)]
        {
            mock.send(seat, 0, &capabilities.to_ne_bytes());
            queue.roundtrip(&mut app).unwrap();
            assert_eq!(app.transfer.device.is_some(), device, "{capabilities}");
        }
    }

    /// niri draws a drag's picture over its lock screen, and the picture can show a window preview. A
    /// compositor that then refuses the lock leaves no half-ended drag behind.
    #[test]
    fn asking_for_the_lock_ends_a_drag_and_lets_none_start() {
        let mut wire = wire();
        let lock = |wire: &mut Wire, id| {
            let qh = wire.app.queue_handle.clone();
            wire.app.set_session_lock(&qh, shared::SetSessionLock { locked: true, id });
        };
        wire.drag(0);
        assert_eq!((wire.log().as_str(), wire.started()), ("bar start, bar out, bar end", 1));
        lock(&mut wire, 1);
        assert_eq!(wire.log(), "bar cancelled");
        assert!(wire.app.transfer.drag_out.is_none());

        wire.drag(0);
        assert_eq!((wire.log().as_str(), wire.started()), ("bar start, bar end", 1), "asked for, not granted yet");
        wire.release(0, 60.0);
        wire.mock.send_lock_finished();
        wire.roundtrip();
        wire.log();
        wire.drag(0);
        assert_eq!((wire.log().as_str(), wire.started()), ("bar start, bar out, bar end", 2), "the lock was refused");
    }
}
