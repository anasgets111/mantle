//! Theme name to file path, in the Renderer (ADR-0054 decision 1).
//!
//! The Supervisor plan failed because synchronous lookup would block its dispatch thread on a
//! control-socket round trip. That socket carries one-way commands and `StateSnapshot`s, not
//! request/response pairs, so the answer is resolved locally here.
//!
//! `app_id` -> `.desktop` -> `Icon=` remains deferred with no caller, and no Lua `find_icon`
//! exists (ADR-0054 decision 5): `name` resolution leaves it nothing to do.

use rustc_hash::FxHashMap as HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(test)]
thread_local! {
    /// A flat directory of `<name>.svg` or `.png` that replaces the icon theme on this thread, so
    /// the docs screenshots draw the same icons on every machine. A name it lacks panics rather
    /// than drawing nothing.
    pub(crate) static FIXTURE_ICONS: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    /// Replaces the XDG data directories on this thread, for a test with themes of its own.
    pub(crate) static FIXTURE_DATA_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Icon themes have no directory above it.
pub(super) const MAX_THEME_EDGE: u32 = 512;

/// The file for the first of `names` that resolves at `px` pixels, or `None`, warned once per theme.
/// A list ends in `""` ([`IconNames`](crate::layout::node::prop::IconNames)), so one of a single entry
/// is still a list here.
///
/// An absolute name is a path. `.desktop` `Icon=` accepts either spelling, letting the tray use
/// `icon { name = item.icon_name or item.icon_path }` without two node kinds.
///
/// A lone path is not checked: `ImageCache::image` opens it, logs once, and caches failure. In a
/// list it is skipped while no file is there, so a stale `Icon=` path reaches its fallback; that
/// `stat` is not memoized, since a spool file can land later.
///
/// Memoized because `ImageCache` keys on the resolved *path*: the texture was cached while this
/// ran every frame for every icon. Idle bar, release build, 30 seconds: 62 calls, 101.6ms, mean
/// 1.6ms, worst 5.5ms, or 62% of `layout::paint::execute` draw-command time, more than text,
/// boxes, and images combined. Misses walk the inheritance chain and `stat` every candidate, so
/// `None` is memoized too.
///
/// Each theme's `index.theme` is parsed once per process. This map removes the per-name walk,
/// which is what the 1.6ms measurement was.
pub fn resolve(names: &[String], px: u32) -> Option<PathBuf> {
    let size = px.min(MAX_THEME_EDGE);
    #[cfg(test)]
    if let Some(dir) = FIXTURE_ICONS.with_borrow(Clone::clone) {
        let found = first_of(names, |name| existing_icon(&dir, name));
        assert!(
            found.is_some() || names.iter().all(String::is_empty),
            "no fixture icon {names:?}: add one to {}",
            dir.display()
        );
        return found;
    }
    let found = first_of(names, |name| memoized(resolved(), name, size, |themes| lookup(name, size, themes)));
    if found.is_none()
        && let Some(missing) = newly_missing(resolved(), names)
    {
        shared::warn!("{missing}");
    }
    found
}

/// The first of `names` with a file: a path as [`resolve`] documents, else what `themed` finds.
fn first_of(names: &[String], themed: impl Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    names.iter().find_map(|name| {
        let path = Path::new(name);
        if path.is_absolute() {
            return (names.len() == 1 || path.is_file()).then(|| path.to_path_buf());
        }
        if is_theme_component(name) { themed(name) } else { None }
    })
}

/// Whether `name`, an icon's or a theme's, is one path component. A slash would join outside the theme
/// directory; `./x.png` is not a name.
pub(crate) fn is_theme_component(name: &str) -> bool {
    Path::new(name).file_name() == Some(OsStr::new(name))
}

/// The warning for `names`, none of which resolved, the first time this theme misses them. Decided
/// here and not per lookup, because a list skips a miss silently and the memo then answers for a lone
/// icon of that name.
// ponytail: a missing icon formats this on every paint; upgrade: remember reported names beside the memo.
fn newly_missing(resolved: &Mutex<Resolved>, names: &[String]) -> Option<String> {
    let names: Vec<_> = names.iter().filter(|name| !name.is_empty()).map(|name| format!("{name:?}")).collect();
    if names.is_empty() {
        return None;
    }
    let Themes { shell, desktop } = resolved.lock().expect("icon memo poisoned").themes();
    let shell = shell.map(|shell| format!("{shell:?} or ")).unwrap_or_default();
    let warning = format!("icon {} is not in the {shell}{desktop:?} theme or a fallback", names.join(" or "));
    super::first_failure(&warning).then_some(warning)
}

/// Takes a config load's `icon_theme`, and forgets every resolved path and parsed `index.theme` so the
/// load finds icons installed since.
pub fn reload(shell: Option<String>) {
    indexes().lock().expect("icon index cache poisoned").clear();
    if let Some(theme) = &shell
        && !is_installed(theme, &search_dirs().0)
        && super::first_failure(&format!("icon_theme {theme}"))
    {
        shared::warn!("icon_theme: {theme:?} is not installed; icons use the desktop's theme");
    }
    let mut resolved = resolved().lock().expect("icon memo poisoned");
    resolved.shell = shell;
    resolved.memo.clear();
}

fn is_installed(theme: &str, bases: &[PathBuf]) -> bool {
    bases.iter().any(|base| theme_index(base, theme, bases).is_some())
}

/// Switches to the settings portal's theme, or back to [`gtk_theme`] for `None`, and forgets every
/// resolved path, misses included. Returns whether the theme changed.
pub fn follow_portal_theme(portal: Option<String>) -> bool {
    switch_theme(resolved(), portal.unwrap_or_else(gtk_theme))
}

fn switch_theme(resolved: &Mutex<Resolved>, theme: String) -> bool {
    let mut resolved = resolved.lock().expect("icon memo poisoned");
    if resolved.theme.as_deref() == Some(theme.as_str()) {
        return false;
    }
    resolved.theme = Some(theme);
    resolved.memo.clear();
    true
}

fn lookup(name: &str, size: u32, themes: &Themes) -> Option<PathBuf> {
    let (bases, pixmaps) = search_dirs();
    find_icon(name, size, themes, &bases, &pixmaps)
}

/// The `icons` directories in spec order, then the `pixmaps` ones.
fn search_dirs() -> (Vec<PathBuf>, Vec<PathBuf>) {
    let roots = data_dirs();
    let bases: Vec<PathBuf> = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".icons"))
        .into_iter()
        .chain(roots.iter().map(|root| root.join("icons")))
        .collect();
    let pixmaps: Vec<PathBuf> =
        roots.iter().map(|root| root.join("pixmaps")).chain([PathBuf::from("/usr/share/pixmaps")]).collect();
    (bases, pixmaps)
}

