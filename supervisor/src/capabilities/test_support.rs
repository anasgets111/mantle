//! Test helpers shared across capabilities.
//!
//! Capability-specific fixtures stay local.

use tokio::io::AsyncBufReadExt;
use tokio::net::UnixStream;

use zbus::object_server::Interface;
use zbus::zvariant::{OwnedValue, Value};

/// A Lua command as `dispatch` receives it, for a capability's dispatch tests. Generation and id
/// are not the defaults, so a `dispatch` that drops them for zero fails a test that checks them.
pub(crate) fn envelope(
    capability: shared::Capability,
    action: &str,
    arguments: Vec<serde_json::Value>,
) -> shared::CommandEnvelope {
    let (capability, action) = (capability.as_str().into(), action.into());
    let params = shared::CommandParams { generation_id: 7, capability, action, arguments, legacy_expected_revision: 0 };
    shared::CommandEnvelope { params, id: 3 }
}

/// `dispatch` bound to one controller, called directly with each [`envelope`]: routing by
/// capability name is not exercised.
pub(crate) fn dispatcher<'a, C>(
    capability: shared::Capability,
    dispatch: fn(&C, &shared::CommandEnvelope),
    controller: &'a C,
) -> impl Fn(&str, Vec<serde_json::Value>) + 'a {
    move |action, arguments| dispatch(controller, &envelope(capability, action, arguments))
}

pub(crate) fn properties(pairs: &[(&str, Value<'static>)]) -> std::collections::HashMap<String, OwnedValue> {
    pairs.iter().map(|(key, value)| ((*key).into(), OwnedValue::try_from(value.clone()).unwrap())).collect()
}

/// Writes an executable `#!/bin/sh` script at `dir/name` that appends `<name> <its arguments>` to
/// `dir/argv`, then runs `body`; returns its path. A child shell writes it: a write fd held by this
/// process leaks into any child another test thread forks meanwhile, and exec then fails with
/// `ETXTBSY`. Bodies use shell builtins only, so no test depends on the host's programs.
pub(crate) fn fake_program(dir: &std::path::Path, name: &str, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    let log = dir.join("argv");
    let script = format!("#!/bin/sh\nprintf '%s %s\\n' '{name}' \"$*\" >> '{}'\n{body}\n", log.display());
    let written = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$2" > "$1""#, "sh"])
        .arg(&path)
        .arg(script)
        .status()
        .unwrap();
    assert!(written.success());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.to_str().unwrap().to_string()
}

/// A string of `bytes` bytes that JSON escapes to six each (`\u0001`): a string at its cap, as long
/// as it can serialize.
pub(crate) fn worst_case_text(bytes: usize) -> String {
    "\u{1}".repeat(bytes)
}

/// The length of `state` sent as `capability`'s snapshot frame, the size the frame cap applies to.
pub(crate) fn snapshot_frame_len(capability: shared::Capability, state: &impl serde::Serialize) -> usize {
    let payload = serde_json::to_value(state).unwrap();
    let snapshot = shared::StateSnapshot { capability: capability.as_str().to_owned(), revision: u32::MAX, payload };
    serde_json::to_vec(&shared::SupervisorFrame::StateSnapshot(snapshot)).unwrap().len()
}

/// Connected p2p zbus connections without a bus daemon, returned as `(server, client)`. `serve`
/// installs the client's interfaces; pass `Ok` when the client answers nothing, which is most tests
/// here, since binding a proxy makes no call unless it asks for `CacheProperties::Yes` -- that one
/// fetches the cache inside `ProxyBuilder::build` and does need an answering peer.
///
/// Installed on the builder, not through `client.object_server().at(..)`: that starts dispatch
/// without waiting for it to subscribe while the socket reader already runs, so an early call is
/// dropped, which no timeout can rescue. `Builder::build` starts the reader only after dispatch.
///
/// Both sides get a `method_timeout` as a backstop: zbus's default is `None`, so a call nobody
/// answers would wedge the suite instead of failing it.
pub(crate) async fn p2p_pair() -> (zbus::Connection, zbus::Connection) {
    p2p_pair_serving(Ok).await
}

/// [`p2p_pair`] with stub interfaces installed on the client, which is where its doc explains why
/// they have to go in here rather than through `object_server().at(..)` afterwards.
pub(crate) async fn p2p_pair_serving<F>(serve: F) -> (zbus::Connection, zbus::Connection)
where
    F: FnOnce(zbus::connection::Builder<'static>) -> zbus::Result<zbus::connection::Builder<'static>>,
{
    let (a, b) = UnixStream::pair().expect("failed to create a unix socket pair");
    let guid = zbus::Guid::generate();
    let backstop = std::time::Duration::from_secs(5);
    let server_builder = zbus::connection::Builder::unix_stream(a)
        .server(guid)
        .expect("p2p server builder setup")
        .p2p()
        .method_timeout(backstop);
    let client_builder = serve(zbus::connection::Builder::unix_stream(b).p2p().method_timeout(backstop))
        .expect("failed to install the client's interfaces");
    tokio::try_join!(server_builder.build(), client_builder.build()).expect("p2p handshake")
}

/// A `dbus-daemon` of this test's own, for tests that need a bus's `NameOwnerChanged`: a service
/// vanishing and coming back, which a [`p2p_pair`] has no bus to report. It has no `<servicedir>`,
/// so a proxy to a name nobody owns fails instead of D-Bus-activating the host's real daemon, which
/// the stock session config would do.
pub(crate) struct PrivateBus {
    address: String,
    _daemon: tokio::process::Child,
    _dir: tempfile::TempDir,
}

impl PrivateBus {
    /// A builder on this bus with [`p2p_pair`]'s five-second backstop, for a test to add a name or
    /// interfaces to before `build`.
    pub(crate) fn builder(&self) -> zbus::connection::Builder<'static> {
        zbus::connection::Builder::address(self.address.as_str())
            .expect("dbus-daemon printed a valid address")
            .method_timeout(std::time::Duration::from_secs(5))
    }

    /// A plain client connection to this bus.
    pub(crate) async fn connection(&self) -> zbus::Connection {
        self.builder().build().await.expect("connect to the private bus")
    }

    /// A connection owning `name` that serves `iface` at `path`.
    pub(crate) async fn serve(&self, name: &str, path: &str, iface: impl Interface) -> zbus::Connection {
        self.builder().serve_at(path, iface).unwrap().name(name).unwrap().build().await.unwrap()
    }
}

/// Starts a [`PrivateBus`]. Panics without `dbus-daemon` rather than skipping, since a skipped
/// restart test reads as a passing one.
pub(crate) async fn private_bus() -> PrivateBus {
    let dir = tempfile::tempdir().expect("temp dir for the private bus");
    let config = dir.path().join("bus.conf");
    std::fs::write(
        &config,
        format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:dir={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default"><allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/></policy>
</busconfig>"#,
            dir.path().display()
        ),
    )
    .expect("write the private bus config");
    let mut daemon = tokio::process::Command::new("dbus-daemon")
        .arg(format!("--config-file={}", config.display()))
        .args(["--nofork", "--print-address"])
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("dbus-daemon must be installed: the bus restart tests need a private bus");
    let mut address = String::new();
    tokio::io::BufReader::new(daemon.stdout.take().expect("piped stdout"))
        .read_line(&mut address)
        .await
        .expect("read the private bus address");
    assert!(!address.trim().is_empty(), "dbus-daemon exited without printing an address");
    PrivateBus { address: address.trim().to_string(), _daemon: daemon, _dir: dir }
}

/// Awaits `future` for five seconds, for an event that must arrive; a missing one fails the test
/// instead of wedging it. Five, not two: a cold-cache scan or an inotify round trip under a loaded
/// `cargo test` needs it, and a passing test never waits it out.
pub(crate) async fn within<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(5), future).await.expect("nothing arrived within five seconds")
}

