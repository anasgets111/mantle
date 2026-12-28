//! The freedesktop thumbnail cache, read and written (ADR-0122). `file:///a/b.jpg` maps to
//! `$XDG_CACHE_HOME/thumbnails/<size>/<md5 of URI>.png`, with longest edge `normal` (128), `large`
//! (256), `x-large` (512), or `xx-large` (1024), plus source URI and mtime in `tEXt`. Nautilus,
//! Thunar, GTK file choosers, and this picker share it, so either side can open an already-seen
//! folder without decoding again.
//!
//! Implemented: layout, URI hashing, `Thumb::URI`/`Thumb::MTime`/`Thumb::Size` write and read
//! checks, temp-file-and-rename with `0600` files and `0700` dirs. Not implemented: `fail/` (a
//! decode miss is `Slot::Failed` for this generation) or `/usr/share/thumbnails` lookup.

use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

/// Spec sizes, smallest first, as (directory name, longest edge).
const SIZES: [(&str, u32); 4] = [("normal", 128), ("large", 256), ("x-large", 512), ("xx-large", 1024)];

/// The `Software` Mantle signs with. [`UNTURNED`] thumbnails ignored the photo's EXIF orientation.
const SOFTWARE: &str = "Mantle/2";
const UNTURNED: &str = "Mantle";

/// Smallest spec size covering `box_px`'s longer edge, or `None` for a wallpaper-sized box.
pub fn size_for(box_px: (u32, u32)) -> Option<(&'static str, u32)> {
    let longest = box_px.0.max(box_px.1);
    SIZES.iter().copied().find(|(_, px)| *px >= longest)
}

/// `$XDG_CACHE_HOME`, then `$HOME/.cache`, else nothing. Without it every decode is full.
pub fn cache_dir() -> Option<PathBuf> {
    shared::xdg_dir("XDG_CACHE_HOME", ".cache")
}

