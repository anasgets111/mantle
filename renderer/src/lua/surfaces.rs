//! Parses one evaluation's surfaces into per-role specs and enforces the surface-set
//! at-most-one-`lock` rule.
//!
//! Kept here, not beside the per-role parsers in `crate::layout::node`: input is [`LoadOutput`] and
//! error is [`LoaderError`], both Lua-side types.

use std::path::Path;

use mlua::{Table, Value};

use crate::layout::node::properties::closable;
use crate::layout::{self, node::SurfaceSpec};
use crate::lua::location::Site;
use crate::lua::{LoadOutput, Loader, LoaderError, signal};

/// Parses every declared root role and returns the roster. Field type errors are
/// [`LoaderError::Invalid`], led by the surface's `file:line`.
///
/// **Parse every role, including unused-path properties.** Role violations become protocol errors
/// (`invalid_positioner` for zero `anchor_rect`, `invalid_size` for `max_size < min_size`) that
/// kill the connection. Catch config typos as `layout::node::LayoutError` during evaluation, in
/// `rescue.error_log` (ADR-0046).
///
/// **Literal fast-fail only, not the authoritative spec** for moving properties (ADR-0049 decision
/// 2): a `Signal` in `window.title` or `popup.anchor_rect` is skipped via
/// `layout::node::prop::Prop::deferred` and replaced by its type's placeholder; literals are fully
/// checked. `App::apply_resolved_state` builds authoritative `WindowSpec`/`PopupSpec` from the
/// resolved tree (ADR-0044 decision 1); resolving here would double ADR-0021's getter budget on
/// every monitor hotplug through `RendererClient::applied_surface_specs`.
///
/// Authoritative here: roster fingerprint, order, and roles. **`lock` is fully authoritative and
/// the only role that is** (ADR-0052 decision 2): `id` is structural and `child` belongs to the
/// scene, so
/// [`lock_spec`](layout::node::lock_spec) reads no field through `Bound`, so defers nothing.
pub(crate) fn surface_specs(output: &LoadOutput) -> Result<Vec<SurfaceSpec>, LoaderError> {
    let mut specs = Vec::with_capacity(output.surfaces.len());
    for surface in &output.surfaces {
        let invalid = |err: layout::node::LayoutError| {
            LoaderError::Invalid(Site::lead(surface.site, format!("{}: {err}", surface.kind)))
        };
        specs.push(match surface.kind {
            "panel" => SurfaceSpec::Panel(layout::node::panel_spec(&surface.properties).map_err(invalid)?),
            "window" => SurfaceSpec::Window(layout::node::window_spec(&surface.properties).map_err(invalid)?),
            "popup" => SurfaceSpec::Popup(layout::node::popup_spec(&surface.properties).map_err(invalid)?),
            "lock" => SurfaceSpec::Lock(layout::node::lock_spec(&surface.properties).map_err(invalid)?),
            // `lua::surface` admits exactly four roles; keep this arm explicit so a fifth
            // cannot reach a generation unvalidated.
            other => return Err(LoaderError::Invalid(format!("`{other}` is not a surface role"))),
        });
        if surface.kind != "lock" {
            let id = specs.last().map_or("", SurfaceSpec::declared_id);
            let named = |err| LoaderError::Invalid(Site::lead(surface.site, format!("{} `{id}`: {err}", surface.kind)));
            closable::reset_on_close.read(&surface.properties).map_err(named)?;
        }
    }
    // Instances are keyed `id@output`, so a second surface with one id shadowed the first.
    let mut ids = std::collections::HashSet::new();
    let ids_by_site = || specs.iter().map(SurfaceSpec::declared_id).zip(&output.surfaces);
    if let Some((duplicate, second)) = ids_by_site().find(|(id, _)| !ids.insert(*id)) {
        let first = ids_by_site().find(|(id, _)| id == &duplicate).and_then(|(_, surface)| surface.site);
        let first = first.map_or(String::new(), |site| format!(" (first at {site})"));
        return Err(LoaderError::Invalid(Site::lead(
            second.site,
            format!(
                "{}: invalid value for `id`: two surfaces declare `{duplicate}`{first}, \
                 expected each surface id to be unique",
                second.kind
            ),
        )));
    }
    // **At most one `lock`, checked here on startup and `Reevaluate`.** This is the only place
    // that can enforce it: every declaration passes through this function on both paths. Other
    // roles may repeat.
    let locks = specs.iter().filter(|spec| matches!(spec, SurfaceSpec::Lock(_))).count();
    if locks > 1 {
        return Err(LoaderError::Invalid(format!(
            "this config declares {locks} `lock` surfaces; a `lock` has no `output` and exactly one surface per output, so a config may \
             declare at most one -- a second would ask the compositor for two lock surfaces on one output, which is `duplicate_output`, which kills \
             the connection with the session still locked"
        )));
    }
    Ok(specs)
}

// ponytail: top-level evaluation is uncapped, unlike a `computed`/`map` CPU hook (ADR-0021). A
// slow evaluation blocks Wayland dispatch (ADR-0039), configure handling, and `app.exit`; `while
// true do end` wedges the process. Upgrade by extending ADR-0021's hook over
// `Loader::evaluate_file`.
/// Evaluates `shell.lua` and parses its surfaces.
pub(crate) fn evaluate_and_specs(
    loader: &Loader,
    shell_lua_path: &Path,
) -> Result<(LoadOutput, Vec<SurfaceSpec>), LoaderError> {
    let output = loader.evaluate_file(shell_lua_path)?;
    let specs = surface_specs(&output)?;
    Ok((output, specs))
}

/// The named states, globals, config modules and `persistent_table` defaults of the shell on screen, for a reload that fails.
pub(crate) struct Saved {
    states: signal::SavedStates,
    tables: Vec<(Table, Vec<(Value, Value)>)>,
}

impl Saved {
    pub(crate) fn take(loader: &Loader) -> mlua::Result<Self> {
        // `_LOADED` is what `require` reads, `package.loaded` until a config assigns over it. A kept
        // handler calling `require` then gets the module it had, not the failed run's copy (ADR-0441).
        let save = |table: Table| {
            let entries = table.pairs::<Value, Value>().collect::<mlua::Result<Vec<_>>>()?;
            mlua::Result::Ok((table, entries))
        };
        let lua = loader.lua();
        let tables = [lua.globals(), lua.named_registry_value("_LOADED")?];
        let tables = tables.into_iter().chain(super::store::defaults(lua)).map(save).collect::<mlua::Result<_>>()?;
        Ok(Self { states: signal::save_states(lua)?, tables })
    }

    pub(crate) fn restore(self, loader: &Loader) -> mlua::Result<()> {
        signal::restore_states(loader.lua(), self.states);
        for (table, entries) in self.tables {
            table.clear()?;
            entries.into_iter().try_for_each(|(name, value)| table.raw_set(name, value))?;
        }
        Ok(())
    }
}
