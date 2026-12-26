//! Whether anyone but root can change what a login screen runs.
//!
//! Hard-coded policy, because it is a security invariant every config must get: after a login the
//! config and the session files pick what greetd runs as that user, so an account that can edit
//! either can run commands as everyone who logs in.

use std::collections::HashSet;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use nix::libc::{S_ISVTX, S_IWGRP, S_IWOTH};
use nix::unistd::Uid;

/// Refuses a config someone but root can edit: `config_dir`, anything in it (`require` loads any
/// `.lua` there), every directory above either, and wherever a symlink among them leads.
///
/// Checked once, at start: only root can change the answer after that.
pub fn refuse_editable(config_dir: &Path) -> Result<(), String> {
    if Uid::effective().is_root() {
        return Err("it runs as root. Set `user` in greetd's config.toml to an account of its own".into());
    }
    Walk::new(&on_disk).config(config_dir)
}

/// Refuses a session file or directory by the rule of [`refuse_editable`], without what a directory
/// holds.
pub fn refuse_editable_session(path: &Path) -> Result<(), String> {
    Walk::new(&on_disk).entry(path).map(drop)
}

/// The owner and mode of a path. Tests pass their own: they cannot make files root owns.
type Owner<'a> = &'a dyn Fn(&Path, &Metadata) -> (u32, u32);

fn on_disk(_: &Path, found: &Metadata) -> (u32, u32) {
    (found.uid(), found.mode())
}

struct Walk<'a> {
    owner: Owner<'a>,
    seen: HashSet<PathBuf>,
    listed: HashSet<PathBuf>,
}

impl<'a> Walk<'a> {
    fn new(owner: Owner<'a>) -> Self {
        Self { owner, seen: HashSet::new(), listed: HashSet::new() }
    }

    fn config(&mut self, dir: &Path) -> Result<(), String> {
        // `$MANTLE_CONFIG_DIR` may be relative, which would hide the directories above it.
        let dir = &std::path::absolute(dir).map_err(|err| unchecked(dir, &err))?;
        self.contents(dir).map_err(|why| {
            let dir = dir.display();
            format!(
                "{why}.\nWhoever can edit a login screen's config can run commands as anyone who logs in, so root must \
                 own it and every directory above it, and nobody else may write there. Keep it in /etc/greetd/mantle, \
                 or fix this one with `chown -R root:root {dir}; chmod -R go-w {dir}`"
            )
        })
    }

    /// [`Self::reach`], and nobody else may add to a directory. Returns where `path` leads, or `None`
    /// for a missing one, which only root can then make.
    fn entry(&mut self, path: &Path) -> Result<Option<PathBuf>, String> {
        self.reach(path, false)?;
        match path.canonicalize().and_then(|real| Ok((real.symlink_metadata()?, real))) {
            Ok((found, real)) => self.judge(&real, &found, false).map(|()| Some(real)),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(unchecked(path, &err)),
        }
    }

    /// `path` and every directory above it, following each symlink on the way. `missing` when a file
    /// that is not there yet would go into `path`.
    fn reach(&mut self, path: &Path, mut missing: bool) -> Result<(), String> {
        for at in path.ancestors() {
            if !self.seen.insert(at.to_path_buf()) && !missing {
                break;
            }
            let found = match at.symlink_metadata() {
                Ok(found) => found,
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    missing = true;
                    continue;
                }
                Err(err) => return Err(unchecked(at, &err)),
            };
            self.judge(at, &found, !missing)?;
            if found.is_symlink() {
                let target = at.read_link().map_err(|err| unchecked(at, &err))?;
                self.reach(&at.parent().unwrap_or(at).join(target), missing)?;
            }
            missing = false;
        }
        Ok(())
    }

    /// `held` when all that matters in a directory is an entry it already has. Its sticky bit then
    /// answers for a group that may write there, as in `/nix/store`: only root replaces root's.
    fn judge(&self, at: &Path, found: &Metadata, held: bool) -> Result<(), String> {
        let (uid, mode) = (self.owner)(at, found);
        if uid != 0 {
            return Err(format!("{} belongs to user {uid}, not root", at.display()));
        }
        // An ACL grants no more than the group bits show, which are its mask. A link has no mode.
        let sticky = held && found.is_dir() && mode & S_ISVTX != 0;
        let others = if sticky { S_IWOTH } else { S_IWGRP | S_IWOTH };
        if !found.is_symlink() && mode & others != 0 {
            return Err(format!("{} can be written by users other than root", at.display()));
        }
        Ok(())
    }

    fn contents(&mut self, dir: &Path) -> Result<(), String> {
        let Some(real) = self.entry(dir)? else { return Ok(()) };
        // A link back up would otherwise list forever.
        if !real.is_dir() || !self.listed.insert(real.clone()) {
            return Ok(());
        }
        for entry in real.read_dir().map_err(|err| unchecked(&real, &err))? {
            self.contents(&entry.map_err(|err| unchecked(&real, &err))?.path())?;
        }
        Ok(())
    }
}

