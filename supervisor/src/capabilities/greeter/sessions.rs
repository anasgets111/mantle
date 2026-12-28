//! The sessions a login can start: `wayland-sessions` and `xsessions` desktop files.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use shared::state::greeter::GreeterSession;
use shared::{debug, warn};

use crate::capabilities::applications::entry::{flag, locale_chain, localized, parse_entry, tokenize_exec};
use crate::process::program_is_in;

/// A listed session and what greetd is asked to run for it.
#[derive(Debug, PartialEq, Eq)]
pub struct Session {
    pub shown: GreeterSession,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
}

/// Every session in the data directories `dirs`, an id in an earlier one hiding later ones. `path` is
/// where `TryExec` and `startx` are looked for. What `refuse` refuses is skipped, so one bad file
/// blocks no other login.
pub fn scan(
    dirs: &[PathBuf],
    locale: Option<&str>,
    path: &OsStr,
    refuse: &dyn Fn(&Path) -> Result<(), String>,
) -> Vec<Session> {
    let locales = locale_chain(locale);
    let trusted = |path: &Path| refuse(path).inspect_err(|why| warn!("sessions skipped: {why}")).is_ok();
    let startx = program_is_in(path, "startx");
    let mut found: BTreeMap<String, Option<Session>> = BTreeMap::new();
    for (dir, kind) in dirs.iter().flat_map(|dir| ["wayland-sessions", "xsessions"].map(|kind| (dir.join(kind), kind)))
    {
        let Ok(files) = std::fs::read_dir(&dir) else { continue };
        if kind == "xsessions" && !startx {
            debug!("{} skipped: startx is not installed", dir.display());
            continue;
        }
        if !trusted(&dir) {
            continue;
        }
        for file in files.flatten().map(|file| file.path()) {
            let Some(stem) = file.file_stem().and_then(|stem| stem.to_str()) else { continue };
            // Reading anything but a regular file, such as a FIFO, could block for good.
            if file.extension().is_some_and(|extension| extension == "desktop") && file.is_file() && trusted(&file) {
                let id = format!("{kind}/{stem}");
                found.entry(id.clone()).or_insert_with(|| read(&file, id, stem, &locales, path));
            }
        }
    }
    found.into_values().flatten().collect()
}

/// `None` for a file that is hidden, unreadable, not installed or names no command.
fn read(file: &Path, id: String, stem: &str, locales: &[String], path: &OsStr) -> Option<Session> {
    let entry = parse_entry(&std::fs::read_to_string(file).ok()?, locales)?.main;
    let x11 = id.starts_with("xsessions/");
    let missing = |program: &String| !program_is_in(path, program);
    if flag(&entry, "Hidden") || flag(&entry, "NoDisplay") || entry.get("TryExec").is_some_and(missing) {
        return None;
    }
    let (program, arguments) = tokenize_exec(entry.get("Exec")?)?;
    // greetd drops the class from the environment it passes on, so the command sets it. `startx` takes a
    // first word without a `/` as an argument for the default client.
    let wrapper = &["startx", "/usr/bin/env", "XDG_SESSION_CLASS=user"][usize::from(!x11)..];
    let words = wrapper.iter().map(ToString::to_string).chain([program]).chain(arguments);
    let mut env = vec![
        format!("XDG_SESSION_TYPE={}", if x11 { "x11" } else { "wayland" }),
        format!("XDG_SESSION_DESKTOP={stem}"),
    ];
    if let Some(names) = entry.get("DesktopNames") {
        env.push(format!("XDG_CURRENT_DESKTOP={}", names.trim_end_matches(';').replace(';', ":")));
    }
    let name = localized(&entry, "Name", locales).unwrap_or(stem).to_string();
    Some(Session { shown: GreeterSession { id, name }, cmd: words.map(|word| quote(&word)).collect(), env })
}

