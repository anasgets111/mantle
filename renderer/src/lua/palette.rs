//! `palette` global (ADR-0249). Renderer-local, unlike `process.run`: a palette has nothing to
//! outlive a Renderer respawn.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use mlua::{FromLua, Function, Lua, Table, Value};

use super::calls::{Calls, Job};
use super::luacats::{As, lua_class, lua_fn, lua_shape, spelled};
use shared::warn;

use crate::image::quantize::{Method, Source, quantize};
use crate::image::{DECODE_STACK_BYTES, thumbnails};
use crate::layout::node::prop::icon_names;
use crate::lua::call_logged;
use crate::lua::marshal::preview_for_error;
use crate::lua::marshal::{expected_one_of, out_of_range};

const DEFAULT_DEPTH: i64 = 3;
/// A freedesktop "normal" thumbnail's edge, so the default hits a thumbnail already on disk.
const DEFAULT_RESCALE: i64 = 128;

/// A call's swatches, `None` on failure.
type PaletteResult = Option<Vec<PaletteSwatch>>;

// `share` is the fraction of counted pixels, so a config can weigh colourfulness against coverage.
lua_shape! {
    #[record = "PaletteSwatch"]
    pub(crate) struct PaletteSwatch {
        /// `#RRGGBB`.
        color: String as crate::layout::node::prop::Color,
        /// Fraction of the counted (non-transparent) pixels, 0 to 1.
        share: f64,
    }
}

/// `palette.quantize`'s `opts`, read field by field against its own ranges.
struct Options;