/// [`resolve`]'s memo, with the filesystem walk injected so tests can count it. A correct answer
/// re-derived every frame is the defect.
fn memoized(
    resolved: &Mutex<Resolved>,
    name: &str,
    size: u32,
    lookup: impl FnOnce(&Themes) -> Option<PathBuf>,
) -> Option<PathBuf> {
    let themes = {
        let mut resolved = resolved.lock().expect("icon memo poisoned");
        if let Some(hit) = resolved.memo.get(&size).and_then(|by_name| by_name.get(name)) {
            return hit.clone();
        }
        resolved.themes()
    };
    let found = lookup(&themes);
    // Do not hold the map across `lookup`: its filesystem walk would serialize callers.
    let mut resolved = resolved.lock().expect("icon memo poisoned");
    // A switch during `lookup` made this answer the old themes'.
    // ponytail: a `reload` during a worker's lookup keeps its answer, so an icon installed in that
    // instant stays missing until the next one; count reloads in `Resolved` if it is ever seen.
    if resolved.themes() == themes {
        let by_name = resolved.memo.entry(size).or_default();
        if by_name.len() >= MEMO_CAPACITY {
            by_name.clear();
        }
        by_name.insert(name.to_string(), found.clone());
    }
    found
}

/// The active theme and its resolved lookups, keyed by size then name so hits borrow a `&str`.
///
/// One lock, so a theme switch and the memo it empties never disagree. Use `Mutex`, not
/// `thread_local!`, because callers are not limited to the render thread; an uncontended lock is
/// nanoseconds against the measured 1.6ms lookup.
///
/// Capped at [`MEMO_CAPACITY`] names per size and cleared wholesale there, because the set of names
/// is not bounded by what is installed: a notification's `app_icon` is a bare theme name chosen by
/// whichever application sent it, and a config drawing it (`icon { name = group.app_icon }`) hands
/// it straight to [`resolve`]. Every novel name also pays the ~1.6ms walk this memo exists to
/// avoid, on the render thread.
///
/// Cleared rather than evicted, following `text::shaping`'s cache: an LRU maintains a recency order
/// on every hit, which is work on the path the memo exists to make cheap.
#[cfg(not(test))]
fn resolved() -> &'static Mutex<Resolved> {
    static RESOLVED: OnceLock<Mutex<Resolved>> = OnceLock::new();
    RESOLVED.get_or_init(Mutex::default)
}

