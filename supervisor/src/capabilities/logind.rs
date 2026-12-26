//! logind's D-Bus interfaces, shared by `brightness`, `idle`, `keyboard`, `lock` and `polkit`.

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
pub(crate) trait Login1Manager {
    /// `"auto"` resolves the caller's own session.
    #[zbus(name = "GetSession")]
    fn get_session(&self, session_id: &str) -> zbus::Result<zbus::zvariant::OwnedObjectPath>;

    #[zbus(name = "Inhibit")]
    fn inhibit(&self, what: &str, who: &str, why: &str, mode: &str) -> zbus::Result<zbus::zvariant::OwnedFd>;

    /// Current `block` inhibitors, colon-separated, e.g. `"idle:handle-power-key"`. A real,
    /// change-notified property lets one watch cover every holder, including this shell (ADR-0139).
    #[zbus(property, name = "BlockInhibited")]
    fn block_inhibited(&self) -> zbus::Result<String>;

    /// Every held inhibitor's `what`, `who`, `why`, `mode`, `uid`, and `pid`. Called once per
    /// `BlockInhibited` change, never on a timer (ADR-0139/ADR-0141).
    #[zbus(name = "ListInhibitors")]
    fn list_inhibitors(&self) -> zbus::Result<Vec<InhibitorRow>>;

    /// `true` just before suspend or hibernate, which then waits for `delay` inhibitors to close;
    /// `false` on resume.
    #[zbus(signal, name = "PrepareForSleep")]
    fn prepare_for_sleep(&self, start: bool) -> zbus::Result<()>;
}

/// `default_path` is logind's `session/auto`, the caller's own session; `lock` overrides it.
#[zbus::proxy(
    interface = "org.freedesktop.login1.Session",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1/session/auto"
)]
pub(crate) trait Login1Session {
    #[zbus(property, name = "Id")]
    fn id(&self) -> zbus::Result<String>;

    #[zbus(name = "SetBrightness")]
    fn set_brightness(&self, subsystem: &str, name: &str, brightness: u32) -> zbus::Result<()>;

    /// `loginctl show-session`'s `LockedHint`; settable only by the session owner.
    #[zbus(name = "SetLockedHint")]
    fn set_locked_hint(&self, locked: bool) -> zbus::Result<()>;

    #[zbus(signal, name = "Lock")]
    fn lock(&self) -> zbus::Result<()>;

    #[zbus(signal, name = "Unlock")]
    fn unlock(&self) -> zbus::Result<()>;
}

/// One `Manager.ListInhibitors` row: `what`, `who`, `why`, `mode`, `uid`, `pid`.
pub(crate) type InhibitorRow = (String, String, String, String, u32, u32);

/// Who this shell's own inhibitors name.
pub(crate) const INHIBIT_WHO: &str = "mantle";

/// This process's logind session path. Prefer `env_session_id` (`$XDG_SESSION_ID`), then `"auto"`;
/// they differ only when the variable was inherited from elsewhere, and there the explicit session
/// name wins.
///
/// Takes the env value as a parameter so tests avoid `set_var`, which races concurrent env readers
/// and is `unsafe` in Rust 2024.
pub(crate) async fn resolve_session_path(
    connection: &zbus::Connection,
    env_session_id: Option<&str>,
) -> Result<zbus::zvariant::OwnedObjectPath, String> {
    let manager = Login1ManagerProxy::new(connection).await.map_err(|err| format!("logind is unreachable: {err}"))?;
    let mut tried = String::new();
    if let Some(id) = env_session_id.filter(|id| !id.is_empty()) {
        match manager.get_session(id).await {
            Ok(path) => return Ok(path),
            Err(err) => tried = format!("XDG_SESSION_ID={id}: {err}; "),
        }
    }
    manager.get_session("auto").await.map_err(|err| format!("{tried}auto: {err}"))
}

/// `Session.SetBrightness(subsystem, name, raw)` on logind's `session/auto`. Built per write because
/// writes are rare; `keyboard` reuses it for LEDs.
pub(crate) async fn set_brightness(bus: &zbus::Connection, subsystem: &str, name: &str, raw: u32) -> zbus::Result<()> {
    Login1SessionProxy::new(bus).await?.set_brightness(subsystem, name, raw).await
}

#[cfg(test)]
pub(in crate::capabilities) mod tests {
    /// A reason the stub logind refuses, as a real one does on a denied polkit check.
    pub(in crate::capabilities) const REFUSED: &str = "refused";

    /// Stand-in for logind's `org.freedesktop.login1.Manager`. Its lock is a fresh pipe's write end;
    /// the read end goes to the test with the call, and reads EOF once every copy of the lock closes.
    pub(in crate::capabilities) struct StubLogin1Manager {
        /// Asks to refuse before granting, as while polkit restarts. Unlike a [`REFUSED`] one, each
        /// reaches the test, its lock already closed.
        pub(in crate::capabilities) refusals: u32,
        pub(in crate::capabilities) calls:
            tokio::sync::mpsc::UnboundedSender<((String, String, String, String), std::io::PipeReader)>,
    }

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl StubLogin1Manager {
        #[zbus(name = "Inhibit")]
        fn inhibit(
            &mut self,
            what: String,
            who: String,
            why: String,
            mode: String,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
            if why == REFUSED {
                return Err(zbus::fdo::Error::AccessDenied(why));
            }
            let (lock, held) = std::io::pipe().expect("a pipe to stand in for the lock");
            let _ = self.calls.send(((what, who, why, mode), lock));
            if self.refusals > 0 {
                self.refusals -= 1;
                return Err(zbus::fdo::Error::AccessDenied(REFUSED.into()));
            }
            Ok(std::os::fd::OwnedFd::from(held).into())
        }
    }
}