/// `file://` plus GLib `g_filename_to_uri` escaping, matching existing thumbnail hashes:
/// alphanumerics, `-_.!~*'()` and `/:@&=+$,` pass; spaces, `#`, `%`, `?`, and bytes over 127 become
/// uppercase `%XX`. Escape bytes, not chars, so UTF-8 names hash by their bytes.
pub fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut uri = String::from("file://");
    for byte in path.as_os_str().as_bytes() {
        let keep = byte.is_ascii_alphanumeric() || b"-_.!~*'()/:@&=+$,".contains(byte);
        if keep {
            uri.push(*byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// The `dir`-size thumbnail path for `uri` under `cache_root`.
pub fn thumbnail_path(cache_root: &Path, dir: &str, uri: &str) -> PathBuf {
    cache_root.join("thumbnails").join(dir).join(format!("{:x}.png", md5::compute(uri)))
}

/// A temp name no other writer can pick: unique within this process by the counter, and across
/// processes by the pid. A pid-and-mtime name collided across the decode workers for sources
/// unpacked in the same second, and the loser's cleanup unlinked the winner's temp. The final name
/// (an md5 of the URI) is shared by writers racing on one source, so uniqueness comes from the writer.
fn temp_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(".mantle-{}-{}.png.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

/// A `0600` temp file in `dir` that this call owns, so the caller's cleanup can only ever unlink
/// its own partial write. An orphan from a killed process with a reused pid refuses at most one
/// write: the counter moves on.
fn create_temp(dir: &Path) -> io::Result<(PathBuf, std::fs::File)> {
    use std::os::unix::fs::OpenOptionsExt;
    let temp = dir.join(temp_name());
    let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
    Ok((temp, file))
}

/// One source file's slot: path, freshness metadata, and longest edge.
pub struct Slot {
    path: PathBuf,
    uri: String,
    mtime_secs: i64,
    /// The source's length: `Thumb::MTime` is whole seconds, and a rewrite within one is the same.
    size: u64,
    /// The longest edge the thumbnail is made at.
    pub px: u32,
}

impl Slot {
    /// The slot for `source` at the spec size covering `box_px`, or `None` when the box is past
    /// the largest size or the source cannot be stat'd (there is no mtime to validate against).
    pub fn for_file(cache_root: &Path, source: &Path, box_px: (u32, u32)) -> Option<Slot> {
        let (dir, px) = size_for(box_px)?;
        let metadata = std::fs::metadata(source).ok()?;
        let mtime_secs = metadata.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
        let uri = file_uri(source);
        Some(Slot { path: thumbnail_path(cache_root, dir, &uri), uri, mtime_secs, size: metadata.len(), px })
    }

    /// Straight RGBA8 pixels if `Thumb::MTime` matches the source. Missing mtime is untrusted per
    /// spec. `png` reads text and `image` reads pixels, one open each; a 256px PNG is too small to
    /// justify a second decoder.
    pub fn read_valid(&self) -> Option<(Vec<u8>, u32, u32)> {
        // A FIFO any process of this user plants here would block the open below for good.
        super::decode::refuse_irregular(&self.path).ok()?;
        let file = std::fs::File::open(&self.path).ok()?;
        let reader = png::Decoder::new(BufReader::new(file)).read_info().ok()?;
        let text = &reader.info().uncompressed_latin1_text;
        let mtime = text.iter().find(|chunk| chunk.keyword == "Thumb::MTime")?;
        if mtime.text.trim().parse::<i64>().ok()? != self.mtime_secs {
            return None;
        }
        // Another `Thumb::URI` means a hash collision or copied cache; another `Thumb::Size`, a
        // rewrite within the mtime's second. Either missing is allowed when mtime matches.
        let size = self.size.to_string();
        if text.iter().any(|chunk| {
            (chunk.keyword == "Thumb::URI" && chunk.text != self.uri)
                || (chunk.keyword == "Thumb::Size" && chunk.text.trim() != size)
                || (chunk.keyword == "Software" && chunk.text == UNTURNED)
        }) {
            return None;
        }
        drop(reader);
        // `px` binds the decoder, not this header: the decode opens the path a second time, and any
        // process of this user can put a full-size PNG there. `Free` takes no pool permit, which is
        // safe because a thumbnail bounded by its slot size never approaches the pool budget (ADR-0187).
        let decoded = super::decode::decode_within_limits(&self.path, self.px, super::Charge::Free, &|| true)
            .ok()?
            .0
            .into_rgba8();
        let (width, height) = decoded.dimensions();
        Some((decoded.into_raw(), width, height))
    }

    /// Writes straight-alpha `rgba` as the spec requires: `0700` dir, `0600` temp beside the final
    /// file, then rename, so readers never see a partial PNG.
    pub fn write(&self, rgba: &[u8], width: u32, height: u32) -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = self.path.parent().ok_or_else(|| io::Error::other("thumbnail path has no parent"))?;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let (temp, file) = create_temp(dir)?;
        let result = (|| -> io::Result<()> {
            let mut encoder = png::Encoder::new(io::BufWriter::new(file), width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.add_text_chunk("Thumb::URI".to_string(), self.uri.clone()).map_err(io::Error::other)?;
            encoder
                .add_text_chunk("Thumb::MTime".to_string(), self.mtime_secs.to_string())
                .map_err(io::Error::other)?;
            encoder.add_text_chunk("Thumb::Size".to_string(), self.size.to_string()).map_err(io::Error::other)?;
            encoder.add_text_chunk("Software".to_string(), SOFTWARE.to_string()).map_err(io::Error::other)?;
            let mut writer = encoder.write_header().map_err(io::Error::other)?;
            writer.write_image_data(rgba).map_err(io::Error::other)?;
            writer.finish().map_err(io::Error::other)?;
            std::fs::rename(&temp, &self.path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_uri_escapes_what_glib_escapes_and_keeps_what_it_keeps() {
        assert_eq!(file_uri(Path::new("/a/b.png")), "file:///a/b.png");
        assert_eq!(file_uri(Path::new("/a/my wall #2 (v1)'s.png")), "file:///a/my%20wall%20%232%20(v1)'s.png");
        assert_eq!(file_uri(Path::new("/a/é.png")), "file:///a/%C3%A9.png");
        assert_eq!(file_uri(Path::new("/a/x,y:z@w=v+u$t.png")), "file:///a/x,y:z@w=v+u$t.png");
    }

    #[test]
    fn a_written_thumbnail_reads_back_while_the_source_is_unchanged_and_not_after_it_moves_on() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("wall.png");
        ::image::RgbaImage::from_pixel(4, 2, ::image::Rgba([1, 2, 3, 255])).save(&source).unwrap();
        let cache = dir.path().join("cache");

        let slot = Slot::for_file(&cache, &source, (100, 100)).unwrap();
        assert_eq!(slot.px, 128);
        assert!(slot.read_valid().is_none(), "nothing written yet");

        let pixels = vec![9u8, 8, 7, 255, 6, 5, 4, 255];
        slot.write(&pixels, 2, 1).unwrap();
        assert!(slot.path.starts_with(cache.join("thumbnails/normal")));
        let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&slot.path).unwrap().permissions());
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(slot.read_valid(), Some((pixels.clone(), 2, 1)));

        // Rewritten within the same second, which `Thumb::MTime` cannot tell apart: the size can.
        let modified = std::fs::metadata(&source).unwrap().modified().unwrap();
        ::image::RgbaImage::from_pixel(8, 2, ::image::Rgba([1, 2, 3, 255])).save(&source).unwrap();
        std::fs::File::options().write(true).open(&source).unwrap().set_modified(modified).unwrap();
        let rewritten = Slot::for_file(&cache, &source, (100, 100)).unwrap();
        assert!(rewritten.read_valid().is_none(), "the thumbnail is of the 4x2 source");
        rewritten.write(&pixels, 2, 1).unwrap();
        assert_eq!(rewritten.read_valid(), Some((pixels.clone(), 2, 1)));

        // A later source mtime makes the thumbnail stale.
        let bumped = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options().write(true).open(&source).unwrap().set_modified(bumped).unwrap();
        let later = Slot::for_file(&cache, &source, (100, 100)).unwrap();
        assert!(later.read_valid().is_none());
    }

    /// Mantle signed these `Mantle` while it ignored EXIF orientation, so one may lie sideways.
    #[test]
    fn a_thumbnail_from_before_photos_were_turned_upright_is_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("wall.png");
        std::fs::write(&source, "x").unwrap();
        let slot = Slot::for_file(&dir.path().join("cache"), &source, (100, 100)).unwrap();
        std::fs::create_dir_all(slot.path.parent().unwrap()).unwrap();
        let signed = |software: &str| {
            let mut encoder = png::Encoder::new(std::fs::File::create(&slot.path).unwrap(), 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.add_text_chunk("Thumb::MTime".into(), slot.mtime_secs.to_string()).unwrap();
            encoder.add_text_chunk("Software".into(), software.into()).unwrap();
            encoder.write_header().unwrap().write_image_data(&[1, 2, 3, 255]).unwrap();
            slot.read_valid()
        };
        assert!(signed("GNOME::ThumbnailFactory").is_some());
        assert!(signed("Mantle").is_none());
        slot.write(&[1, 2, 3, 255], 1, 1).unwrap();
        assert!(slot.read_valid().is_some());
    }

    #[test]
    fn a_full_size_png_sitting_in_the_thumbnail_directory_is_refused_before_it_is_decoded() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("wall.png");
        ::image::RgbaImage::from_pixel(4, 2, ::image::Rgba([1, 2, 3, 255])).save(&source).unwrap();
        let cache = dir.path().join("cache");
        let slot = Slot::for_file(&cache, &source, (100, 100)).unwrap();
        assert_eq!(slot.px, 128);

        // Valid metadata, oversize pixels: what any other process of this user can drop into the
        // shared cache. The decode it would otherwise reach takes no pool permit.
        let big = vec![0u8; (200 * 200 * 4) as usize];
        slot.write(&big, 200, 200).unwrap();
        assert!(slot.read_valid().is_none(), "200px is not a 128px thumbnail");

        // At the size the directory promises it reads back, so the check is a ceiling and not a
        // refusal of everything.
        slot.write(&vec![7u8; (128 * 64 * 4) as usize], 128, 64).unwrap();
        assert!(slot.read_valid().is_some());
    }

    #[test]
    fn concurrent_writers_of_same_second_sources_all_land_their_thumbnails() {
        assert_ne!(temp_name(), temp_name(), "two writers must never pick the same temp");

        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let pixels = vec![9u8, 8, 7, 255];
        // Written back to back, so they share an mtime second the way an unpacked folder does.
        let sources: Vec<PathBuf> = (0..8)
            .map(|index| {
                let source = dir.path().join(format!("wall{index}.png"));
                ::image::RgbaImage::from_pixel(4, 2, ::image::Rgba([1, 2, 3, 255])).save(&source).unwrap();
                source
            })
            .collect();

        std::thread::scope(|scope| {
            for source in &sources {
                let cache = cache.clone();
                let pixels = pixels.clone();
                scope.spawn(move || {
                    Slot::for_file(&cache, source, (100, 100)).unwrap().write(&pixels, 1, 1).unwrap();
                });
            }
        });

        for source in &sources {
            let slot = Slot::for_file(&cache, source, (100, 100)).unwrap();
            assert_eq!(slot.read_valid(), Some((pixels.clone(), 1, 1)), "{} lost its thumbnail", source.display());
        }
    }
}