/// One per test thread, so a test that reloads a config cannot reach another's icons.
#[cfg(test)]
fn resolved() -> &'static Mutex<Resolved> {
    thread_local!(static RESOLVED: &'static Mutex<Resolved> = Box::leak(Box::default()));
    RESOLVED.with(|resolved| *resolved)
}

/// The theme directory names one lookup tries: the config's `icon_theme`, then the desktop's.
#[derive(PartialEq)]
struct Themes {
    shell: Option<String>,
    desktop: String,
}

/// `theme` is the desktop's, `None` until the first lookup or portal frame sets it.
#[derive(Default)]
struct Resolved {
    shell: Option<String>,
    theme: Option<String>,
    memo: Memo,
}

impl Resolved {
    fn themes(&mut self) -> Themes {
        Themes { shell: self.shell.clone(), desktop: self.theme.get_or_insert_with(gtk_theme).clone() }
    }
}

/// Names remembered per size. Sized like `text::shaping`'s cache: far past any real working set (a
/// bar and its panels resolve tens of icons), while still bounding a stream of novel names.
const MEMO_CAPACITY: usize = 4096;

/// Size -> name -> path, nested so hits borrow the inner `&str` without allocating.
type Memo = HashMap<u32, HashMap<String, Option<PathBuf>>>;

/// The theme until the settings portal names one, which the Supervisor reads (`appearance.rs`): GTK's
/// setting, else `hicolor`, the spec's implicit fallback.
fn gtk_theme() -> String {
    gtk_setting("gtk-icon-theme-name").unwrap_or_else(|| "hicolor".to_string())
}

/// Do not spawn `gsettings get org.gnome.desktop.interface icon-theme`: that is one process per
/// render-thread call (the Wayland dispatch thread since ADR-0039).
///
/// Read `key` directly from settings, GTK 4 before GTK 3.
///
/// ponytail: GTK settings only. KDE uses `Icons/Theme` in `kdeglobals`, so Plasma falls to
/// `hicolor`, drawing app icons but almost no status icons. Upgrade: another `find_map` arm; not
/// built because Plasma is untested and a second untested parser is worse than this gap.
pub(crate) fn gtk_setting(key: &str) -> Option<String> {
    gtk_setting_in(&shared::xdg_dir("XDG_CONFIG_HOME", ".config")?, key)
}

/// [`gtk_setting`] under the config directory `config`, so a test needs no environment.
fn gtk_setting_in(config: &Path, key: &str) -> Option<String> {
    ["gtk-4.0", "gtk-3.0"].into_iter().find_map(|version| {
        let text = read_text(&config.join(version).join("settings.ini"))?;
        setting_from_ini(&text, key)
    })
}

/// A config or theme file's text: a regular file of at most 1 MiB, which these never come near.
// ponytail: past 1 MiB a file reads as absent; raise the cap if a real index.theme ever outgrows it.
fn read_text(path: &Path) -> Option<String> {
    String::from_utf8(super::decode::read_capped(path, 1 << 20).ok()??).ok()
}

/// `key`'s value in `settings.ini`, split out so parsing needs no home dir.
fn setting_from_ini(text: &str, key: &str) -> Option<String> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix(key))
        .filter_map(|rest| rest.trim_start().strip_prefix('='))
        .map(|value| value.trim().trim_matches('"').to_string())
        .find(|value| !value.is_empty())
}

/// `$XDG_DATA_HOME` (default `~/.local/share`), then each absolute `$XDG_DATA_DIRS` entry.
fn data_dirs() -> Vec<PathBuf> {
    #[cfg(test)]
    if let Some(dir) = FIXTURE_DATA_DIR.with_borrow(Clone::clone) {
        return vec![dir];
    }
    shared::xdg_data_dirs(
        shared::xdg_dir("XDG_DATA_HOME", ".local/share"),
        std::env::var("XDG_DATA_DIRS").ok().as_deref(),
    )
}

/// Each theme and its `Inherits` chain, the shell's first, then `hicolor`, then `<base>/<name>.<ext>`
/// directly, then `pixmaps`. `bases` are the `icons` directories in spec order.
fn find_icon(name: &str, px: u32, themes: &Themes, bases: &[PathBuf], pixmaps: &[PathBuf]) -> Option<PathBuf> {
    let mut seen = HashSet::new();
    let shell = themes.shell.as_deref().and_then(|shell| {
        // Most themes list `hicolor` themselves; walked here it would beat the desktop's theme.
        let mut seen = HashSet::from_iter((shell != "hicolor").then(|| "hicolor".to_string()));
        walk_theme(name, px, shell, bases, &mut seen)
    });
    shell
        .or_else(|| walk_theme(name, px, &themes.desktop, bases, &mut seen))
        .or_else(|| if seen.contains("hicolor") { None } else { search_theme(name, px, "hicolor", bases) })
        .or_else(|| bases.iter().chain(pixmaps).find_map(|dir| existing_icon(dir, name)))
}