spelled!(Options => r#"{ depth?: integer, method?: "celebi"|"wu", rescale?: integer, [string]: "no such property" }"#);

/// `palette.quantize`'s `image`.
enum Image {
    Path(String),
    Icon(Table),
}

spelled!(Image => r#"string|{ icon: string|string[], [string]: "no such property" }"#);

impl FromLua for Image {
    fn from_lua(value: Value, lua: &Lua) -> mlua::Result<Self> {
        match value {
            Value::Table(table) => Ok(Image::Icon(table)),
            Value::String(_) => String::from_lua(value, lua).map(Image::Path),
            other => Err(mlua::Error::FromLuaConversionError {
                from: other.type_name(),
                to: "a string or a table".to_string(),
                message: None,
            }),
        }
    }
}

impl Image {
    fn source(self) -> mlua::Result<Source> {
        let table = match self {
            Image::Path(path) => return super::marshal::absolute_path("palette.quantize", &path).map(Source::File),
            Image::Icon(table) => table,
        };
        super::marshal::only_keys(&table, &["icon"])
            .map_err(|detail| mlua::Error::runtime(format!("palette.quantize: image: {detail}")))?;
        icon_names("icon", &table.get("icon")?)
            .map(Source::Icon)
            .map_err(|err| mlua::Error::runtime(format!("palette.quantize: image: {err}")))
    }
}

#[derive(Clone)]
pub struct PaletteRegistry {
    calls: Calls<PaletteResult>,
    /// Icon jobs until the next `poll`: `icon_theme` reaches the lookup only once its evaluation is
    /// applied, so one started during it could look in the last theme.
    ///
    /// ponytail: at login the settings portal can name the desktop's theme after that poll, and the
    /// config is not told. Hold the jobs for the first `IconTheme` frame if a wrong colour is reported.
    waiting: Rc<RefCell<Vec<(u64, Job)>>>,
    cache_root: Option<PathBuf>,
}

impl PaletteRegistry {
    pub fn new(waker: Option<crate::wake::Waker>) -> Self {
        Self::with_cache_root(waker, thumbnails::cache_dir())
    }

    fn with_cache_root(waker: Option<crate::wake::Waker>, cache_root: Option<PathBuf>) -> Self {
        Self { calls: Calls::new(waker, false), waiting: Rc::default(), cache_root }
    }

    fn quantize(&self, source: Source, depth: u8, method: Method, rescale: u32, on_done: Function) -> PaletteHandle {
        let cache_root = self.cache_root.clone();
        let is_icon = matches!(source, Source::Icon(_));
        let (id, job) = self.calls.submit(Some(on_done), move || {
            match quantize(&source, depth, method, rescale, cache_root.as_deref()) {
                Ok(buckets) => {
                    let total: u32 = buckets.iter().map(|(count, _)| count).sum();
                    Some(
                        buckets
                            .into_iter()
                            .map(|(count, rgb)| PaletteSwatch {
                                color: format!("#{:06X}", rgb.as_u32()),
                                share: f64::from(count) / f64::from(total),
                            })
                            .collect(),
                    )
                }
                Err(err) => {
                    warn!("palette.quantize({source}): {err}");
                    None
                }
            }
        });
        if let Some(job) = job {
            if is_icon {
                self.waiting.borrow_mut().push((id, job));
                self.calls.wake();
            } else {
                self.spawn(id, job);
            }
        }
        PaletteHandle { id, calls: self.calls.clone() }
    }

    /// Drops every pending callback at an evaluation boundary; their decodes still finish and are discarded.
    pub fn clear(&self) {
        self.waiting.take();
        self.calls.clear();
    }

    /// Starts the waiting icon jobs, then runs each finished call's callback once; a cancelled id is dropped.
    pub fn poll(&self) {
        self.waiting.take().into_iter().for_each(|(id, job)| self.spawn(id, job));
        self.calls.poll(|id, on_done, swatches| {
            call_logged(on_done, swatches, format_args!("palette.quantize(id={id}): callback"));
        });
    }

    // ponytail: a thread per call, outside the image pool's `Budget`, so a quantize can briefly
    // push decodes past `DECODE_POOL_BYTES`. Share the `Budget` if that is ever measured.
    fn spawn(&self, id: u64, job: Job) {
        // The stack an SVG within `rasterize_svg`'s limits may need.
        if let Err(err) = std::thread::Builder::new().stack_size(DECODE_STACK_BYTES).spawn(job) {
            warn!("palette.quantize: no thread to decode on: {err}");
            self.calls.finish(id, None);
        }
    }
}

pub struct PaletteHandle {
    id: u64,
    calls: Calls<PaletteResult>,
}

lua_class! {
    impl PaletteHandle {
        /// Drops the callback. The decode still finishes.
        fn cancel(_lua, this) {
            this.calls.cancel(this.id);
            Ok(())
        }
    }
}

fn method(opts: Option<&Table>) -> mlua::Result<Method> {
    let value = match opts {
        Some(opts) => opts.get::<Value>("method")?,
        None => Value::Nil,
    };
    let valid = Method::NAMES.map(|(name, _)| name);
    match value {
        Value::Nil => Ok(Method::Celebi),
        Value::String(name) => {
            Method::NAMES.into_iter().find(|(known, _)| name.as_bytes() == known.as_bytes()).map(|(_, m)| m).ok_or_else(
                || {
                    let got = preview_for_error(&Value::String(name.clone()));
                    let hint = expected_one_of(&valid, &name.to_string_lossy(), &got);
                    mlua::Error::runtime(format!("palette.quantize: options: `method` is not a method, {hint}"))
                },
            )
        }
        other => Err(mlua::Error::runtime(format!(
            "palette.quantize: options: `method` must be a string, got {}",
            preview_for_error(&other)
        ))),
    }
}

fn opt(opts: Option<&Table>, key: &str, default: i64) -> mlua::Result<i64> {
    Ok(match opts {
        Some(opts) => opts.get::<Option<i64>>(key)?.unwrap_or(default),
        None => default,
    })
}

pub fn register(lua: &Lua, registry: PaletteRegistry) -> mlua::Result<()> {
    super::luacats::lua_table!(lua, palette)?;
    lua_fn!(
        lua,
        /// Extracts an image's dominant colours off the Lua thread (ADR-0249). `on_done` gets them most common
        /// first, or `nil` on failure (logged). `on_done` runs unbudgeted.
        /// [docs](https://anasgets111.github.io/mantle/guide/scripting.html#palettequantize)
        fn palette.quantize(
            _lua,
            /// A local raster or SVG file, absolute or `~/` under `$HOME`, or `{ icon = name }` with what an `icon`
            /// node's `name` takes, a list of fallbacks included; anything else raises. No URL.
            image: Image,
            /// `depth` 0 to 8, default 3: up to `2^depth` colours. `method` `"celebi"` (default) or `"wu"`. `rescale` caps the longest edge before
            /// counting, default 128, `0` for full size; an SVG is drawn at that size, at most 512, which `0` means too. Out of range raises.
            opts: As<Option<Table>, Option<Options>>,
            on_done: fn(swatches: Option<Vec<PaletteSwatch>>),
        ) -> PaletteHandle {
            let (opts, on_done) = (opts.0, on_done.0);
            if let Some(opts) = &opts {
                super::marshal::only_keys(opts, &["depth", "method", "rescale"])
                    .map_err(|detail| mlua::Error::runtime(format!("palette.quantize: options: {detail}")))?;
            }
            let depth = opt(opts.as_ref(), "depth", DEFAULT_DEPTH)?;
            let method = method(opts.as_ref())?;
            let rescale = opt(opts.as_ref(), "rescale", DEFAULT_RESCALE)?;
            let Ok(depth @ 0..=8) = u8::try_from(depth) else {
                let range = out_of_range(0, 8, format!("integer {depth}"));
                return Err(mlua::Error::runtime(format!("palette.quantize: options: `depth` {range}")));
            };
            let Ok(rescale) = u32::try_from(rescale) else {
                let range = out_of_range(0, u32::MAX, format!("integer {rescale}"));
                return Err(mlua::Error::runtime(format!("palette.quantize: options: `rescale` {range}")));
            };
            Ok(registry.quantize(image.source()?, depth, method, rescale, on_done))
        }
    )?;
    super::scheme::register(lua)
}

#[cfg(test)]
mod tests {
    use super::super::calls::poll_until;
    use super::*;
    use crate::image::icons;

    /// A registry pointed at a tempdir cache root, never the real `$HOME/.cache`.
    fn lua_with_palette() -> (Lua, PaletteRegistry) {
        let lua = Lua::new();
        let cache = tempfile::tempdir().unwrap();
        let registry = PaletteRegistry::with_cache_root(None, Some(cache.path().to_path_buf()));
        register(&lua, registry.clone()).unwrap();
        (lua, registry)
    }

    #[test]
    fn quantize_returns_a_handle_and_the_callback_fires_with_swatches() {
        let (lua, registry) = lua_with_palette();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("solid.png");
        ::image::RgbaImage::from_pixel(4, 4, ::image::Rgba([10, 20, 30, 255])).save(&path).unwrap();

        // An icon may be a path too; its job starts at the first `poll`.
        lua.load(format!("palette.quantize({{ icon = {path:?} }}, nil, function(colors) icon = colors[1].color end)"))
            .exec()
            .unwrap();
        poll_until(|| registry.poll(), || lua.load("return icon == '#0A141E'").eval().unwrap());

        lua.load(format!(r#"handle = palette.quantize({path:?}, nil, function(colors) probe = colors end)"#))
            .exec()
            .unwrap();
        let is_userdata: bool = lua.load("return type(handle) == \"userdata\"").eval().unwrap();
        assert!(is_userdata, "palette.quantize must return a userdata handle");

        poll_until(|| registry.poll(), || lua.load("return probe ~= nil").eval().unwrap());
        let (color, share): (String, f64) = lua.load("return probe[1].color, probe[1].share").eval().unwrap();
        assert_eq!(
            (color.as_str(), share, lua.load("return #probe").eval::<i64>().unwrap()),
            ("#0A141E", 1.0, 1),
            "nil opts use the defaults, and a solid image yields one colour"
        );
    }

    /// Its job waits for a `poll`, which an idle loop never runs unasked.
    #[test]
    fn an_icon_call_wakes_the_loop() {
        let waker = crate::wake::Waker::new().unwrap();
        let lua = Lua::new();
        register(&lua, PaletteRegistry::with_cache_root(Some(waker.clone()), None)).unwrap();
        lua.load(r#"palette.quantize({ icon = "/gone.png" }, nil, function() end)"#).exec().unwrap();
        let mut fds = [nix::poll::PollFd::new(waker.fd(), nix::poll::PollFlags::POLLIN)];
        assert_eq!(nix::poll::poll(&mut fds, nix::poll::PollTimeout::ZERO).unwrap(), 1);
    }

    /// The job runs here, not on a worker: a test's icon theme is its thread's.
    #[test]
    fn an_icon_is_looked_up_in_the_theme_its_evaluation_declares() {
        let data = tempfile::tempdir().unwrap();
        for (theme, name, color) in
            [("QuantizeOld", "app", "#0000ff"), ("QuantizeNew", "app", "#00ff00"), ("QuantizeNew", "other", "#ff0000")]
        {
            let dir = data.path().join("icons").join(theme);
            std::fs::create_dir_all(dir.join("apps")).unwrap();
            let index = "[Icon Theme]\nDirectories=apps\n\n[apps]\nSize=128\nType=Fixed\n";
            std::fs::write(dir.join("index.theme"), index).unwrap();
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8"><circle cx="4" cy="4" r="3" fill="{color}"/></svg>"#
            );
            std::fs::write(dir.join(format!("apps/quantize-{name}.svg")), svg).unwrap();
        }
        icons::FIXTURE_DATA_DIR.set(Some(data.path().to_path_buf()));
        let (lua, registry) = lua_with_palette();
        for (icon, expected) in [
            (r#""quantize-app""#, "#00FF00"),
            (r#"{ "quantize-gone", "quantize-other", "quantize-app" }"#, "#FF0000"),
            (r#""quantize-gone""#, "nil"),
        ] {
            icons::reload(Some("QuantizeOld".into()));
            lua.load(format!(
                "probe = nil palette.quantize({{ icon = {icon} }}, nil, function(found)
                    probe = found and #found == 1 and found[1].color or tostring(found)
                end)"
            ))
            .exec()
            .unwrap();
            icons::reload(Some("QuantizeNew".into()));
            registry.waiting.take().into_iter().for_each(|(_, job)| job());
            registry.poll();
            assert_eq!(lua.globals().get::<Option<String>>("probe").unwrap().as_deref(), Some(expected), "{icon}");
        }
    }

    #[test]
    fn an_image_that_is_no_path_or_icon_raises() {
        let (lua, _) = lua_with_palette();
        for (image, expected) in [
            (r#"{ icon = "a", size = 2 }"#, "palette.quantize: image: unknown key `size`"),
            ("{}", "expected a string or a list of strings, got nil"),
            ("{ icon = 5 }", "expected a string or a list of strings, got integer 5"),
            ("{ icon = { 5 } }", "`icon[1]` must be string, got integer 5"),
            ("5", "bad argument #1 (image): expected a string or a table, got integer"),
            (r#""icon.svg""#, "palette.quantize: "),
        ] {
            let call = format!("palette.quantize({image}, nil, function() end)");
            let err = lua.load(call).exec().unwrap_err().to_string();
            assert!(err.contains(expected), "{image}: {err}");
        }
    }

    /// Both a handle's `cancel` and the evaluation boundary's `clear`.
    #[test]
    fn cancel_or_a_new_evaluation_suppresses_the_callback() {
        let cancels: [fn(&Lua, &PaletteRegistry); 2] =
            [|lua, _| lua.load("handle:cancel()").exec().unwrap(), |_, registry| registry.clear()];
        for cancel in cancels {
            let (lua, registry) = lua_with_palette();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("solid.png");
            ::image::RgbaImage::from_pixel(4, 4, ::image::Rgba([1, 2, 3, 255])).save(&path).unwrap();

            lua.load(format!(r#"handle = palette.quantize({path:?}, nil, function(colors) probe = colors end)"#))
                .exec()
                .unwrap();
            registry.calls.replay(|| cancel(&lua, &registry));
            registry.poll();
            let is_nil: bool = lua.load("return probe == nil").eval().unwrap();
            assert!(is_nil, "a cancelled callback must never run");
        }
    }
}