/// Waits until no process holds [`take_lock`](crate::instance::take_lock)'s lock on `path`, for up to
/// five seconds. Closing the owner's file is not enough here: a child another test thread is starting
/// has a copy of every fd until its exec, and the lock lives as long as any copy.
pub(crate) fn until_unlocked(path: &std::path::Path) {
    let file = std::fs::File::open(path).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while crate::instance::is_locked(&file).unwrap() {
        assert!(std::time::Instant::now() < deadline, "{} is still locked after five seconds", path.display());
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Polls `check` every 10 ms until it yields a value, bounded by [`within`].
pub(crate) async fn poll_until<T>(mut check: impl FnMut() -> Option<T>) -> T {
    within(async {
        loop {
            if let Some(value) = check() {
                return value;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    /// `#[zbus::interface]` copies an item's doc comment into the introspection XML as an XML
    /// comment, where a double hyphen is forbidden, so the house em-dash breaks every conforming
    /// client. A file exporting an interface therefore spells the dash some other way, which is
    /// one rule for a whole file rather than a judgement about which items reach the XML.
    #[test]
    fn no_doc_comment_beside_an_interface_can_close_the_xml_comment_around_it() {
        let mut paths = vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
        let mut offences = Vec::new();
        while let Some(path) = paths.pop() {
            if path.is_dir() {
                let entries = std::fs::read_dir(&path).expect("readable source directory");
                paths.extend(entries.map(|entry| entry.expect("readable source entry").path()));
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("readable source");
            // Only at the start of a line: the attribute also appears inside this test's own strings.
            let lines: Vec<&str> = source.lines().map(str::trim_start).collect();
            if !lines.iter().any(|line| line.starts_with("#[zbus::interface") || line.starts_with("#[interface")) {
                continue;
            }
            for (offset, line) in lines.iter().enumerate() {
                if line.starts_with("///") && line.contains("--") {
                    offences.push(format!("{}:{}: {line}", path.display(), offset + 1));
                }
            }
        }
        assert!(
            offences.is_empty(),
            "a file exporting a D-Bus interface cannot use `--` in a doc comment:\n{}",
            offences.join("\n")
        );
    }
}