fn walk_theme(name: &str, px: u32, theme: &str, bases: &[PathBuf], seen: &mut HashSet<String>) -> Option<PathBuf> {
    if !seen.insert(theme.to_string()) {
        return None;
    }
    search_theme(name, px, theme, bases)
        .or_else(|| theme_inherits(theme, bases).iter().find_map(|parent| walk_theme(name, px, parent, bases, seen)))
}

/// A copy of `theme` under `base` with the theme's index: its own, else the first base's. Packages
/// may add icons to a theme in one base while another holds its `index.theme`.
fn theme_index(base: &Path, theme: &str, bases: &[PathBuf]) -> Option<(PathBuf, Arc<super::icon_index::ThemeIndex>)> {
    let theme_dir = base.join(theme);
    if !theme_dir.is_dir() {
        return None;
    }
    let index = load_index(&theme_dir.join("index.theme"))
        .or_else(|| bases.iter().find_map(|other| load_index(&other.join(theme).join("index.theme"))))?;
    Some((theme_dir, index))
}

/// Parents from every copy of `theme`, in base order. The first copy's empty `Inherits` must
/// not hide a later copy that names a parent.
fn theme_inherits(theme: &str, bases: &[PathBuf]) -> Vec<String> {
    let mut parents = Vec::new();
    for base in bases {
        let Some((_, index)) = theme_index(base, theme, bases) else { continue };
        for parent in &index.inherits {
            if !parents.contains(parent) {
                parents.push(parent.clone());
            }
        }
    }
    parents
}

/// Exact directory match in an earlier base beats a later one. A later base's exact match
/// beats an earlier base that only has a farther file.
fn search_theme(name: &str, px: u32, theme: &str, bases: &[PathBuf]) -> Option<PathBuf> {
    let mut closest: Option<(u32, PathBuf)> = None;
    for base in bases {
        let Some((theme_dir, index)) = theme_index(base, theme, bases) else { continue };
        if let Some((distance, path)) = scan_theme_dir(&theme_dir, &index, name, px) {
            if distance == 0 {
                return Some(path);
            }
            if closest.as_ref().is_none_or(|(best, _)| distance < *best) {
                closest = Some((distance, path));
            }
        }
    }
    closest.map(|(_, path)| path)
}

fn scan_theme_dir(
    theme_dir: &Path,
    index: &super::icon_index::ThemeIndex,
    name: &str,
    px: u32,
) -> Option<(u32, PathBuf)> {
    let cached = super::icon_cache::dirs_with(theme_dir, name);
    let mut closest: Option<(u32, PathBuf)> = None;
    // A current cache only narrows which directories are tried; size and order still choose. GTK's
    // updater lists no `.svgz`, `.ico` or `.bmp`, so a scalable directory is always tried.
    // ponytail: one of those in a fixed or threshold directory of a cached copy stays hidden (none in
    // the installed themes); upgrade: probe those extensions in every unlisted directory.
    let listed = |dir: &&super::icon_index::IconDir| {
        cached.as_ref().is_none_or(|cached| cached.contains(&dir.subdir)) || dir.scalable()
    };
    // Whether each first path component exists here. A per-user copy lacks most of the few dozen its
    // index's hundreds of directories sit under.
    let mut tops: HashMap<&str, bool> = HashMap::default();
    for dir in index.dirs.iter().filter(listed) {
        let distance = dir.distance(px);
        // A tie keeps the first, so this directory could not win: skip its `stat`s.
        if closest.as_ref().is_some_and(|(best, _)| *best <= distance) {
            continue;
        }
        if let Some((top, _)) = dir.subdir.split_once('/')
            && !*tops.entry(top).or_insert_with(|| theme_dir.join(top).is_dir())
        {
            continue;
        }
        // One `stat` for a listed directory this copy lacks, not one per extension: a
        // per-user theme copy holds few of the directories its index lists.
        let subdir = theme_dir.join(&dir.subdir);
        let Some(path) = subdir.is_dir().then(|| existing_icon(&subdir, name)).flatten() else { continue };
        if distance == 0 {
            return Some((0, path));
        }
        closest = Some((distance, path));
    }
    closest
}

