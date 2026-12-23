//! Every signal a player sends, taken by a task of its own into typed values the forwarders read.
//!
//! zbus queues 64 messages per match rule, then stops reading the connection until one is taken:
//! a forwarder awaiting a reply must not be what takes them, or a flood holds back the reply.
//! zbus's property cache drains in a task too, but into `OwnedValue`, one `Value` per array byte.

use std::sync::{Arc, Mutex, MutexGuard};

use futures_util::StreamExt;
use serde::de::MapAccess;
use tokio::sync::Notify;

use super::metadata::{Metadata, TrackIdentity, parse_metadata};
use super::proxies::{PATH, PLAYER, PLAYLISTS, ROOT, TRACK_LIST};
use crate::capabilities::{Dict, DictFields, Hint};
use zbus::zvariant::OwnedObjectPath;

const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// Declares [`Props`] from one list, so decoding, merging and forgetting cannot disagree on a name.
macro_rules! props {
    ($($field:ident: $type:ty = $name:literal,)*) => {
        /// The properties the forwarders read, each `None` until a signal or a read gives a value
        /// of its type. `Position` is not one: no signal carries it.
        #[derive(Clone, Default)]
        pub(super) struct Props {
            $(pub(super) $field: Option<$type>,)*
        }

        impl Props {
            /// Takes every value `newer` holds; `false` when it holds none.
            fn update(&mut self, newer: Props) -> bool {
                let mut any = false;
                $(if newer.$field.is_some() {
                    self.$field = newer.$field;
                    any = true;
                })*
                any
            }

            /// Clears `name`'s value; `false` for a property this does not hold.
            fn forget(&mut self, name: &str) -> bool {
                match name {
                    $($name => self.$field = None,)*
                    _ => return false,
                }
                true
            }
        }

        impl DictFields for Props {
            fn read<'de, A: MapAccess<'de>>(&mut self, key: &str, map: &mut A) -> Result<bool, A::Error> {
                match key {
                    $($name => self.$field = map.next_value_seed(Hint::new())?,)*
                    _ => return Ok(false),
                }
                Ok(true)
            }
        }
    };
}

props! {
    playback_status: String = "PlaybackStatus",
    loop_status: String = "LoopStatus",
    shuffle: bool = "Shuffle",
    can_go_next: bool = "CanGoNext",
    can_go_previous: bool = "CanGoPrevious",
    can_seek: bool = "CanSeek",
    can_play: bool = "CanPlay",
    can_pause: bool = "CanPause",
    volume: f64 = "Volume",
    rate: f64 = "Rate",
    minimum_rate: f64 = "MinimumRate",
    maximum_rate: f64 = "MaximumRate",
    metadata: Dict<Metadata> = "Metadata",
    identity: String = "Identity",
    desktop_entry: String = "DesktopEntry",
    can_raise: bool = "CanRaise",
    can_quit: bool = "CanQuit",
    can_edit_tracks: bool = "CanEditTracks",
    playlist_count: u32 = "PlaylistCount",
    orderings: Vec<String> = "Orderings",
    active_playlist: (bool, (OwnedObjectPath, String, String)) = "ActivePlaylist",
}

impl Props {
    /// Fills only what `self` lacks from `read`: a signal taken while the read was in flight may
    /// be the newer, and one that is older is followed by the signal that corrects it.
    pub(super) fn fill(&mut self, read: Props) {
        let signalled = std::mem::replace(self, read);
        self.update(signalled);
    }
}

pub(super) struct Pending {
    pub(super) props: Props,
    /// `PlaybackStatus` changed since the forwarder last looked.
    pub(super) status: bool,
    /// A property was invalidated, or not read yet: the next resync reads both interfaces whole.
    pub(super) refetch: bool,
    /// The last `Seeked` offset since the forwarder last looked, and the track it was sent on.
    pub(super) seeked: Option<(i64, TrackIdentity)>,
}

pub(super) struct Changes {
    pending: Mutex<Pending>,
    /// Holds a permit from the start, so the forwarder's first wake checks what registration read.
    pub(super) player: Notify,
    pub(super) collections: Notify,
}

