//! `mantle log`: the shell's own stdout and stderr, kept somewhere a detached run can be read
//! from (ADR-0199).
//!
//! Every diagnostic in both binaries goes to stderr through `shared::log`, so this is `dup2` per
//! descriptor, not a logging framework. The Renderer inherits them through `process::spawn_group_leader`. A
//! descriptor replaced outright carries a panic to the file with no thread of ours in between; one
//! that had a destination of its own is drained by [`tee`] instead, which does.

use std::fs::File;
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use nix::sys::stat::fstat;
use nix::unistd::{dup2_stderr, dup2_stdout};

use crate::instance;

/// How often `--follow` looks for new bytes. inotify would want a runtime in a subcommand that has
/// none, and a fifth of a second is nobody's problem in a log reader.
const POLL: Duration = Duration::from_millis(200);

/// Sends stdout and stderr to the instance directory's log, whatever else they were going to.
///
/// Every shell gets a log, so `mantle log` never has to answer with an older run's. `/dev/null` is
/// the only destination with nothing to lose and is replaced; a terminal, redirect or pipe is one
/// someone chose and is copied to. Per descriptor, or `mantle >mine.log 2>/dev/null` would send
/// half of it to one place.
pub fn capture(dir: &Path) -> io::Result<Tees> {
    let file = File::create(dir.join(instance::LOG))?;
    let (stdout, stderr) = (io::stdout(), io::stderr());
    let streams: [(BorrowedFd, Redirect); 2] =
        [(stdout.as_fd(), |to| dup2_stdout(to)), (stderr.as_fd(), |to| dup2_stderr(to))];
    let (running, drained) = mpsc::channel();
    let mut originals = Vec::new();
    for (target, redirect) in streams {
        if goes_to_dev_null(target) {
            redirect(file.as_fd())?;
        } else {
            originals.push((target.try_clone_to_owned()?, redirect));
            tee(&file, target, redirect, running.clone())?;
        }
    }
    Ok(Tees { originals, drained })
}

/// How long an exit waits for the [`tee`]s: a child that outlives the shell can hold a pipe open.
const DRAIN: Duration = Duration::from_millis(500);

/// [`capture`]'s running [`tee`]s, whose threads an exit or exec ends with whatever they still hold.
#[must_use = "an exit without `finish` can lose the last lines"]
pub struct Tees {
    originals: Vec<(OwnedFd, Redirect)>,
    /// Disconnects once every tee has ended.
    drained: mpsc::Receiver<()>,
}

impl Tees {
    /// Puts back the streams that were teed, which ends their pipes, and waits for the tees to pass on
    /// what was in them. What those streams get afterwards misses the log.
    pub fn finish(self) {
        for (original, redirect) in &self.originals {
            let _ = redirect(original.as_fd());
        }
        let _ = self.drained.recv_timeout(DRAIN);
    }
}

/// Makes one standard stream a second name for its argument.
type Redirect = fn(BorrowedFd) -> nix::Result<()>;

/// Replaces `target` with a pipe, drained into both the log and where `target` pointed before.
///
/// ponytail: bytes still in the pipe when the process aborts reach neither, so a panic under a
/// terminal lands on screen but not in the file. Draining from a process that outlives the writer
/// would fix it, the way `MANTLE_PAM_WORKER` is already a second process.
fn tee(file: &File, target: BorrowedFd, redirect: Redirect, running: mpsc::Sender<()>) -> io::Result<()> {
    let mut original = File::from(target.try_clone_to_owned()?);
    // Asked before the pipe takes the descriptor's place, which is the last moment it is the truth.
    // `shared::log::init` asks the same question afterwards and gets `false`, which is what keeps
    // the file plain (ADR-0229) while the terminal still gets colour, from `paint` below.
    let colour = original.is_terminal();
    let (mut pipe, writer) = io::pipe()?;
    redirect(writer.as_fd())?;
    drop(writer);
    let mut file = file.try_clone()?;
    std::thread::Builder::new().name("mantle-log-tee".into()).spawn(move || {
        let _running = running;
        let mut chunk = [0; 8192];
        let mut pending = Vec::new();
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => return,
                Ok(read) if pump(&chunk[..read], &mut file, &mut original, colour, &mut pending).is_err() => return,
                Ok(_) => (),
                // A signal interrupting the read is not the writer leaving; anything else is.
                Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                Err(_) => return,
            }
        }
    })?;
    Ok(())
}

