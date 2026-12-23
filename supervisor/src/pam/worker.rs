//! The re-exec'd PAM worker (ADR-0028). Blocking `nonstick` FFI runs here, not in the async
//! Supervisor. [`run_worker`] handles `MANTLE_PAM_WORKER=1`, relaying every prompt, info and error
//! line over stdio and answering each prompt with a `Response` (ADR-0241, ADR-0381).

use std::cell::RefCell;
use std::os::fd::AsFd;

use nonstick::{ConversationAdapter, Transaction};

/// Set (to anything) in the re-exec'd worker; `main.rs` checks it before any other setup.
pub const WORKER_ENV: &str = "MANTLE_PAM_WORKER";

/// The account the worker authenticates.
pub(super) const USERNAME_ENV: &str = "MANTLE_PAM_USERNAME";

/// Which conversation the worker runs: [`PASSWORD`] or [`FINGERPRINT`]. A mode, not a service
/// name, so the Supervisor never names a stack the worker would open.
pub(super) const MODE_ENV: &str = "MANTLE_PAM_MODE";

/// The password conversation, on [`pam_service_in`]'s stack.
pub const PASSWORD: &str = "password";

/// The fingerprint conversation beside it (ADR-0382), on [`FINGERPRINT_SERVICE`] only.
pub const FINGERPRINT: &str = "fingerprint";

/// Admin PAM service-stack directory. A constant lets [`pam_service_in`] tests use a temporary
/// directory.
const PAM_CONFIG_DIR: &str = "/etc/pam.d";

/// PAM 1.7+ vendor stack directory, where a package (not an admin) installs a stack.
const PAM_VENDOR_DIR: &str = "/usr/lib/pam.d";

/// Service name for Mantle's installed stack (`packaging/pam.d/mantle`).
const MANTLE_SERVICE: &str = "mantle";

/// [`run_conversation`] fallback when `packaging/pam.d/mantle` is absent. This system lacks
/// `/etc/pam.d/polkit-1`, so `"login"` is the disclosed fallback (ADR-0028).
const FALLBACK_SERVICE: &str = "login";

/// `packaging/pam.d/mantle-fingerprint`. No fallback: any other stack asks for a password.
const FINGERPRINT_SERVICE: &str = "mantle-fingerprint";

/// Uses Mantle's stack when installed, otherwise the console-login stack. Probing avoids PAM's
/// `/etc/pam.d/other` fallback, `pam_deny` on stock Arch: hardcoding `mantle` would turn a missing
/// package file into a lock screen rejecting every correct password, while failing closed locks
/// out the user. `stat` runs once per authentication, deliberately uncached so installing the file
/// takes effect without restarting the locked shell. Checks both dirs libpam itself would.
/// `None` for an unknown mode.
fn pam_service_in(mode: &str, admin: &std::path::Path, vendor: &std::path::Path) -> Option<&'static str> {
    match mode {
        PASSWORD if installed_in(MANTLE_SERVICE, admin, vendor) => Some(MANTLE_SERVICE),
        PASSWORD => Some(FALLBACK_SERVICE),
        FINGERPRINT => Some(FINGERPRINT_SERVICE),
        _ => None,
    }
}

fn installed_in(service: &str, admin: &std::path::Path, vendor: &std::path::Path) -> bool {
    admin.join(service).exists() || vendor.join(service).exists()
}

fn pam_service(mode: &str) -> Option<&'static str> {
    pam_service_in(mode, std::path::Path::new(PAM_CONFIG_DIR), std::path::Path::new(PAM_VENDOR_DIR))
}

/// Whether the lock may start a fingerprint conversation; uncached like [`pam_service_in`].
pub fn fingerprint_installed() -> bool {
    installed_in(FINGERPRINT_SERVICE, std::path::Path::new(PAM_CONFIG_DIR), std::path::Path::new(PAM_VENDOR_DIR))
}

/// Relays every PAM message to the Supervisor and blocks for the answer to each prompt (ADR-0241,
/// ADR-0381). Blocking `std::io`, not `shared::framing`: `nonstick` calls these synchronously from
/// FFI, with no async context to `.await` in. The received `secret` moves without a copy into the
/// `OsString` nonstick takes.
///
/// ponytail: nonstick copies that `OsString` into PAM's `char*` and drops it unscrubbed; upgrade by
/// patching nonstick to zeroize its answers.
struct RelayConversation<R, W> {
    reader: RefCell<R>,
    writer: RefCell<W>,
    /// Called when the Supervisor is gone. Returning `ConversationError` instead would let
    /// `pam_faillock authfail` count a failure nobody typed.
    hangup: fn() -> !,
}

impl<R: std::io::Read, W: std::io::Write> RelayConversation<R, W> {
    fn send(&self, message: &shared::PamMessage) {
        if write_frame(&mut *self.writer.borrow_mut(), message).is_err() {
            (self.hangup)()
        }
    }