fn unchecked(path: &Path, err: &std::io::Error) -> String {
    format!("cannot check who can edit {}: {err}", path.display())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// Everything is root's and closed, but for `path`, which has `uid` and `mode`.
    fn all_roots_but(path: PathBuf, uid: u32, mode: u32) -> impl Fn(&Path, &Metadata) -> (u32, u32) {
        move |at, found| {
            // Link targets are reached by paths such as `etc/config/../../shared`.
            let at = if found.is_symlink() { at.to_path_buf() } else { at.canonicalize().unwrap() };
            if at == path { (uid, mode) } else { (0, 0o755) }
        }
    }

    #[test]
    fn an_editable_file_is_found_in_the_config_above_it_and_behind_its_links() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        for dir in ["etc/config/widgets", "shared/lib", "links"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in ["etc/config/shell.lua", "etc/config/widgets/bar.lua", "shared/lib/extra.lua"] {
            std::fs::write(root.join(file), "").unwrap();
        }
        symlink("../../shared/lib", root.join("etc/config/lib")).unwrap();
        symlink("..", root.join("etc/config/widgets/up")).unwrap();
        symlink("../etc/config", root.join("links/config")).unwrap();
        symlink("later/new.lua", root.join("shared/dangling.lua")).unwrap();
        symlink("../../shared/dangling.lua", root.join("etc/config/dangling.lua")).unwrap();
        let config = root.join("links/config");
        let walk = |path: &str, uid, mode| Walk::new(&all_roots_but(root.join(path), uid, mode)).config(&config);

        assert_eq!(walk("elsewhere", 1000, 0o777), Ok(()));
        for path in [
            "etc/config/shell.lua",
            "etc/config/widgets",
            "etc/config/widgets/bar.lua",
            "etc",
            "links",
            "links/config",
            "shared",
            "shared/lib/extra.lua",
        ] {
            let why = walk(path, 1000, 0o755).expect_err(path);
            let name = path.rsplit('/').next().unwrap();
            assert!(why.contains(&format!("/{name} belongs to user 1000")), "{path}: {why}");
            assert!(why.contains("chown -R root:root"), "names the fix: {why}");
        }
        for (path, mode, refused) in [
            ("etc/config/shell.lua", 0o664, true),
            ("etc/config/shell.lua", 0o646, true),
            ("etc/config/widgets", 0o1775, true),
            ("etc", 0o1777, true),
            ("etc", 0o1775, false),
            // The dangling link's target could be put there.
            ("shared", 0o1775, true),
            ("links/config", 0o777, false),
        ] {
            assert_eq!(walk(path, 0, mode).is_err(), refused, "{path} {mode:o}");
        }

        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let above = Walk::new(&all_roots_but(cwd, 1000, 0o755)).config(Path::new("missing"));
        assert!(above.is_err(), "a relative config is checked up from the working directory");

        // A file missing behind a link to such a directory could be put there too.
        symlink("shared", root.join("store")).unwrap();
        for (path, refused) in [("store/new.lua", true), ("store/lib", false)] {
            let owner = all_roots_but(root.join("shared"), 0, 0o1775);
            assert_eq!(Walk::new(&owner).entry(&root.join(path)).is_err(), refused, "{path}");
        }

        let roots = all_roots_but(root.join("elsewhere"), 0, 0);
        assert_eq!(Walk::new(&roots).config(&root.join("missing")), Ok(()), "reported where the config is loaded");
        let unreadable = root.join("etc/config/shell.lua/below-a-file");
        let why = Walk::new(&roots).reach(&unreadable, false).expect_err("what cannot be checked is refused");
        assert!(why.starts_with(&format!("cannot check who can edit {}", unreadable.display())), "{why}");
    }
}
