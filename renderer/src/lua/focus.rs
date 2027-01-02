//! Named requests to move keyboard focus to a field or control from a press, click, drop or key callback.

use mlua::{Lua, Value};
use shared::debug;

use super::luacats::{lua_class, lua_fn};

#[derive(Default)]
struct Requests {
    /// The surface and whether the running callback was keyboard-delivered.
    callback: Option<(String, bool)>,
    pending: Option<Request>,
    texts: Vec<(String, String)>,
    actions: Vec<(String, FieldAction)>,
}

/// A clipboard or selection action `focus_target(name)` queues for the focused field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FieldAction {
    Cut,
    Copy,
    Paste,
    SelectAll,
}

/// Queues `action` for the field bound to `name`; dropped outside a callback.
fn queue(lua: &Lua, name: &str, action: FieldAction) {
    let mut requests = super::app_data_or_default::<Requests>(lua);
    if requests.callback.is_none() {
        debug!("focus_target(\"{name}\"):{action:?} dropped: outside an input callback");
        return;
    }
    requests.actions.push((name.to_owned(), action));
}

/// A `:request()` made inside a callback; `ring` when a key callback made it.
#[derive(Debug, PartialEq)]
pub(crate) struct Request {
    pub surface: String,
    pub name: String,
    pub ring: bool,
}

pub(crate) struct FocusHandle(String);

/// Whether a field refuses `text` for a control character; a `multiline` one takes `\n`.
pub(crate) fn refuses(text: &str, multiline: bool) -> bool {
    text.chars().any(|c| c.is_control() && !(multiline && c == '\n'))
}

/// `\r\n` and `\r` as `\n`, for text a multiline field takes from a paste or an input method.
pub(crate) fn normalize_newlines(text: &str) -> std::borrow::Cow<'_, str> {
    match text.contains('\r') {
        true => text.replace("\r\n", "\n").replace('\r', "\n").into(),
        false => text.into(),
    }
}

/// The paste path's limits, so a set or seeded text is one a paste could have typed.
pub(crate) fn is_settable(text: &str, multiline: bool) -> bool {
    super::marshal::check_string_len(text.len()).is_ok() && !refuses(text, multiline)
}

lua_class! {
    /// A named focus target: a plain textfield or a focusable control.
    impl FocusHandle {
        /// Give this field or control the keyboard after the current callback updates its surface. Works from
        /// `on_press`, `on_click`, `on_double_click`, `on_drop`, `on_key`, `on_key_release` and edits typed or
        /// committed into a field (`on_change`, `on_submit`, `on_cancel`); elsewhere it does nothing, as in the
        /// `on_change` an `autofocus` or `set_text` fires. `MANTLE_LOG=debug` names a request dropped that way.
        /// A key callback's request shows the focus outline.
        fn request(lua, this) {
            let mut requests = super::app_data_or_default::<Requests>(lua);
            if let Some((surface, ring)) = requests.callback.clone() {
                requests.pending = Some(Request { surface, name: this.0.clone(), ring });
            } else {
                // Not a warning: one `on_change` serves both typing and an `autofocus` arm.
                debug!("focus_target(\"{}\"):request() dropped: outside an input callback", this.0);
            }
            Ok(())
        }

        /// Sets the text of every plain textfield with this name and an `on_change` or `on_submit`, hidden ones
        /// too: caret at the end, undo and composition cleared, no `on_change`. Does nothing on a control. Raises
        /// on control characters other than `\n` or over 64 KiB; a single-line field refuses a `\n` with a
        /// warning and keeps its text. Applies when the callback returns.
        fn set_text(lua, this, text: String) {
            if !is_settable(&text, true) {
                let detail = "set_text() takes at most 64 KiB without control characters, except `\\n` in a multiline field";
                return Err(mlua::Error::runtime(detail));
            }
            super::app_data_or_default::<Requests>(lua).texts.push((this.0.clone(), text));
            Ok(())
        }

        /// Cut the selection to the clipboard, if this field holds the keyboard. See the input guide for when it applies.
        fn cut(lua, this) {
            queue(lua, &this.0, FieldAction::Cut);
            Ok(())
        }

        /// Copy the selection to the clipboard, under the conditions of `:cut()`.
        fn copy(lua, this) {
            queue(lua, &this.0, FieldAction::Copy);
            Ok(())
        }

        /// Paste the clipboard as Ctrl+V does, under the conditions of `:cut()`.
        fn paste(lua, this) {
            queue(lua, &this.0, FieldAction::Paste);
            Ok(())
        }

        /// Select all the text, under the conditions of `:cut()`.
        fn select_all(lua, this) {
            queue(lua, &this.0, FieldAction::SelectAll);
            Ok(())
        }
    }
}