    fn relay(&self, request: &std::ffi::OsStr, echo: bool) -> nonstick::Result<std::ffi::OsString> {
        use std::os::unix::ffi::OsStringExt;
        self.send(&shared::PamMessage::Prompt { text: request.to_string_lossy().into_owned(), echo });
        match read_frame(&mut *self.reader.borrow_mut()) {
            Ok(shared::PamMessage::Response { secret }) => Ok(std::ffi::OsString::from_vec(secret)),
            Ok(_) => Err(nonstick::ErrorCode::ConversationError),
            Err(_) => (self.hangup)(),
        }
    }

    fn notify(&self, kind: shared::PamNoticeKind, message: &std::ffi::OsStr) {
        self.send(&shared::PamMessage::Message { kind, text: message.to_string_lossy().into_owned() });
    }
}

impl<R: std::io::Read, W: std::io::Write> ConversationAdapter for RelayConversation<R, W> {
    fn prompt(&self, request: impl AsRef<std::ffi::OsStr>) -> nonstick::Result<std::ffi::OsString> {
        self.relay(request.as_ref(), true)
    }

    fn masked_prompt(&self, request: impl AsRef<std::ffi::OsStr>) -> nonstick::Result<std::ffi::OsString> {
        self.relay(request.as_ref(), false)
    }

    fn error_msg(&self, message: impl AsRef<std::ffi::OsStr>) {
        self.notify(shared::PamNoticeKind::Error, message.as_ref());
    }

    fn info_msg(&self, message: impl AsRef<std::ffi::OsStr>) {
        self.notify(shared::PamNoticeKind::Info, message.as_ref());
    }
}

/// The worker's [`RelayConversation::hangup`]: `exit`, so no PAM module sees the conversation fail.
fn exit_now() -> ! {
    std::process::exit(1)
}

/// Blocking because nonstick's conversation callbacks are synchronous FFI.
pub(super) fn write_frame(writer: impl std::io::Write, message: &shared::PamMessage) -> std::io::Result<()> {
    let payload = serde_json::to_vec(message).map_err(std::io::Error::other)?;
    Ok(shared::framing::write_frame_blocking(writer, &payload)?)
}

/// [`write_frame`]'s read half. The wire buffer is `Zeroizing`: only a `Response` carries a secret,
/// but every frame is scrubbed alike.
fn read_frame(reader: impl std::io::Read) -> std::io::Result<shared::PamMessage> {
    let payload = shared::Zeroizing::new(shared::framing::read_frame_blocking(reader)?);
    serde_json::from_slice(&payload).map_err(std::io::Error::other)
}

/// Maps a `nonstick` failure to the [`shared::PamOutcome`] the spawn side handles. Pure and
/// directly testable without PAM.
fn outcome_for_error(err: nonstick::ErrorCode) -> shared::PamOutcome {
    use nonstick::ErrorCode::*;
    match err {
        MaxTries => shared::PamOutcome::MaxTries,
        AuthenticationError | PermissionDenied | UserUnknown | CredentialsInsufficient | CredentialsExpired => {
            shared::PamOutcome::AuthFailed
        }
        other => shared::PamOutcome::PamError(format!("{other:?}")),
    }
}

/// GDM's reauthentication rule (ADR-0381): the session is already logged in, so an expired
/// password still unlocks it. Changing it is the login's job, not the lock screen's.
fn account_verdict(result: nonstick::Result<()>) -> shared::PamOutcome {
    match result {
        Ok(()) | Err(nonstick::ErrorCode::NewAuthTokRequired) => shared::PamOutcome::Success,
        Err(err) => outcome_for_error(err),
    }
}

/// Runs `pam_start` via `TransactionBuilder`, then `authenticate` and `account_management`,
/// relaying every message over stdio (ADR-0381).
fn run_conversation(username: &str, service: &str) -> shared::PamOutcome {
    // StdinLock's read-ahead would retain a copy of the secret outside read_frame's scrubbed buffer.
    let reader = match std::io::stdin().as_fd().try_clone_to_owned() {
        Ok(fd) => std::fs::File::from(fd),
        Err(err) => return shared::PamOutcome::StartFailed(format!("could not duplicate worker stdin: {err}")),
    };
    let conversation = RelayConversation {
        reader: RefCell::new(reader),
        writer: RefCell::new(std::io::stdout().lock()),
        hangup: exit_now,
    };
    match nonstick::TransactionBuilder::new_with_service(service)
        .username(username)
        .build(conversation.into_conversation())
    {
        Ok(mut txn) => match txn.authenticate(nonstick::AuthnFlags::empty()) {
            Err(err) => outcome_for_error(err),
            Ok(()) => account_verdict(txn.account_management(nonstick::AuthnFlags::empty())),
        },
        Err(err) => shared::PamOutcome::StartFailed(format!("{err:?}")),
    }
}