impl Changes {
    pub(super) fn new() -> Self {
        let player = Notify::new();
        player.notify_one();
        let pending = Pending { props: Props::default(), status: true, refetch: true, seeked: None };
        Self { pending: Mutex::new(pending), player, collections: Notify::new() }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().expect("mpris changes mutex poisoned")
    }

    /// Only `PropertiesChanged` and `Seeked` bodies are read; the collections reread on any
    /// signal of theirs, so a `TrackAdded`'s `a{sv}` goes undecoded.
    fn take(&self, signal: &zbus::Message) {
        let header = signal.header();
        let (Some(interface), Some(member)) = (header.interface(), header.member()) else { return };
        match (interface.as_str(), member.as_str()) {
            (PROPERTIES, "PropertiesChanged") => self.changed(&signal.body()),
            (PLAYER, "Seeked") => {
                // A malformed one still resyncs, as it did when each signal resynced.
                if let Ok(position) = signal.body().deserialize::<i64>() {
                    let mut pending = self.lock();
                    // ponytail: a queued `Seeked` can inherit a newer `GetAll` seed's track until the next
                    // update. Upgrade: keep the seed's `recv_position()` and drop seeks received before it.
                    // What `resync` reports for the same metadata, none included.
                    let track = pending.props.metadata.as_ref().map(|Dict(metadata)| parse_metadata(metadata));
                    pending.seeked = Some((position, track.unwrap_or_default().track_identity()));
                }
                self.player.notify_one();
            }
            (TRACK_LIST | PLAYLISTS, _) => self.collections.notify_one(),
            _ => {}
        }
    }

    fn changed(&self, body: &zbus::message::Body) {
        let Ok((interface, Dict(changed), invalidated)) = body.deserialize::<(&str, Dict<Props>, Vec<&str>)>() else {
            return;
        };
        if interface == TRACK_LIST || interface == PLAYLISTS {
            // The collections read their own values; only whether one of theirs moved matters.
            let mut named = Props::default();
            if named.update(changed) || invalidated.iter().any(|name| named.forget(name)) {
                self.collections.notify_one();
            }
            return;
        }
        if interface != PLAYER && interface != ROOT {
            return;
        }
        let mut pending = self.lock();
        pending.status |= changed.playback_status.is_some() || invalidated.contains(&"PlaybackStatus");
        let mut woken = pending.props.update(changed);
        for name in invalidated {
            if pending.props.forget(name) {
                pending.refetch = true;
                woken = true;
            }
        }
        drop(pending);
        if woken {
            self.player.notify_one();
        }
    }
}

/// The task [`drain`] spawned, ended when this is dropped.
pub(super) struct Drain(tokio::task::JoinHandle<()>);

impl Drop for Drain {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Subscribes to every signal `bus_name`'s owner sends on the MPRIS object, in one stream so
/// they stay in order, and takes each in a spawned task that awaits nothing else. Nothing is
/// awaited between subscribing and spawning: a full queue nobody takes stalls the connection.
pub(super) async fn drain(connection: &zbus::Connection, bus_name: &str) -> zbus::Result<(Arc<Changes>, Drain)> {
    // A bus matches senders by unique name only; a peer is the only sender there is.
    let owner = if connection.is_bus() {
        Some(zbus::fdo::DBusProxy::new(connection).await?.get_name_owner(bus_name.try_into()?).await?)
    } else {
        None
    };
    let mut rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).path(PATH)?;
    if let Some(owner) = &owner {
        rule = rule.sender(owner.as_ref())?;
    }
    let mut signals = zbus::MessageStream::for_match_rule(rule.build(), connection, None).await?;
    let changes = Arc::new(Changes::new());
    let taken = Arc::clone(&changes);
    let task = crate::task::spawn(async move {
        while let Some(signal) = signals.next().await {
            if let Ok(signal) = signal {
                taken.take(&signal);
            }
        }
    });
    Ok((changes, Drain(task)))
}