/// png, svg, svgz, then ico and bmp (off-spec, but some apps ship only `pixmaps/<name>.ico`): the
/// extensions this renderer decodes. `.xpm` is not among them, so a pixmap that exists only in that
/// format stays unresolved rather than returning a path nothing can draw. A cached theme copy finds
/// the last three only in scalable directories ([`scan_theme_dir`]).
fn existing_icon(dir: &Path, name: &str) -> Option<PathBuf> {
    ["png", "svg", "svgz", "ico", "bmp"]
        .into_iter()
        .map(|ext| dir.join(format!("{name}.{ext}")))
        .find(|path| path.is_file())
}

fn load_index(path: &Path) -> Option<Arc<super::icon_index::ThemeIndex>> {
    let cached = indexes().lock().expect("icon index cache poisoned").get(path).cloned();
    if let Some(cached) = cached {
        return Some(cached);
    }
    let text = read_text(path)?;
    let parsed = Arc::new(super::icon_index::parse(&text));
    indexes().lock().expect("icon index cache poisoned").insert(path.to_path_buf(), Arc::clone(&parsed));
    Some(parsed)
}

fn indexes() -> &'static Mutex<HashMap<PathBuf, Arc<super::icon_index::ThemeIndex>>> {
    static INDEXES: OnceLock<Mutex<HashMap<PathBuf, Arc<super::icon_index::ThemeIndex>>>> = OnceLock::new();
    INDEXES.get_or_init(|| Mutex::new(HashMap::default()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn the_settings_parse_returns_the_directory_name_gtk_wrote() {
        let ini = "[Settings]\ngtk-theme-name=Adwaita-dark\ngtk-icon-theme-name=Tela-circle-dracula\ngtk-font-name=Cantarell 11\n";
        assert_eq!(setting_from_ini(ini, "gtk-icon-theme-name").as_deref(), Some("Tela-circle-dracula"));
        // GLib permits spaces around `=`; some tools quote the value.
        assert_eq!(
            setting_from_ini("gtk-icon-theme-name = Papirus", "gtk-icon-theme-name").as_deref(),
            Some("Papirus")
        );
        assert_eq!(
            setting_from_ini("gtk-icon-theme-name=\"Papirus\"", "gtk-icon-theme-name").as_deref(),
            Some("Papirus")
        );
    }

    #[test]
    fn the_memo_keys_on_both_name_and_size() {
        let state = in_theme("hicolor");
        // A collision draws the *wrong* icon, harder to notice than a missing one: a plausible bar
        // full of icons other than the requested ones.
        assert_eq!(
            memoized(&state, "mantle-test-beta", 16, |_| Some(PathBuf::from("/memo/beta-16"))),
            Some(PathBuf::from("/memo/beta-16"))
        );
        assert_eq!(
            memoized(&state, "mantle-test-beta", 32, |_| Some(PathBuf::from("/memo/beta-32"))),
            Some(PathBuf::from("/memo/beta-32"))
        );
        assert_eq!(
            memoized(&state, "mantle-test-gamma", 16, |_| Some(PathBuf::from("/memo/gamma-16"))),
            Some(PathBuf::from("/memo/gamma-16"))
        );
        assert_eq!(
            memoized(&state, "mantle-test-beta", 16, |_| panic!("a remembered name must not be looked up again")),
            Some(PathBuf::from("/memo/beta-16"))
        );
    }

    fn in_theme(theme: &str) -> Mutex<Resolved> {
        let state = Mutex::default();
        switch_theme(&state, theme.to_string());
        state
    }

    #[test]
    fn a_theme_switch_resolves_a_remembered_name_again_including_a_miss() {
        let root = tempfile::tempdir().unwrap();
        for theme in ["Old", "New"] {
            write_index(root.path(), theme, &fixed_index(None));
            write_icon(root.path(), theme, "16x16/apps", "both");
        }
        write_icon(root.path(), "New", "16x16/apps", "only-new");
        let state = in_theme("Old");
        let resolve = |name: &str| resolve_in(root.path(), &state, &[name]);
        assert_eq!(resolve("both"), Some(root.path().join("icons/Old/16x16/apps/both.png")));
        assert_eq!(resolve("only-new"), None);

        assert!(!switch_theme(&state, "Old".into()), "an unchanged theme is no switch");
        assert!(memoized(&state, "both", 16, |_| panic!("an unchanged theme must keep the memo")).is_some());

        assert!(switch_theme(&state, "New".into()));
        assert_eq!(resolve("both"), Some(root.path().join("icons/New/16x16/apps/both.png")));
        assert_eq!(resolve("only-new"), Some(root.path().join("icons/New/16x16/apps/only-new.png")));
    }

    #[test]
    fn a_reload_forgets_misses_and_hits() {
        let look_up = |found: Option<&str>| memoized(resolved(), "mantle-test-reload", 16, |_| found.map(Into::into));
        assert_eq!(look_up(None), None);
        reload(None);
        assert_eq!(look_up(Some("/installed.png")), Some("/installed.png".into()));
        reload(None);
        assert_eq!(look_up(None), None, "a deleted icon's path");
    }

    fn icon(root: &Path, theme: &str, name: &str) -> Option<PathBuf> {
        Some(root.join(format!("icons/{theme}/16x16/apps/{name}.png")))
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// [`resolve`] at 16 px for the themes under `root`.
    fn resolve_in(root: &Path, state: &Mutex<Resolved>, list: &[&str]) -> Option<PathBuf> {
        first_of(&names(list), |name| memoized(state, name, 16, |themes| find_in(name, 16, themes, &[root])))
    }

    /// #209: the first entry that resolves wins in each theme, a skipped one is silent, and a whole
    /// miss warns once per theme, as does a lone name the list already memoized.
    #[test]
    fn a_name_list_draws_its_first_match_and_reports_only_a_whole_miss() {
        let root = tempfile::tempdir().unwrap();
        for theme in ["Old", "New"] {
            write_index(root.path(), theme, &fixed_index(None));
            write_icon(root.path(), theme, "16x16/apps", "second");
        }
        write_icon(root.path(), "New", "16x16/apps", "first");
        let state = in_theme("Old");
        let resolve = |list: &[&str]| resolve_in(root.path(), &state, list);
        let list = ["../Old/16x16/apps/second", "first", "second", ""];
        assert_eq!(resolve(&list), icon(root.path(), "Old", "second"));
        switch_theme(&state, "New".into());
        assert_eq!(resolve(&list), icon(root.path(), "New", "first"), "an earlier name wins once a theme has it");

        // A path counts only while its file is there, unless it is alone.
        let file = root.path().join("own.png");
        let file = file.to_str().unwrap();
        assert_eq!(resolve(&[file, "second", ""]), icon(root.path(), "New", "second"));
        assert_eq!((resolve(&[file, ""]), resolve(&[file])), (None, Some(file.into())));
        std::fs::write(file, b"x").unwrap();
        assert_eq!(resolve(&[file, "second", ""]), Some(file.into()));

        assert_eq!(resolve(&["gone", "lost", ""]), None);
        let report = |list: &[&str]| newly_missing(&state, &names(list));
        let warning = r#"icon "gone" or "lost" is not in the "New" theme or a fallback"#;
        assert_eq!(report(&["gone", "lost", ""]).as_deref(), Some(warning));
        assert!(report(&["gone"]).is_some() && report(&["", ""]).is_none());
        switch_theme(&state, "Old".into());
        assert!(report(&["gone"]).is_some(), "another theme is another answer");
        switch_theme(&state, "New".into());
        assert_eq!((report(&["gone"]), report(&["gone", "lost", ""])), (None, None), "once per theme");
    }

    /// The theme the last applied config handed over.
    pub(crate) fn shell_theme() -> Option<String> {
        resolved().lock().unwrap().shell.clone()
    }

    /// #183: a name is tried in the shell's theme and its parents, then the desktop's, before `hicolor`
    /// and pixmaps, though the shell's theme lists `hicolor`; a list goes through both name by name.
    #[test]
    fn the_shells_theme_comes_before_the_desktops_and_both_before_hicolor_and_pixmaps() {
        let root = tempfile::tempdir().unwrap();
        write_index(root.path(), "Shell", &fixed_index(Some("Parent,hicolor")));
        for theme in ["Parent", "Desktop", "Next", "hicolor"] {
            write_index(root.path(), theme, &fixed_index(None));
        }
        std::fs::create_dir_all(root.path().join("pixmaps")).unwrap();
        for (at, name) in ["own", "inherited", "desktop", "common", "pixmap"].into_iter().enumerate() {
            for theme in ["Shell", "Parent", "Desktop", "hicolor"].into_iter().skip(at) {
                write_icon(root.path(), theme, "16x16/apps", name);
            }
            std::fs::write(root.path().join(format!("pixmaps/{name}.png")), b"x").unwrap();
        }
        write_icon(root.path(), "Next", "16x16/apps", "desktop");
        let state = in_theme("Desktop");
        let resolve = |names: &[&str]| resolve_in(root.path(), &state, names);
        let icon = |theme: &str, name: &str| icon(root.path(), theme, name);
        state.lock().unwrap().shell = Some("Shell".into());
        assert_eq!(resolve(&["own"]), icon("Shell", "own"));
        assert_eq!(resolve(&["inherited"]), icon("Parent", "inherited"));
        assert_eq!(resolve(&["desktop"]), icon("Desktop", "desktop"));
        assert_eq!(resolve(&["common"]), icon("hicolor", "common"));
        assert_eq!(resolve(&["pixmap"]), Some(root.path().join("pixmaps/pixmap.png")));
        assert_eq!(resolve(&["desktop", "own"]), icon("Desktop", "desktop"), "name by name, not theme by theme");
        let warning = r#"icon "gone" is not in the "Shell" or "Desktop" theme or a fallback"#;
        assert_eq!(newly_missing(&state, &names(&["gone"])).as_deref(), Some(warning));

        switch_theme(&state, "Next".into());
        assert_eq!(resolve(&["own"]), icon("Shell", "own"), "a desktop switch keeps the shell's theme");
        assert_eq!(resolve(&["desktop"]), icon("Next", "desktop"));
        *state.lock().unwrap() = Resolved { shell: Some("hicolor".into()), ..Default::default() };
        assert_eq!(resolve(&["desktop"]), icon("hicolor", "desktop"), "`hicolor` named on purpose leads");

        let bases = [root.path().join("icons")];
        assert!(is_installed("Shell", &bases) && !is_installed("Gone", &bases));
    }

    fn find(name: &str, px: u32, theme: &str, roots: &[&Path]) -> Option<PathBuf> {
        find_in(name, px, &Themes { shell: None, desktop: theme.into() }, roots)
    }

    fn find_in(name: &str, px: u32, themes: &Themes, roots: &[&Path]) -> Option<PathBuf> {
        let bases: Vec<_> = roots.iter().map(|root| root.join("icons")).collect();
        let pixmaps: Vec<_> = roots.iter().map(|root| root.join("pixmaps")).collect();
        find_icon(name, px, themes, &bases, &pixmaps)
    }

    fn fixed_index(inherits: Option<&str>) -> String {
        let inherits = inherits.map(|parents| format!("Inherits={parents}\n")).unwrap_or_default();
        format!("[Icon Theme]\n{inherits}Directories=16x16/apps\n\n[16x16/apps]\nSize=16\nType=Fixed\n")
    }

    fn write_index(root: &Path, theme: &str, index: &str) {
        let dir = root.join("icons").join(theme);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.theme"), index).unwrap();
    }

    fn write_icon(root: &Path, theme: &str, subdir: &str, name: &str) {
        let dir = root.join("icons").join(theme).join(subdir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{name}.png")), b"x").unwrap();
    }

    #[test]
    fn directory_type_matches_only_its_own_size_rule() {
        let root = tempfile::tempdir().unwrap();
        write_index(
            root.path(),
            "Sized",
            "[Icon Theme]\nDirectories=16x16/apps,scalable/apps,threshold/apps\n\
             \n[16x16/apps]\nSize=16\nType=Fixed\n\
             \n[scalable/apps]\nSize=128\nType=Scalable\nMinSize=48\nMaxSize=256\n\
             \n[threshold/apps]\nSize=32\nType=Threshold\nThreshold=2\n",
        );
        for subdir in ["16x16/apps", "scalable/apps", "threshold/apps"] {
            write_icon(root.path(), "Sized", subdir, "kind");
        }
        let roots = [root.path()];
        assert_eq!(find("kind", 16, "Sized", &roots), Some(root.path().join("icons/Sized/16x16/apps/kind.png")));
        assert_eq!(find("kind", 64, "Sized", &roots), Some(root.path().join("icons/Sized/scalable/apps/kind.png")));
        assert_eq!(find("kind", 34, "Sized", &roots), Some(root.path().join("icons/Sized/threshold/apps/kind.png")));
    }

    #[test]
    fn a_copy_without_an_index_uses_the_index_of_the_same_theme_in_another_root() {
        let home = tempfile::tempdir().unwrap();
        let system = tempfile::tempdir().unwrap();
        write_index(system.path(), "hicolor", &fixed_index(None));
        write_icon(home.path(), "hicolor", "16x16/apps", "steam_icon");
        assert_eq!(
            find("steam_icon", 16, "hicolor", &[home.path(), system.path()]),
            Some(home.path().join("icons/hicolor/16x16/apps/steam_icon.png"))
        );
    }

    /// GTK's `icon-theme.cache` names the directories that hold a name, so a miss costs no `stat`
    /// per directory; size and order still choose among them, and an out-of-date cache is ignored.
    #[test]
    fn a_current_cache_narrows_the_directories_tried_and_a_stale_one_is_walked() {
        let root = tempfile::tempdir().unwrap();
        let dirs = ["16x16/apps", "24x24/apps", "32x32/apps"];
        let sections: String = dirs.iter().map(|dir| format!("\n[{dir}]\nSize={}\nType=Fixed\n", &dir[..2])).collect();
        let scalable = "\n[scalable/apps]\nSize=16\nMinSize=8\nMaxSize=16\nType=Scalable\n";
        let index = format!("[Icon Theme]\nDirectories={},scalable/apps\n{sections}{scalable}", dirs.join(","));
        write_index(root.path(), "Fx", &index);
        for (subdir, name) in dirs.map(|dir| (dir, "app-icon")).into_iter().chain([("24x24/apps", "unlisted")]) {
            write_icon(root.path(), "Fx", subdir, name);
        }
        let theme = root.path().join("icons/Fx");
        // GTK's updater skips `.svgz`, so its cache never lists one.
        for name in ["app-icon", "only-svgz"] {
            std::fs::create_dir_all(theme.join("scalable/apps")).unwrap();
            std::fs::write(theme.join(format!("scalable/apps/{name}.svgz")), b"x").unwrap();
        }
        let cache = theme.join("icon-theme.cache");
        std::fs::write(&cache, super::super::icon_cache::tests::CACHE).unwrap();
        let roots = [root.path()];
        // The cache lists `app-icon` in 16 and 32 only: 24 px takes the first of the equally far.
        assert_eq!(find("app-icon", 24, "Fx", &roots), Some(theme.join("16x16/apps/app-icon.png")));
        assert_eq!(find("app-icon", 32, "Fx", &roots), Some(theme.join("32x32/apps/app-icon.png")));
        assert_eq!(find("unlisted", 24, "Fx", &roots), None, "a fixed-size file the cache does not list");
        // A scalable directory is always tried.
        assert_eq!(find("app-icon", 12, "Fx", &roots), Some(theme.join("scalable/apps/app-icon.svgz")));
        assert_eq!(find("only-svgz", 12, "Fx", &roots), Some(theme.join("scalable/apps/only-svgz.svgz")));

        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&cache).unwrap().set_modified(hour_ago).unwrap();
        assert_eq!(find("app-icon", 24, "Fx", &roots), Some(theme.join("24x24/apps/app-icon.png")));
        assert_eq!(find("unlisted", 24, "Fx", &roots), Some(theme.join("24x24/apps/unlisted.png")));
    }

    #[test]
    fn inherits_is_walked_before_hicolor() {
        let root = tempfile::tempdir().unwrap();
        write_index(root.path(), "Child", &fixed_index(Some("Parent")));
        write_index(root.path(), "Parent", &fixed_index(None));
        write_index(root.path(), "hicolor", &fixed_index(None));
        write_icon(root.path(), "Parent", "16x16/apps", "from-parent");
        write_icon(root.path(), "hicolor", "16x16/apps", "from-parent");
        assert_eq!(
            find("from-parent", 16, "Child", &[root.path()]),
            Some(root.path().join("icons/Parent/16x16/apps/from-parent.png"))
        );
    }

    #[test]
    fn hicolor_is_used_when_the_named_theme_misses() {
        let root = tempfile::tempdir().unwrap();
        write_index(root.path(), "Child", &fixed_index(None));
        write_index(root.path(), "hicolor", &fixed_index(None));
        write_icon(root.path(), "hicolor", "16x16/apps", "only-hicolor");
        assert_eq!(
            find("only-hicolor", 16, "Child", &[root.path()]),
            Some(root.path().join("icons/hicolor/16x16/apps/only-hicolor.png"))
        );
    }

    #[test]
    fn an_unthemed_file_in_a_base_beats_pixmaps_and_pixmaps_is_the_last_resort() {
        let root = tempfile::tempdir().unwrap();
        write_index(root.path(), "Child", &fixed_index(None));
        let icons = root.path().join("icons");
        let pixmaps = root.path().join("pixmaps");
        std::fs::create_dir_all(&pixmaps).unwrap();
        std::fs::write(pixmaps.join("mark.png"), b"x").unwrap();
        std::fs::write(pixmaps.join("mark.ico"), b"x").unwrap();
        std::fs::write(pixmaps.join("app.ico"), b"x").unwrap();
        std::fs::write(pixmaps.join("both.png"), b"x").unwrap();
        std::fs::write(icons.join("both.svg"), b"x").unwrap();
        let roots = [root.path()];
        assert_eq!(find("mark", 16, "Child", &roots), Some(pixmaps.join("mark.png")));
        assert_eq!(find("app", 16, "Child", &roots), Some(pixmaps.join("app.ico")), "an ico-only app still resolves");
        assert_eq!(find("both", 16, "Child", &roots), Some(icons.join("both.svg")));
    }
}