pub(crate) fn register(lua: &Lua) -> mlua::Result<()> {
    lua_fn!(
        lua,
        /// Names a plain textfield or focusable control that `:request()` can focus from a press, click, drop or key callback.
        /// [docs](https://anasgets111.github.io/mantle/guide/input.html#text-fields)
        fn focus_target(
            _lua,
            /// Shared with the node's `focus_target` property.
            name: String,
        ) -> FocusHandle {
            if name.is_empty() {
                return Err(mlua::Error::runtime("focus_target() requires a nonempty name"));
            }
            Ok(FocusHandle(name))
        }
    )
}

pub(crate) fn name(value: &Value) -> Option<String> {
    let Value::UserData(handle) = value else { return None };
    handle.borrow::<FocusHandle>().ok().map(|handle| handle.0.clone())
}

/// Opens the window in which `:request()` counts: a press, click, drop or key callback on `surface`.
pub(crate) fn begin_callback(lua: &Lua, surface: &str, keyboard: bool) {
    super::app_data_or_default::<Requests>(lua).callback = Some((surface.to_owned(), keyboard));
}

pub(crate) fn end_callback(lua: &Lua) {
    super::app_data_or_default::<Requests>(lua).callback = None;
}

pub(crate) fn take_actions(lua: &Lua) -> Vec<(String, FieldAction)> {
    std::mem::take(&mut super::app_data_or_default::<Requests>(lua).actions)
}

/// The texts and actions waiting for their fields.
pub(crate) type Queued = (Vec<(String, String)>, Vec<(String, FieldAction)>);

/// Takes out what is queued for the tree an evaluation replaces.
pub(crate) fn set_aside(lua: &Lua) -> Queued {
    (take_texts(lua), take_actions(lua))
}

/// The reload failed: what it queued goes and `aside` waits again.
pub(crate) fn put_back(lua: &Lua, aside: Queued) {
    let mut requests = super::app_data_or_default::<Requests>(lua);
    (requests.texts, requests.actions) = aside;
}

pub(crate) fn take_texts(lua: &Lua) -> Vec<(String, String)> {
    std::mem::take(&mut super::app_data_or_default::<Requests>(lua).texts)
}

pub(crate) fn take_request(lua: &Lua) -> Option<Request> {
    super::app_data_or_default::<Requests>(lua).pending.take()
}

#[cfg(test)]
mod tests {
    use mlua::AnyUserData;

    use super::*;

    #[test]
    fn set_text_queues_valid_text_from_anywhere_and_refuses_control_characters() {
        let lua = Lua::new();
        register(&lua).unwrap();
        let handle: AnyUserData = lua.load("return focus_target('search')").eval().unwrap();
        lua.globals().set("target", handle).unwrap();
        lua.load("target:set_text('héllo')").exec().unwrap();
        assert!(lua.load("target:set_text('a\\tb')").exec().is_err());
        lua.load("target:set_text('a\\nb')").exec().unwrap();
        assert!(lua.load("target:set_text(('x'):rep(65537))").exec().is_err());
        assert_eq!(take_texts(&lua), [("search".to_string(), "héllo".to_string()), ("search".into(), "a\nb".into())]);
        // Each field then takes the newline only if it is multiline.
        assert!(refuses("a\nb", false) && !refuses("a\nb", true) && refuses("a\rb", true));
        assert!(take_texts(&lua).is_empty());
    }

    #[test]
    fn actions_queue_only_inside_a_callback_and_a_reload_sets_them_aside() {
        let lua = Lua::new();
        register(&lua).unwrap();
        let handle: AnyUserData = lua.load("return focus_target('q')").eval().unwrap();
        lua.globals().set("t", handle).unwrap();
        lua.load("t:cut()").exec().unwrap();
        assert!(take_actions(&lua).is_empty(), "no callback window");
        begin_callback(&lua, "panel@TEST", false);
        lua.load("t:copy() t:paste() t:cut() t:select_all()").exec().unwrap();
        end_callback(&lua);
        let q = |action| ("q".to_string(), action);
        assert_eq!(
            take_actions(&lua),
            [q(FieldAction::Copy), q(FieldAction::Paste), q(FieldAction::Cut), q(FieldAction::SelectAll)]
        );
        begin_callback(&lua, "panel@TEST", false);
        lua.load("t:cut()").exec().unwrap();
        end_callback(&lua);
        let aside = set_aside(&lua);
        assert!(take_actions(&lua).is_empty());
        put_back(&lua, aside);
        assert_eq!(take_actions(&lua), [q(FieldAction::Cut)]);
    }
}
