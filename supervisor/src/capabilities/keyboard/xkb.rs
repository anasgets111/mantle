//! Layout codes and short names from xkeyboard-config's registry, `rules/evdev.xml`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use shared::state::keyboard::KeyboardLayout;
use shared::warn;

const FIELD: &str = "\x1f";
const ROW: &str = "\x1e";

/// Where xkeyboard-config installs its registry.
pub const RULES: &str = "/usr/share/X11/xkb/rules/evdev.xml";

/// Read once, on the first lookup. That is the compositor reader's thread, never the main task.
pub struct Registry {
    path: PathBuf,
    /// `name`, `code` and `short` a row: 600 rows live for the session, and strings of their own
    /// take five times the room. XML allows neither separator in a name.
    layouts: OnceLock<Box<str>>,
}

impl Registry {
    pub fn new(path: &Path) -> Self {
        Self { path: path.to_path_buf(), layouts: OnceLock::new() }
    }

    /// Every layout as `[name, code, short]`, an unknown short name empty.
    fn layouts(&self) -> impl Iterator<Item = [&str; 3]> {
        let rows = self.layouts.get_or_init(|| {
            let xml = std::fs::read_to_string(&self.path).map_err(|err| err.to_string());
            xml.and_then(|xml| parse(&xml).map_err(|err| err.to_string())).unwrap_or_else(|err| {
                warn!("cannot read {:?}; layout codes and short names may be missing: {err}", self.path);
                Box::default()
            })
        });
        rows.split_terminator(ROW).filter_map(|row| {
            let mut fields = row.splitn(3, FIELD);
            Some([fields.next()?, fields.next()?, fields.next()?])
        })
    }

    /// The layout a compositor calls `name`. Two layouts can share a name ("Mara" is both
    /// `mm(mara)` and `in(mara)`), which leaves the code unknown.
    pub fn named(&self, name: &str) -> KeyboardLayout {
        let mut hits = self.layouts().filter(|[known, ..]| *known == name);
        match (hits.next(), hits.next()) {
            (Some(row), None) => layout(row),
            _ => KeyboardLayout { name: name.to_string(), ..KeyboardLayout::default() },
        }
    }

    /// The layout a compositor configured as `layout` and `variant`; an empty `variant` is none.
    pub fn coded(&self, layout: &str, variant: &str) -> KeyboardLayout {
        let code = code(layout, variant);
        let known = self.layouts().find(|[_, known, _]| *known == code).map(self::layout);
        known.unwrap_or_else(|| KeyboardLayout { code: Some(code), ..KeyboardLayout::default() })
    }
}

fn layout([name, code, short]: [&str; 3]) -> KeyboardLayout {
    let short = (!short.is_empty()).then(|| short.to_string());
    KeyboardLayout { name: name.to_string(), code: Some(code.to_string()), short }
}

/// xkb's own spelling, as `xkb_symbols` includes write it.
fn code(layout: &str, variant: &str) -> String {
    if variant.is_empty() { layout.to_string() } else { format!("{layout}({variant})") }
}

fn parse(xml: &str) -> Result<Box<str>, roxmltree::Error> {
    // The file opens with a DOCTYPE, which roxmltree refuses by default.
    let options = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
    let document = roxmltree::Document::parse_with_options(xml, options)?;
    let mut layouts = String::new();
    for layout in document.descendants().filter(|node| node.has_tag_name("layout")) {
        let Some(name) = field(layout, "name") else { continue };
        let short = field(layout, "shortDescription");
        let variants = layout.descendants().filter(|node| node.has_tag_name("variant"));
        let variants = variants.filter_map(|variant| Some((variant, field(variant, "name")?)));
        for (item, variant) in std::iter::once((layout, "")).chain(variants) {
            let description = field(item, "description").unwrap_or_default();
            let short = field(item, "shortDescription").or(short).unwrap_or_default();
            layouts.extend([description, FIELD, &code(name, variant), FIELD, short, ROW]);
        }
    }
    Ok(layouts.into_boxed_str())
}

/// Text of `tag` in the `configItem` of a `layout` or `variant`.
fn field<'a>(item: roxmltree::Node<'a, '_>, tag: &str) -> Option<&'a str> {
    let config = item.children().find(|node| node.has_tag_name("configItem"))?;
    config.children().find(|node| node.has_tag_name(tag))?.text()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Modelled on xkeyboard-config's file, DOCTYPE and comments included.
    pub(crate) const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/evdev.xml");

    pub(crate) fn layout(name: &str, code: Option<&str>, short: Option<&str>) -> KeyboardLayout {
        KeyboardLayout { name: name.to_string(), code: code.map(str::to_string), short: short.map(str::to_string) }
    }

    #[test]
    fn a_name_resolves_to_its_code_and_short_name_or_to_neither() {
        let registry = Registry::new(Path::new(FIXTURE));
        for want in [
            layout("English (US)", Some("us"), Some("en")),
            layout("Cherokee", Some("us(chr)"), Some("chr")),
            layout("English (US, intl.)", Some("us(intl)"), Some("en")),
            layout("A user-defined custom Layout", Some("custom"), None),
            layout("Mara", None, None),
            layout("Klingon", None, None),
            layout("", None, None),
            // A keyboard model, not a layout.
            layout("Generic 105-key PC", None, None),
        ] {
            assert_eq!(registry.named(&want.name), want);
        }
    }

    #[test]
    fn a_configured_code_finds_its_names_and_stands_alone_without_them() {
        let registry = Registry::new(Path::new(FIXTURE));
        assert_eq!(registry.coded("us", ""), layout("English (US)", Some("us"), Some("en")));
        assert_eq!(registry.coded("us", "intl"), layout("English (US, intl.)", Some("us(intl)"), Some("en")));
        assert_eq!(registry.coded("us", "mine"), layout("", Some("us(mine)"), None));
    }

    #[test]
    fn a_missing_or_broken_file_leaves_names_unresolved() {
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("broken.xml");
        std::fs::write(&broken, "<xkbConfigRegistry><layoutList><layout>").unwrap();
        for path in [broken, dir.path().join("missing.xml")] {
            let registry = Registry::new(&path);
            assert_eq!(registry.named("English (US)"), layout("English (US)", None, None));
            assert_eq!(registry.coded("us", ""), layout("", Some("us"), None));
        }
    }
}