/// greetd joins `cmd` with spaces and hands it to `sh -c`, so each word is quoted for the shell.
fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn sessions_are_listed_once_and_their_words_survive_greetds_shell() {
        let [first, second] = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let write = |dir: &tempfile::TempDir, file: &str, body: &str| {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("[Desktop Entry]\n{body}")).unwrap();
        };
        let programs = tempfile::tempdir().unwrap();
        let program = |name: &str, mode| {
            let path = programs.path().join(name);
            std::fs::write(&path, "").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path.display().to_string()
        };
        program("startx", 0o755);
        write(
            &first,
            "wayland-sessions/a.desktop",
            "Name=A\nExec=printf \"%%s|\" \"two words\" $HOME it's\nDesktopNames=A;wlroots;",
        );
        write(&first, "wayland-sessions/gone.desktop", "Name=Gone\nExec=gone\nHidden=true");
        write(&second, "wayland-sessions/a.desktop", "Name=Shadowed\nExec=shadowed");
        write(&second, "wayland-sessions/gone.desktop", "Name=Gone\nExec=gone");
        write(&second, "xsessions/a.desktop", "Name=A on X\nExec=a\nTryExec=present");
        write(
            &second,
            "xsessions/b.desktop",
            &format!("Name=B\nExec=printenv XDG_SESSION_CLASS\nTryExec={}", program("present", 0o755)),
        );
        write(&second, "xsessions/missing.desktop", "Name=Missing\nExec=missing\nTryExec=/nowhere/missing");
        write(&second, "xsessions/unlisted.desktop", "Name=Unlisted\nExec=unlisted\nNoDisplay=true");
        write(&second, "xsessions/notes.txt", "Name=Notes\nExec=notes");
        write(&second, "xsessions/data.desktop", &format!("Name=Data\nExec=data\nTryExec={}", program("data", 0o644)));
        nix::unistd::mkfifo(&second.path().join("xsessions/fifo.desktop"), nix::sys::stat::Mode::S_IRWXU).unwrap();

        let dirs = [first.path().into(), second.path().into()];
        let any = |_: &Path| Ok(());
        let listed = |path: &OsStr, refuse: &dyn Fn(&Path) -> Result<(), String>| -> Vec<(String, String)> {
            scan(&dirs, None, path, refuse).into_iter().map(|s| (s.shown.id, s.shown.name)).collect()
        };
        let pair = |id: &str, name: &str| (id.to_string(), name.to_string());
        let (a, x, b) = (pair("wayland-sessions/a", "A"), pair("xsessions/a", "A on X"), pair("xsessions/b", "B"));
        let path = programs.path().as_os_str();
        assert_eq!(listed(path, &any), [a.clone(), x, b.clone()]);
        assert_eq!(
            listed(OsStr::new("/nowhere"), &any),
            std::slice::from_ref(&a),
            "no X11 session starts without startx"
        );
        // One bad file hides neither its directory nor a file it would shadow; a bad directory, only its own.
        let refuse = |bad: PathBuf| move |at: &Path| if at == bad { Err(String::from("not root's")) } else { Ok(()) };
        assert_eq!(listed(path, &refuse(second.path().join("xsessions/a.desktop"))), [a.clone(), b.clone()]);
        let shadowed = pair("wayland-sessions/a", "Shadowed");
        assert_eq!(listed(path, &refuse(first.path().join("wayland-sessions/a.desktop")))[0], shadowed);
        assert_eq!(listed(path, &refuse(second.path().join("xsessions"))), [a]);
        let sessions = scan(&dirs, None, path, &any);
        assert_eq!(
            sessions[0].env,
            ["XDG_SESSION_TYPE=wayland", "XDG_SESSION_DESKTOP=a", "XDG_CURRENT_DESKTOP=A:wlroots"]
        );
        assert_eq!(sessions[1].cmd, ["'startx'", "'/usr/bin/env'", "'XDG_SESSION_CLASS=user'", "'a'"]);

        // greetd's own launch line, in an environment it has taken the class out of.
        let run = |cmd: &[String]| {
            let line = format!("exec {}", cmd.join(" "));
            let run = std::process::Command::new("sh").args(["-c", &line]).env_remove("XDG_SESSION_CLASS").output();
            String::from_utf8(run.unwrap().stdout).unwrap()
        };
        assert_eq!(run(&sessions[0].cmd), "two words|$HOME|it's|");
        assert_eq!(sessions[0].cmd[..2], ["'/usr/bin/env'", "'XDG_SESSION_CLASS=user'"]);
        assert_eq!(run(&sessions[2].cmd[1..]), "user\n", "what startx runs");
    }
}