/// Writes `bytes` to the log verbatim and onward as `mantle log` would show them, holding a line
/// split across two reads in `pending`. Fails only when neither takes them: a closed terminal must
/// not stop the log, nor a full disk the terminal.
fn pump(
    bytes: &[u8],
    file: &mut impl Write,
    original: &mut impl Write,
    colour: bool,
    pending: &mut Vec<u8>,
) -> io::Result<()> {
    let logged = file.write_all(bytes);
    let shown = match colour {
        true => paint(&mut { bytes }, original, pending),
        false => original.write_all(bytes),
    };
    if shown.is_err() {
        // `paint` keeps what it could not write, and a closed terminal never takes it.
        pending.clear();
    }
    logged.or(shown)
}

/// `mantle log [--follow]`: `dir`'s log, until its Supervisor exits.
///
/// `colour` paints what the file deliberately does not hold (ADR-0229): the shell wrote these bytes
/// to a file, so it left them plain, and the terminal they are finally shown on is this process's.
///
/// Boxed, not `io::Result`: `main` prints errors with `Debug`, where an `io::Error` shows as its
/// struct rather than a sentence.
pub fn print(dir: &Path, follow: bool, colour: bool, out: &mut impl Write) -> Result<(), Box<dyn std::error::Error>> {
    let path = dir.join(instance::LOG);
    let mut file = File::open(&path).map_err(|err| format!("no log at {}: {err}", path.display()))?;
    let lock = File::open(dir.join(instance::LOCK))
        .map_err(|err| format!("{} has no lock, so its shell died starting: {err}", dir.display()))?;
    // Said once, before any of it is printed: without this a dead run's bytes are indistinguishable
    // from a live one's, and `--follow` returns at once looking like it simply caught up.
    if !instance::is_locked(&lock)? {
        eprintln!("mantle: no shell is writing {}; this is the last run's output", path.display());
    }
    match copy(&mut file, &lock, follow, colour, out) {
        // A reader that quits early (`head`, a pager) has seen all it wanted.
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        done => Ok(done?),
    }
}

/// [`print`]'s bytes, until the end of `file` or, when following, until `lock` is free.
fn copy(file: &mut File, lock: &File, follow: bool, colour: bool, out: &mut impl Write) -> io::Result<()> {
    let mut writer_left = false;
    let mut pending = Vec::new();
    loop {
        // Plain output stays a byte-for-byte copy, so `mantle log | grep` is what it always was.
        if colour {
            paint(file, out, &mut pending)?;
        } else {
            io::copy(file, out)?;
        }
        out.flush()?;
        if !follow || writer_left {
            // A final line the writer never terminated still has to be shown.
            out.write_all(&pending)?;
            out.flush()?;
            return Ok(());
        }
        // Read now, acted on after one more pass above, so a last line written between the copy
        // and the exit still prints.
        writer_left = !instance::is_locked(lock)?;
        if !writer_left {
            std::thread::sleep(POLL);
        }
    }
}

/// Copies whole lines, painting each. `pending` holds a line split across two reads, which
/// `--follow` produces whenever it catches the writer mid-line.
fn paint(from: &mut impl Read, to: &mut impl Write, pending: &mut Vec<u8>) -> io::Result<()> {
    from.read_to_end(pending)?;
    let Some(last) = pending.iter().rposition(|byte| *byte == b'\n') else { return Ok(()) };
    for line in pending[..=last].split_inclusive(|byte| *byte == b'\n') {
        match std::str::from_utf8(line) {
            Ok(text) => to.write_all(shared::log::colourise(text).as_bytes())?,
            Err(_) => to.write_all(line)?,
        }
    }
    pending.drain(..=last);
    Ok(())
}