/// ADR-0028/ADR-0241 worker path for `MANTLE_PAM_WORKER=1`. `main.rs` enters it before
/// D-Bus/runtime/audio setup. Every `stdin`/`stdout` round trip PAM asks for happens inside
/// `run_conversation`; this only writes the frame that ends it. Plain blocking I/O throughout, so
/// no runtime is spun up here.
pub fn run_worker() -> Result<(), Box<dyn std::error::Error>> {
    let username = std::env::var(USERNAME_ENV)?;
    let mode = std::env::var(MODE_ENV)?;
    let service = pam_service(&mode).ok_or_else(|| format!("unknown PAM mode {mode:?}"))?;
    let outcome = run_conversation(&username, service);
    write_frame(std::io::stdout().lock(), &shared::PamMessage::Outcome(outcome))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without a stack, keep the console-login service. Naming `mantle` would select
    /// `/etc/pam.d/other`, `pam_deny` on stock Arch, and reject the correct password. An unreadable
    /// PAM directory is "not installed", not a panic; this runs in the unlock worker.
    #[test]
    fn the_pam_service_is_mantle_only_when_a_stack_is_installed() {
        let no_such = std::path::Path::new("/no/such/pam.d");
        assert_eq!(pam_service_in(PASSWORD, no_such, no_such), Some("login"), "missing directories");

        let (admin, vendor) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        assert_eq!(pam_service_in(PASSWORD, admin.path(), vendor.path()), Some("login"), "no stack installed");

        std::fs::write(admin.path().join("mantle"), "auth include system-auth\n").unwrap();
        assert_eq!(pam_service_in(PASSWORD, admin.path(), vendor.path()), Some("mantle"), "admin directory");

        let (admin, vendor) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(vendor.path().join("mantle"), "auth include system-auth\n").unwrap();
        assert_eq!(
            pam_service_in(PASSWORD, admin.path(), vendor.path()),
            Some("mantle"),
            "vendor directory without an override"
        );
    }

    /// The fingerprint worker never falls back: `login` would wait for a password nobody types.
    /// Its probe looks for its own file in both dirs, and `mantle` alone does not count.
    #[test]
    fn the_fingerprint_stack_is_its_own_and_an_unknown_mode_is_refused() {
        let (admin, vendor) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        assert_eq!(pam_service_in(FINGERPRINT, admin.path(), vendor.path()), Some("mantle-fingerprint"));
        assert_eq!(pam_service_in("login", admin.path(), vendor.path()), None, "a mode is not a service name");
        assert_eq!((pam_service(FINGERPRINT), pam_service("login")), (Some("mantle-fingerprint"), None), "on any host");
        std::fs::write(admin.path().join("mantle"), "auth include system-auth\n").unwrap();
        assert!(!installed_in(FINGERPRINT_SERVICE, admin.path(), vendor.path()), "no stack, no fingerprint worker");
        std::fs::write(vendor.path().join(FINGERPRINT_SERVICE), "").unwrap();
        assert!(installed_in(FINGERPRINT_SERVICE, admin.path(), vendor.path()), "vendor directory");
        let (admin, vendor) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(admin.path().join(FINGERPRINT_SERVICE), "").unwrap();
        assert!(installed_in(FINGERPRINT_SERVICE, admin.path(), vendor.path()), "admin directory");
    }

    /// The shipped files are what the probe finds and must carry both chains: `run_conversation`
    /// calls `authenticate`, then `account_management`; without `account`, the second fails after
    /// password acceptance.
    #[test]
    fn the_shipped_pam_stacks_declare_both_chains_the_worker_drives() {
        for name in ["mantle", "mantle-debian", "mantle-fingerprint", "mantle-fingerprint-debian"] {
            let path = format!("{}/../packaging/pam.d/{name}", env!("CARGO_MANIFEST_DIR"));
            let shipped = std::fs::read_to_string(path).unwrap();
            let directives: Vec<String> = shipped
                .lines()
                .filter(|line| !line.trim().is_empty() && !line.trim().starts_with('#'))
                .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect();
            let chain = |prefix: &str| directives.iter().any(|line| line.trim_start_matches('-').starts_with(prefix));
            assert!(chain("auth") && chain("account"), "{name}: both chains in {directives:?}");
            assert!(
                directives
                    .iter()
                    .all(|line| line.trim_start_matches('-').starts_with("auth") || line.starts_with("account")),
                "{name}: the worker opens no session and changes no password, so anything else is dead config: {directives:?}"
            );
            if name.starts_with("mantle-fingerprint") {
                // `required` would run `authsucc` after a failed scan and reset the faillock tally.
                assert!(directives.contains(&"-auth requisite pam_fprintd.so max-tries=-1 timeout=-1".to_string()));
                assert!(
                    !directives.iter().any(|line| line.contains("authfail")),
                    "{name}: a missed scan must not count toward a lockout"
                );
            }
        }
    }

    #[test]
    fn outcome_for_error_maps_known_errors_and_names_any_other_variant() {
        for (error, want) in [
            (nonstick::ErrorCode::MaxTries, shared::PamOutcome::MaxTries),
            (nonstick::ErrorCode::AuthenticationError, shared::PamOutcome::AuthFailed),
            (nonstick::ErrorCode::SystemError, shared::PamOutcome::PamError("SystemError".to_string())),
        ] {
            assert_eq!(outcome_for_error(error), want, "{error:?}");
        }
    }

    /// GDM's rule: an expired password still unlocks the session it already logged in.
    #[test]
    fn an_expired_password_passes_the_account_check_and_other_refusals_do_not() {
        assert_eq!(account_verdict(Ok(())), shared::PamOutcome::Success);
        assert_eq!(account_verdict(Err(nonstick::ErrorCode::NewAuthTokRequired)), shared::PamOutcome::Success);
        assert_eq!(account_verdict(Err(nonstick::ErrorCode::PermissionDenied)), shared::PamOutcome::AuthFailed);
    }

    #[test]
    fn read_frame_surfaces_a_mid_stream_read_error() {
        // A valid length prefix, then real payload bytes once, then failure -- reproducing a
        // mid-`read_exact` pipe error after the secret has partly landed in the buffer.
        struct FailsAfterTheLengthPrefix {
            length: [u8; 4],
            chunk: &'static [u8],
            step: u8,
        }
        impl std::io::Read for FailsAfterTheLengthPrefix {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.step += 1;
                match self.step {
                    1 => {
                        buf[..4].copy_from_slice(&self.length);
                        Ok(4)
                    }
                    2 => {
                        let n = self.chunk.len().min(buf.len());
                        buf[..n].copy_from_slice(&self.chunk[..n]);
                        Ok(n)
                    }
                    _ => Err(std::io::Error::other("simulated mid-read pipe failure")),
                }
            }
        }

        let err = read_frame(FailsAfterTheLengthPrefix { length: 8u32.to_be_bytes(), chunk: b"hunter2", step: 0 })
            .expect_err("a reader that errors mid-stream must surface that error, not silently truncate");

        assert_eq!(err.to_string(), "simulated mid-read pipe failure");
    }

    fn hung_up() -> ! {
        panic!("the supervisor hung up")
    }

    /// The worker's actual conversation driver, proven without PAM or a subprocess: both prompt
    /// kinds and both message kinds go out as frames, each prompt answered from the wire.
    #[test]
    fn relay_conversation_relays_every_prompt_and_message() {
        let mut canned = Vec::new();
        for secret in [&b"hunter2"[..], b"123456"] {
            write_frame(&mut canned, &shared::PamMessage::Response { secret: secret.to_vec() }).unwrap();
        }
        let conversation = RelayConversation {
            reader: RefCell::new(std::io::Cursor::new(canned)),
            writer: RefCell::new(Vec::new()),
            hangup: hung_up,
        };

        assert_eq!(conversation.masked_prompt("Password:").unwrap(), std::ffi::OsString::from("hunter2"));
        conversation.info_msg("Place your finger");
        assert_eq!(conversation.prompt("Code:").unwrap(), std::ffi::OsString::from("123456"));
        conversation.error_msg("Wrong code");

        let mut sent = std::io::Cursor::new(conversation.writer.into_inner());
        let kinds = [shared::PamNoticeKind::Info, shared::PamNoticeKind::Error];
        for want in [
            shared::PamMessage::Prompt { text: "Password:".into(), echo: false },
            shared::PamMessage::Message { kind: kinds[0], text: "Place your finger".into() },
            shared::PamMessage::Prompt { text: "Code:".into(), echo: true },
            shared::PamMessage::Message { kind: kinds[1], text: "Wrong code".into() },
        ] {
            assert_eq!(read_frame(&mut sent).unwrap(), want);
        }
    }

    /// A closed stdin is the Supervisor gone: the worker leaves rather than fail PAM's conversation,
    /// which `pam_faillock authfail` would count.
    #[test]
    fn a_closed_pipe_hangs_up_instead_of_failing_the_prompt() {
        let conversation = RelayConversation {
            reader: RefCell::new(std::io::Cursor::new(Vec::new())),
            writer: RefCell::new(Vec::new()),
            hangup: hung_up,
        };
        let asked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| conversation.masked_prompt("Password:")));
        assert!(asked.is_err(), "the prompt must not return into PAM");
    }
}
