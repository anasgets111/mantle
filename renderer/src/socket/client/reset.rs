//! `reset_on_close` (ADR-0289): once per turn, after surfaces are shown and hidden, each declared
//! surface that stopped being shown writes back what it lists.

use std::collections::HashMap;

use super::RendererClient;
use crate::layout::node::properties::closable;
use crate::lua;

impl RendererClient {
    /// `shown` is every instance with a role object this turn. A declared surface shown last call
    /// and not now resets its list; one instance left on any output keeps it shown, and a surface
    /// destroyed and rebuilt within the turn never left the set.
    pub fn reset_closed_surfaces(&mut self, shown: &[&str]) {
        let mut now: HashMap<String, Vec<lua::signal::Signal>> = HashMap::new();
        for instance in self.instances.iter().filter(|instance| shown.contains(&instance.instance_id.as_str())) {
            let list = match self.scene.surface(&instance.instance_id) {
                Some(tree) => closable::reset_on_close.read(&tree.properties).unwrap_or_default(),
                // No tree after a failed apply: keep what the evaluation that showed it listed.
                None => self.shown_resets.get(&instance.declared_id).cloned().unwrap_or_default(),
            };
            now.entry(instance.declared_id.clone()).or_insert(list);
        }
        let closed = std::mem::replace(&mut self.shown_resets, now);
        for (declared_id, list) in closed {
            if self.shown_resets.contains_key(&declared_id) {
                continue;
            }
            for signal in &list {
                lua::signal::reset(self.loader.lua(), signal);
                // A request left pending would scroll the reopened surface away from the top.
                signal.take_scroll();
                self.scene.stop_scroll(signal);
                self.owes_pass = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{client_for, run_startup};
    use super::super::*;

    const LAUNCHER: &str = r#"
        query = state("query", "")
        results = scroll("results")
        seen = ""
        query:on_change(function(now, before) seen = before .. "->" .. now end)
        return {
            panel { id = "bar", layer = "top", child = text { content = "bar" } },
            panel {
                id = "launcher", layer = "overlay", visible = state("open", true),
                reset_on_close = { query, results }, child = text { content = query },
            },
            popup {
                id = "menu", parent = "bar", anchor_rect = { x = 0, y = 0, width = 1, height = 1 },
                reset_on_close = { query }, child = text { content = "menu" },
            },
        }
    "#;

    fn eval(client: &RendererClient, expr: &str) -> String {
        client.loader.lua().load(format!("return tostring({expr})")).eval().unwrap()
    }

    fn scroll_to(client: &RendererClient, offset: f64) {
        let ud: mlua::AnyUserData = client.loader.lua().globals().get("results").unwrap();
        let handle = lua::signal::from_userdata(&ud).unwrap().scroll_handle().unwrap();
        handle.set(mlua::Value::Number(offset));
    }

    /// A client on `source` with every surface shown once, the query typed and the list scrolled.
    fn started(source: &str) -> (tempfile::TempDir, RendererClient) {
        let (dir, _, mut client, _rx) = client_for(source);
        assert!(run_startup(&mut client));
        client.reset_closed_surfaces(&["bar@TEST", "launcher@TEST", "menu"]);
        client.loader.lua().load(r#"query:set("fire")"#).exec().unwrap();
        scroll_to(&client, 40.0);
        lua::signal::run_state_handlers(client.loader.lua());
        (dir, client)
    }

    #[test]
    fn a_surface_that_stops_being_shown_resets_what_it_lists_as_an_ordinary_write() {
        let (_dir, mut client) = started(LAUNCHER);
        assert_eq!(eval(&client, "seen"), "->fire");

        client.reset_closed_surfaces(&["bar@TEST", "launcher@TEST", "menu"]);
        assert_eq!(eval(&client, "query:get()"), "fire", "still shown: nothing resets");

        client.reset_closed_surfaces(&["bar@TEST", "menu"]);
        assert_eq!(eval(&client, "query:get()"), "", "back to the declared initial");
        assert_eq!(eval(&client, "results:get()"), "0.0", "a scroll goes back to the top");
        assert!(client.next_wake_deadline().is_some(), "the reset owes a pass before the loop sleeps");
        assert!(client.re_resolve_if_dirty());
        assert_eq!(eval(&client, "seen"), "fire->", "the reset ran the state's on_change");
        assert!(client.next_wake_deadline().is_none());
    }
}