fn goes_to_dev_null(fd: BorrowedFd) -> bool {
    fstat(fd).is_ok_and(|stat| std::fs::metadata("/dev/null").is_ok_and(|null| null.rdev() == stat.st_rdev))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_split_across_two_reads_is_painted_once_it_is_whole() {
        let (head, tail) = ("08:00:00 INFO  idle: notif", "y is live\n");
        let (mut log, mut terminal, mut pending) = (Vec::new(), Vec::new(), Vec::new());

        pump(head.as_bytes(), &mut log, &mut terminal, true, &mut pending).unwrap();
        assert!(terminal.is_empty(), "half a line cannot be painted yet");
        pump(tail.as_bytes(), &mut log, &mut terminal, true, &mut pending).unwrap();

        assert_eq!(String::from_utf8(log).unwrap(), format!("{head}{tail}"));
        assert_eq!(String::from_utf8(terminal).unwrap(), shared::log::colourise(&format!("{head}{tail}")));
    }

    #[test]
    fn a_closed_terminal_keeps_the_log_and_holds_nothing_back() {
        let (mut log, mut pending) = (Vec::new(), Vec::new());

        for line in [&b"one\n"[..], b"two\n"] {
            pump(line, &mut log, &mut Gone, true, &mut pending).unwrap();
        }

        assert_eq!(log, b"one\ntwo\n");
        assert!(pending.is_empty(), "every later line would pile up: {pending:?}");
    }

    #[test]
    fn one_read_of_many_lines_paints_each_and_keeps_the_unfinished_tail() {
        let (mut terminal, mut pending) = (Vec::new(), Vec::new());

        paint(&mut "a\nb\nc".as_bytes(), &mut terminal, &mut pending).unwrap();

        let painted = ["a\n", "b\n"].map(shared::log::colourise).concat();
        assert_eq!(String::from_utf8(terminal).unwrap(), painted);
        assert_eq!(pending, b"c");
    }

    /// A terminal or reader that has gone away.
    struct Gone;

    impl Write for Gone {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_reader_that_quits_early_ends_the_log_quietly() {
        let root = tempfile::tempdir().unwrap();
        let (dir, _held) = instance::claim(root.path(), 42, Path::new("/cfg")).unwrap();
        std::fs::write(dir.join(instance::LOG), "a line\n").unwrap();

        for colour in [false, true] {
            print(&dir, false, colour, &mut Gone).unwrap();
        }
    }

    #[test]
    fn a_follow_ends_when_its_supervisor_drops_the_lock() {
        let root = tempfile::tempdir().unwrap();
        let (dir, held) = instance::claim(root.path(), 42, Path::new("/cfg")).unwrap();
        let mut log = File::create(dir.join(instance::LOG)).unwrap();
        writeln!(log, "first").unwrap();

        let (mut printed, out) = io::pipe().unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            print(&dir, true, false, &mut { out }).unwrap();
            done.send(()).unwrap();
        });
        // Printed only after the follower opened the lock.
        printed.read_exact(&mut [0; 6]).unwrap();
        writeln!(log, "last words").unwrap();
        drop(held);

        finished.recv_timeout(Duration::from_secs(5)).expect("the follow outlived its Supervisor");
        let mut rest = String::new();
        printed.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "last words\n");
    }

    const CHILD_ENV: &str = "MANTLE_TEST_LOG_CHILD";

    #[test]
    #[ignore = "run by the_last_line_before_an_exit_reaches_the_terminal_and_the_log"]
    fn last_words_child() {
        let Some(dir) = std::env::var_os(CHILD_ENV) else { return };
        let tees = capture(Path::new(&dir)).unwrap();
        eprintln!("last words");
        tees.finish();
        std::process::exit(1);
    }

    /// The exit used to race the tee thread, so one run could pass by luck.
    #[test]
    fn the_last_line_before_an_exit_reaches_the_terminal_and_the_log() {
        for _ in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let shown = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["log::tests::last_words_child", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
                .env(CHILD_ENV, dir.path())
                .output()
                .unwrap();

            assert_eq!(shown.status.code(), Some(1));
            let logged = std::fs::read_to_string(dir.path().join(instance::LOG)).unwrap();
            assert!(logged.contains("last words"), "missing from the log: {logged:?}");
            let shown = String::from_utf8_lossy(&shown.stderr);
            assert!(shown.contains("last words"), "missing from the terminal: {shown:?}");
        }
    }
}
