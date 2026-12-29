//! `x2rock daemon`: publish every group in the household as an MPRIS2 player and
//! keep it current from the player's own events, reconnecting as needed.
//!
//! The speaker being unreachable is a normal state for a laptop that moves between
//! networks, not an error: back off, stay quiet, try again.

use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use mpris_server::{Property, Server};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::mpris::{RoomPlayer, bus_suffix_among};
use crate::netid;
use crate::restart::{Restart, Restarts};
use crate::session::{self, Pool, Session};
use crate::sonos::local::Connection;
use crate::sonos::proto::{self, Event, Groups, Player, SettingsChanged};
use crate::state::State;

const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// How long an unchanging status may stay silent before it is re-logged once, so
/// a daemon stuck in one state still proves it is alive without filling the
/// journal. At the 60s retry floor an away-all-day laptop would otherwise write
/// ~2880 identical lines a day.
const HEARTBEAT: Duration = Duration::from_secs(3600);

fn log(message: &str) {
    eprintln!("x2rock: {message}");
}

static VERBOSE: OnceLock<bool> = OnceLock::new();
static EVENTS: OnceLock<bool> = OnceLock::new();

/// Settle the logging knobs for the daemon run, each the CLI flag or its env
/// var. `main` calls this before [`run`], which is what lets the readers below
/// treat an unset cell as "off" rather than consult the environment again.
pub fn init_logging(verbose: bool, log_events: bool) {
    let _ = VERBOSE.set(verbose || std::env::var_os("X2ROCK_LOG_VERBOSE").is_some());
    let _ = EVENTS.set(log_events || std::env::var_os("X2ROCK_LOG_EVENTS").is_some());
}

/// `--verbose` or `X2ROCK_LOG_VERBOSE`, settled once for the whole run: the
/// reconnect machinery out loud - every status pass with coalescing off, and
/// the backoff ramp.
///
/// The flag is a knob for the run rather than a per-call cost, so it lives here
/// instead of being threaded through every call site.
fn verbose() -> bool {
    VERBOSE.get().copied().unwrap_or(false)
}

/// `--log-events` or `X2ROCK_LOG_EVENTS`, settled once for the whole run:
/// every event body exactly as it arrived.
///
/// Deliberately not folded into [`verbose`], and not implied by it. The two
/// answer different questions at wildly different rates - verbose is a few
/// lines per reconnect, this is every event on every group - so a household
/// that is actually playing something buries the retry ramp under bodies. They
/// are asked for separately because they are read separately.
fn log_events() -> bool {
    EVENTS.get().copied().unwrap_or(false)
}

/// What [`StatusLog::decide`] resolved to: log fresh, log a heartbeat carrying
/// the count held since the last line, or (the `None` case) stay silent.
#[derive(Debug, PartialEq, Eq)]
enum Emit {
    Fresh,
    Heartbeat(u32),
}

/// Coalesces repeated status lines. The daemon's retry loop revisits the same
/// state every backoff cycle; without this it logs that state on every pass.
///
/// A line is logged when the *status key* changes and suppressed while it holds,
/// with one heartbeat re-log per [`HEARTBEAT`]. The key carries the network
/// fingerprint, so switching networks always counts as a change and flushes
/// immediately - a move is exactly the event a reader wants to see.
struct StatusLog {
    key: Option<String>,
    last_logged: Instant,
    suppressed: u32,
    /// [`verbose`]: log every pass, coalescing off. For diagnosing the
    /// reconnect/backoff/network machinery, where the repetition and the ramp
    /// are the point rather than the noise.
    verbose: bool,
}

impl StatusLog {
    fn new(verbose: bool) -> Self {
        Self {
            key: None,
            last_logged: Instant::now(),
            suppressed: 0,
            verbose,
        }
    }

    /// Log `message` unless it repeats the current status within the heartbeat
    /// window. On the heartbeat re-log, the count of everything held since the
    /// last line rides along, journald-style, so the silence is accounted for.
    fn note(&mut self, key: String, message: &str) {
        match self.decide(key, Instant::now()) {
            None => {}
            Some(Emit::Fresh) => log(message),
            Some(Emit::Heartbeat(n)) => log(&format!(
                "{message} (unchanged, {n}\u{00d7} in the last hour)"
            )),
        }
    }

    /// The side-effect-free heart of [`note`], with the clock passed in so the
    /// window and the count can be tested without waiting an hour.
    fn decide(&mut self, key: String, now: Instant) -> Option<Emit> {
        // Verbose logs every pass as fresh; the state is still tracked below so
        // turning coalescing back on (a restart without the env) resumes cleanly.
        if !self.verbose && self.key.as_ref() == Some(&key) {
            if now.duration_since(self.last_logged) < HEARTBEAT {
                self.suppressed += 1;
                return None;
            }
            let held = self.suppressed + 1;
            self.last_logged = now;
            self.suppressed = 0;
            return Some(Emit::Heartbeat(held));
        }
        self.key = Some(key);
        self.last_logged = now;
        self.suppressed = 0;
        Some(Emit::Fresh)
    }

    /// A genuine change of state that another line already announces - a fresh
    /// connection, whose rooms the publisher logs by name. Clears the coalescing
    /// so the next failure logs at once instead of being taken for the old one.
    fn reset(&mut self) {
        self.key = None;
        self.suppressed = 0;
    }
}

/// How a failed `connect` reads in the journal.
///
/// Pure, and separate from the loop, because the interesting cases are the
/// ones that need a *person* to change something and cannot be reproduced
/// without a second Sonos household on the network.
///
/// Two rules shape the wording. "no player: " frames a generic failure by its
/// consequence, but the unregistered-network line must not lead with the
/// *name* of the other error code - the skill teaches agents to tell the two
/// apart in this very log. And the household cases must name
/// **`X2ROCK_HOUSEHOLD`**, never `--household`: nothing passes flags to a
/// systemd unit, so the flag is not the remedy here even though it is the same
/// setting.
fn connect_failure_line(code: crate::hint::Code, e: &anyhow::Error) -> String {
    match code {
        crate::hint::Code::UnregisteredNetwork => format!("{e:#}"),
        // Without a selector this daemon never comes up on a multi-household
        // network - it retries on backoff forever - and the log is the only
        // place anyone will look. So it carries the whole remedy.
        crate::hint::Code::MultipleHouseholds => format!(
            "{e:#} -- this daemon names no room, so set Environment=X2ROCK_HOUSEHOLD=<room or \
             id> in the unit (`systemctl --user edit x2rock.service`) and restart it"
        ),
        crate::hint::Code::UnknownHousehold => format!(
            "{e:#} -- check Environment=X2ROCK_HOUSEHOLD in the unit (`systemctl --user cat \
             x2rock.service`); `x2rock households` lists what is reachable"
        ),
        // Nothing to reconfigure: the selector is right and that household is
        // simply not here. Retrying is the correct behaviour, so this only has
        // to say what is happening.
        crate::hint::Code::HouseholdUnreachable => format!("{e:#} -- retrying until it comes back"),
        // The speakers are right there and refusing; the switch is the remedy,
        // and once it is off the next retry connects on its own.
        crate::hint::Code::AuthenticationRequired => {
            format!("{e:#} -- retrying, and it connects once that is off")
        }
        _ => format!("no player: {e:#}"),
    }
}

/// Run until the process is stopped. Never returns `Ok` in practice; the `Result`
/// is for fatal setup errors such as an unreadable state file.
pub async fn run(explicit_ip: Option<IpAddr>, household: Option<&str>) -> Result<()> {
    // One line answering "which binary is this" before anything else is
    // logged. A unit can point at a stale build after a reinstall by another
    // route, and the journal is where that question gets asked.
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "?".into());
    log(&format!("x2rock {} running from {exe}", crate::VERSION));
    let mut state = State::load()?;

    // Neither source is required: without them a dead socket is still found by
    // the keepalive's silence limit, just a minute and a half later. So a
    // missing one is worth a line and nothing more.
    let restarts = Restarts::new();
    // Both are on the system bus, and share one connection to it.
    let (suspend, network) = match zbus::Connection::system().await {
        Ok(system) => (
            restarts.watch_suspend(&system).await,
            restarts.watch_network(&system).await,
        ),
        Err(e) => (Err(anyhow::anyhow!("{e}")), Err(anyhow::anyhow!("{e}"))),
    };
    if let Err(e) = suspend {
        log(&format!(
            "not watching for resume from suspend ({e:#}); \
             a dead socket will be found by the keepalive instead"
        ));
    }
    if let Err(e) = network {
        log(&format!(
            "not watching for network changes ({e:#}); \
             a move between networks will be found by the keepalive instead"
        ));
    }
    // One long-lived receiver, so a restart arriving while connecting or backing
    // off is still waiting to be seen rather than lost between subscriptions.
    let mut restarts = restarts.subscribe();

    // The session layer's progress lines ("rescanning", a player that did not
    // answer) are for a person at a terminal. Here `StatusLog` decides what
    // reaches the journal and coalesces it; those would otherwise land
    // uncoalesced on every retry while a household is switched off.
    session::silence_progress();
    let mut backoff = MIN_BACKOFF;
    let mut status = StatusLog::new(verbose());
    loop {
        // Computed here, not read out of the error, so a network switch is a
        // status change even when the failure text is identical - and connect()
        // returns nothing to read a fingerprint out of anyway.
        let fingerprint = netid::network_fingerprint();
        match session::connect(explicit_ip, &mut state, household, None).await {
            Ok(session) => {
                backoff = MIN_BACKOFF;
                // The publisher logs the rooms by name, so this transition is
                // already announced; clear coalescing so the next failure - even
                // the same one as before - logs afresh rather than as a repeat.
                status.reset();
                // The sockets date from here, so anything reported as having
                // changed before now is already answered by them.
                let established = Instant::now();
                match serve(session, established, &mut restarts).await {
                    Ok(()) => log("connection closed"),
                    Err(e) => log(&format!("{e:#}")),
                }
            }
            // The retry cadence is not part of the status: it ramps 1s..60s and
            // then holds, and folding it in would defeat the coalescing during
            // the ramp. The heartbeat's "N× in the last hour" conveys that the
            // daemon is still trying.
            Err(e) => {
                let line = connect_failure_line(crate::hint::of(&e).0, &e);
                status.note(format!("{fingerprint:?}|{e:#}"), &line);
            }
        }
        // Restored only under verbose: coalescing drops it because the backoff
        // ramps and would defeat the dedup, but when diagnosing reconnects the
        // ramp is exactly what you want to watch.
        if verbose() {
            log(&format!("retrying in {}s", backoff.as_secs()));
        }
        if let Some(reason) = wait_to_retry(&mut backoff, &mut restarts).await {
            log(&format!("{reason}; retrying now"));
        }

        // `discover` may have run while we were waiting. On a network this daemon
        // started out knowing nothing about, that file is the only way it ever
        // learns of a player: nothing here scans an unrecognised network on its
        // own. Re-reading costs one small file per retry and saves a restart.
        // A read error keeps the copy we have, which is better than none, and the
        // next pass tries again.
        match State::load() {
            Ok(fresh) => state = fresh,
            Err(e) => log(&format!("could not re-read remembered players ({e:#})")),
        }
    }
}

/// Sit out the backoff before the next connect - unless the network changes or
/// the machine resumes meanwhile, which is the moment a retry is most likely
/// to work and the one the design says resets the backoff
/// (docs/architecture.md, "capped exponential backoff"). Without this a
/// return to a known network early in a 60s wait sat out nearly all of it,
/// though the watcher had said so at once. Returns what cut it short, with the
/// backoff back at its floor; otherwise doubles it, up to the cap. A signal
/// that came in while connecting is already waiting here, and answers at once.
async fn wait_to_retry(
    backoff: &mut Duration,
    restarts: &mut broadcast::Receiver<Restart>,
) -> Option<crate::restart::Reason> {
    tokio::select! {
        _ = tokio::time::sleep(*backoff) => {
            *backoff = (*backoff * 2).min(MAX_BACKOFF);
            None
        }
        restart = restarted(restarts) => {
            *backoff = MIN_BACKOFF;
            Some(restart.reason)
        }
    }
}

/// Resolve when something has invalidated the connections, or never if nothing
/// is watching. Lagging behind a burst is not itself interesting - the next
/// receive still yields a real reason, and one reconnect answers all of them.
async fn restarted(restarts: &mut broadcast::Receiver<Restart>) -> Restart {
    loop {
        match restarts.recv().await {
            Ok(restart) => return restart,
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => std::future::pending::<()>().await,
        }
    }
}

/// What losing a socket means for the household.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Loss {
    /// The primary or a coordinator: the players it feeds go stale, so reconnect.
    Fatal,
    /// A member reached only for its own volume balance: log it and carry on.
    Tolerated,
}

/// Forward one connection's events onto the shared bus until it closes or is
/// aborted. Subscribing here (via `connection.events()`) before any `subscribe`
/// call is sent on that same connection is what keeps the initial snapshot from
/// being missed.
fn spawn_forwarder(
    connection: &Connection,
    tx: mpsc::UnboundedSender<Arc<Event>>,
    loss: Loss,
) -> JoinHandle<()> {
    let mut events = connection.events();
    let ip = connection.ip();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(event) => {
                    let lost = event.kind == Event::LOST;
                    if lost {
                        // Only this task knows which socket it was: they are all
                        // multiplexed onto one channel from here on.
                        log(&format!("{ip}: connection lost"));
                        // A member's socket was best effort when it was opened
                        // and stays that way when it goes: its balance slider
                        // freezes, and nothing else. Forwarding its LOST would
                        // have `follow` tear down every player for one flaky
                        // portable.
                        if loss == Loss::Tolerated {
                            return;
                        }
                    }
                    if tx.send(event).is_err() || lost {
                        return;
                    }
                }
                Err(RecvError::Lagged(n)) => {
                    log(&format!(
                        "{ip}: dropped {n} events; state will catch up on the next"
                    ));
                }
                Err(RecvError::Closed) => return,
            }
        }
    })
}

/// Serve one connection until it dies, closing every socket opened for it on
/// the way out.
async fn serve(
    mut session: Session,
    established: Instant,
    restarts: &mut broadcast::Receiver<Restart>,
) -> Result<()> {
    // Group-targeted commands and subscriptions go to that group's own
    // coordinator, which is not necessarily the player reached first - so a
    // connection is opened per distinct coordinator, in the session's pool.
    let result = follow(&mut session, established, restarts).await;

    // However this ended, close the sockets rather than leaving their reader
    // tasks parked on one - after a suspend they would otherwise sit on a dead
    // socket until the keepalive's silence limit, which is the delay this is
    // all here to avoid. Closing also releases the forwarders feeding on them.
    session.close().await;
    result
}

/// Publish the household and keep it current until something interrupts.
///
/// `session.groups` is kept current from the household's own `groups` events -
/// every one that parses, not only those that change the topology, since a
/// rename or a player's new address changes nothing `same_topology` compares.
/// Nothing in the loop reads it back yet; it is there for whatever asks the
/// daemon about the household next, which should not be the snapshot it
/// connected with.
async fn follow(
    session: &mut Session,
    established: Instant,
    restarts: &mut broadcast::Receiver<Restart>,
) -> Result<()> {
    // Handles, not borrows of `session`: both are cheap clones of an `Arc`, and
    // holding them leaves `session.groups` free to be replaced below.
    let connection = &session.connection.clone();
    let pool = session.pool.clone();
    let household = connection.household_id().await?;

    let (mut tx, mut events) = mpsc::unbounded_channel();
    // Listen before subscribing, so the initial snapshot is not missed.
    let mut forwarders = vec![spawn_forwarder(connection, tx.clone(), Loss::Fatal)];
    connection
        .subscribe_household("groups:1", &household)
        .await?;

    let mut rooms = publish(
        &mut Wiring {
            primary: connection,
            pool: &pool,
            tx: &tx,
            forwarders: &mut forwarders,
        },
        &session.groups,
    )
    .await?;

    // The household's UPnP switch, read off the primary and followed there:
    // a `settingsChanged` names the version each settings group is at, so a
    // change to `security` is heard without polling (both directions verified
    // on the office One SL, 2026-09-28). The primary survives a republish, so
    // one subscription serves the whole run.
    let primary_id = session
        .groups
        .players
        .iter()
        .find(|p| p.ip() == Some(connection.ip()))
        .map(|p| p.id.clone());
    let mut upnp = UpnpSwitch::default();
    if let Some(id) = &primary_id {
        upnp.read(connection, id).await;
        if let Err(e) = connection.subscribe_player("effectiveSettings:1", id).await {
            log(&format!("UPnP switch will not follow changes ({e:#})"));
        }
    }
    upnp.publish(&rooms).await;

    // Queue-version fetches run off this loop and answer here. A UPnP browse
    // has an 8s timeout; awaited inline, one wedged coordinator stalled every
    // room's events for that long. One fetch per group in flight at a time - a
    // burst of playback events collapses onto it - see `apply`.
    let (versions, mut fetched) = mpsc::unbounded_channel::<(String, Option<String>)>();
    let mut fetching = QueueFetches::default();

    loop {
        let event = tokio::select! {
            event = events.recv() => match event {
                Some(event) => event,
                None => bail!("event channel closed"),
            },
            done = fetched.recv() => {
                // Cannot close: `versions` lives on this stack.
                let Some((group_id, version)) = done else { continue };
                let again = fetching.done(&group_id);
                let room = rooms.iter().find(|s| s.imp().group_id == group_id);
                if let Some(version) = version
                    && let Some(room) = room
                    && let Some(property) = room.imp().apply_queue_version(version)
                {
                    announce(room, vec![property]).await;
                }
                // An event arrived while that fetch was out, so its answer may
                // already be old: one more, which every event since folds into.
                if again && let Some(room) = room {
                    fetching.want(room.imp(), &versions);
                }
                continue;
            }
            // The sockets did not survive whatever this was, even though they
            // still look open, so do not wait for them to say so. Unless they
            // postdate it: a change is reported a moment after it happened, and
            // a resume spends that moment retrying, so the reconnect it asked
            // for can already have landed. Sockets newer than the change are
            // the answer to it, not something to throw away.
            restart = restarted(restarts) => {
                if restart.at > established {
                    bail!("{}; reconnecting", restart.reason);
                }
                continue;
            }
        };
        if event.kind == Event::LOST {
            // Which one was said when it happened; any of them is fatal here.
            bail!("a player connection was lost; reconnecting");
        }

        match (event.namespace.as_str(), event.kind.as_str()) {
            ("groups:1", "groups") => {
                let groups = match Groups::deserialize(&event.body) {
                    Ok(groups) => groups,
                    Err(e) => {
                        log(&format!("ignoring unparseable groups event: {e}"));
                        continue;
                    }
                };
                let unchanged = same_topology(&rooms, &groups);
                session.groups = groups;
                if unchanged {
                    continue;
                }
                log("group topology changed; republishing");
                for handle in forwarders.drain(..) {
                    handle.abort();
                }
                // The primary carries the household subscription and is still in
                // use; the rest are about to be replaced. The pool never holds
                // the primary - `reach` answers its address with it directly -
                // so emptying the pool closes exactly the rest.
                pool.close_all().await;
                // A fresh bus, not a drained one. Aborting a forwarder is not
                // synchronous: one mid-poll on another worker can still push
                // the LOST that `close` just provoked, and on the old channel
                // that would arrive after republish and tear the new players
                // straight down again. Holding an old sender, it now delivers
                // nowhere.
                (tx, events) = mpsc::unbounded_channel();
                forwarders.push(spawn_forwarder(connection, tx.clone(), Loss::Fatal));
                // Dropping the old servers releases their bus names first.
                drop(rooms);
                rooms = publish(
                    &mut Wiring {
                        primary: connection,
                        pool: &pool,
                        tx: &tx,
                        forwarders: &mut forwarders,
                    },
                    &session.groups,
                )
                .await?;
                upnp.publish(&rooms).await;
            }
            ("effectiveSettings:1", _) => {
                let Some(id) = primary_id.as_deref() else {
                    continue;
                };
                if event.player_id.as_deref() != Some(id) {
                    continue;
                }
                let Ok(changed) = SettingsChanged::deserialize(&event.body) else {
                    continue;
                };
                if changed.security().is_some_and(|v| upnp.is_news(v)) {
                    upnp.read(connection, id).await;
                    upnp.publish(&rooms).await;
                }
            }
            // Player-scoped, so it is matched by player rather than by group.
            ("playerVolume:1", _) => {
                fan_out(
                    &rooms,
                    &event,
                    "playerVolume",
                    RoomPlayer::apply_member_volume,
                )
                .await;
            }
            // Player-scoped for the same reason as playerVolume:1: the TV
            // socket belongs to a player, not to the group around it, so a
            // soundbar that joined someone else's group still answers here.
            ("homeTheater:1", _) => {
                fan_out(
                    &rooms,
                    &event,
                    "homeTheater",
                    RoomPlayer::apply_home_theater,
                )
                .await;
            }
            ("playback:1" | "playbackMetadata:1" | "groupVolume:1", _) => {
                let Some(server) = rooms
                    .iter()
                    .find(|s| Some(&s.imp().group_id) == event.group_id.as_ref())
                else {
                    continue;
                };
                if let Err(e) = apply(server, &event, &versions, &mut fetching).await {
                    log(&format!("{}: {e:#}", server.imp().room));
                }
            }
            _ => {}
        }
    }
}

/// The household's UPnP switch as last read, and the `security` version that
/// read was at.
#[derive(Default)]
struct UpnpSwitch {
    allowed: Option<bool>,
    version: Option<String>,
}

impl UpnpSwitch {
    /// Whether a `settingsChanged` naming `security` at `version` says
    /// something the last read did not.
    fn is_news(&self, version: &str) -> bool {
        self.version.as_deref() != Some(version)
    }

    /// Read the switch. A failure is logged and keeps what was known: an
    /// unread switch publishes nothing, which a client takes as "on".
    async fn read(&mut self, connection: &Connection, player_id: &str) {
        match connection.security_settings(player_id).await {
            Ok(settings) => {
                let allowed = settings.attributes.allow_insecure_upnp;
                if self.allowed != Some(allowed) {
                    log(if allowed {
                        "UPnP is on for this household"
                    } else {
                        "UPnP is off for this household; the queue, the TV input, \
                         tone and night/dialog writes are withdrawn"
                    });
                }
                self.allowed = Some(allowed);
                self.version = Some(settings.timestamp);
            }
            Err(e) => log(&format!("could not read the UPnP switch ({e:#})")),
        }
    }

    async fn publish(&self, rooms: &[Server<RoomPlayer>]) {
        let Some(allowed) = self.allowed else {
            return;
        };
        for server in rooms {
            let properties = server.imp().apply_upnp(allowed);
            if !properties.is_empty() {
                announce(server, properties).await;
            }
        }
    }
}

/// Announce `properties` on the bus for one room, logging a failure by room
/// name. Nothing more can be done about one: the player's state is already
/// updated, and the next change announces again.
async fn announce(server: &Server<RoomPlayer>, properties: Vec<Property>) {
    if let Err(e) = server.properties_changed(properties).await {
        log(&format!("{}: {e:#}", server.imp().room));
    }
}

/// Offer a player-scoped event to every room. Only the room holding that
/// player as a member has anything to say about it - `apply` returns nothing
/// for the rest - so this is how an event without a group finds its player.
/// `label` names the namespace in the log line for a body that fails to parse.
async fn fan_out<T: DeserializeOwned>(
    rooms: &[Server<RoomPlayer>],
    event: &Event,
    label: &str,
    apply: impl Fn(&RoomPlayer, &str, &T) -> Vec<Property>,
) {
    let Some(player_id) = event.player_id.as_deref() else {
        return;
    };
    let body = match T::deserialize(&event.body) {
        Ok(body) => body,
        Err(e) => {
            log(&format!("ignoring unparseable {label} event: {e}"));
            return;
        }
    };
    for server in rooms {
        let properties = apply(server.imp(), player_id, &body);
        if properties.is_empty() {
            continue;
        }
        announce(server, properties).await;
    }
}

/// Publish an MPRIS player per group, seeded with current state, and subscribe
/// to the events that will keep it current. Each group's calls and
/// subscriptions go to that group's coordinator (opening a new connection and
/// forwarder the first time a coordinator is seen, reused after that).
///
/// Best effort per group, deliberately. A coordinator that cannot be reached
/// (unplugged, mid-reboot, still listed by `getGroups` for a while after
/// either) costs its own room; it must not cost the household its players,
/// which is what a `?` per group did: one bad coordinator failed publish,
/// which tore down every socket and reconnected into the same failure,
/// indefinitely. A skipped group leaves fewer players than groups, which
/// [`same_topology`] reads as a change, so the next groups event (the player
/// coming back is one) republishes and tries it again. Only nothing publishing
/// at all is an error, since then there is nothing for the daemon to keep alive.
async fn publish(wiring: &mut Wiring<'_>, groups: &Groups) -> Result<Vec<Server<RoomPlayer>>> {
    let mut servers = Vec::with_capacity(groups.groups.len());
    let mut names = HashSet::new();
    for group in &groups.groups {
        let room = room_of(groups, group);
        let suffix = bus_suffix_among(&room, &names);
        match publish_group(wiring, groups, group, &room, &suffix).await {
            Ok(server) => {
                log(&format!("{room} -> {}{suffix}", crate::mpris::BUS_PREFIX));
                names.insert(suffix);
                servers.push(server);
            }
            Err(e) => log(&format!(
                "{room}: not published ({e:#}); the rest of the household carries on"
            )),
        }
    }
    if servers.is_empty() && !groups.groups.is_empty() {
        bail!("no group could be published; reconnecting");
    }
    Ok(servers)
}

/// A group goes by its coordinator's room name; the group's own name is the
/// composite ("Dining Room + 1"), which no player answers to.
fn room_of(groups: &Groups, group: &proto::Group) -> String {
    groups
        .player(&group.coordinator_id)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| group.name.clone())
}

/// What every connection opened for the household is wired into: the primary
/// it falls back to, the pool it joins, the channel its events flow up, and
/// the list its forwarder is kept on. One bundle, since the three functions
/// that open connections all need all four.
struct Wiring<'a> {
    primary: &'a Connection,
    pool: &'a Pool,
    tx: &'a mpsc::UnboundedSender<Arc<Event>>,
    forwarders: &'a mut Vec<JoinHandle<()>>,
}

/// One group's player: seeded from its coordinator, named `room` (as
/// [`room_of`] has it) and `suffix` on the bus, subscribed to what keeps it
/// current.
async fn publish_group(
    wiring: &mut Wiring<'_>,
    groups: &Groups,
    group: &proto::Group,
    room: &str,
    suffix: &str,
) -> Result<Server<RoomPlayer>> {
    let coordinator_ip = groups.player(&group.coordinator_id).and_then(Player::ip);
    let conn = connection_to(wiring, coordinator_ip, Loss::Fatal).await?;

    let players = groups.members(group);
    // The TV socket belongs to a player, which need not be the one
    // coordinating: a soundbar that joined a Play:5's group still has its
    // HDMI, and `x2rock tv` finds it among the members the same way.
    let has_tv_input = players.iter().any(|p| p.has_tv());
    let members: Vec<(String, String)> = players
        .iter()
        .map(|p| (p.id.clone(), p.name.clone()))
        .collect();
    let player = RoomPlayer::new(
        conn.clone(),
        group.id.clone(),
        room.to_owned(),
        members.clone(),
        has_tv_input,
    );
    // Independent reads of one coordinator, so they go out together; the
    // socket multiplexes replies by command id.
    let (playback, metadata, volume) = tokio::try_join!(
        conn.playback_status(&group.id),
        conn.metadata(&group.id),
        conn.group_volume(&group.id),
    )?;
    player.apply_playback(&playback);
    player.apply_metadata(&metadata);
    player.apply_volume(&volume);

    let server = Server::new(suffix, player)
        .await
        .with_context(|| format!("publishing {}{suffix}", crate::mpris::BUS_PREFIX))?;
    tokio::try_join!(
        conn.subscribe_group("playback:1", &group.id),
        conn.subscribe_group("playbackMetadata:1", &group.id),
        conn.subscribe_group("groupVolume:1", &group.id),
    )?;
    // Per-member volume is player-scoped, not group-scoped: a group shares
    // one volume, and this is the balance underneath it. Player-scoped
    // commands are refused by anyone but that player - ERROR_INVALID_OBJECT_ID,
    // "Incorrect playerId" - so each member is subscribed on its own socket
    // rather than the coordinator's.
    // Best effort, like the group itself: a member that cannot be reached costs
    // its own balance slider and nothing more.
    for (id, name) in &members {
        let Some(member_ip) = groups.player(id).and_then(Player::ip) else {
            log(&format!("{name}: no address, so no per-room volume for it"));
            continue;
        };
        match connection_to(wiring, Some(member_ip), Loss::Tolerated).await {
            Ok(member) => {
                if let Err(e) = member.subscribe_player("playerVolume:1", id).await {
                    log(&format!("{name}: no per-room volume ({e:#})"));
                }
                // Night sound and speech enhancement belong to the player with
                // the TV socket, and only it answers for them - the same
                // player-scoped refusal that puts per-member volume on its own
                // connection. Seeded here because an event only arrives when
                // something changes, and a room nobody has touched today would
                // otherwise publish neither setting at all.
                let owns_tv = groups.player(id).is_some_and(|p| p.has_tv());
                if owns_tv {
                    match member.player_settings(id).await {
                        Ok(settings) => {
                            if let Some(options) = settings.home_theater {
                                let properties =
                                    server.imp().apply_home_theater(id, &(&options).into());
                                announce(&server, properties).await;
                            }
                        }
                        Err(e) => log(&format!("{name}: no night/dialog state ({e:#})")),
                    }
                    if let Err(e) = member.subscribe_player("homeTheater:1", id).await {
                        log(&format!(
                            "{name}: night/dialog will not follow changes ({e:#})"
                        ));
                    }
                }
            }
            Err(e) => log(&format!("{name}: could not be reached ({e:#})")),
        }
    }
    Ok(server)
}

/// A connection to one player, through the session's pool: reused when it is
/// held and alive, opened when it is not, and the primary for its own address
/// or an unknown one. A forwarder is hung on a socket this call opened - the
/// `bool` `reach` returns - and on nothing else, so a reused socket is never
/// forwarded twice. `loss` applies to a socket opened here; a pooled one keeps
/// the terms it was opened on, which is safe because coordinators are reached
/// before members.
async fn connection_to(
    wiring: &mut Wiring<'_>,
    ip: Option<IpAddr>,
    loss: Loss,
) -> Result<Connection> {
    let (connection, opened) = wiring.pool.reach(wiring.primary, ip).await?;
    if opened {
        wiring
            .forwarders
            .push(spawn_forwarder(&connection, wiring.tx.clone(), loss));
    }
    Ok(connection)
}

/// The initial `groups` snapshot describes what we just published; republishing
/// for it would flap every bus name once per connection.
fn same_topology(rooms: &[Server<RoomPlayer>], groups: &Groups) -> bool {
    let published: Vec<Published> = rooms
        .iter()
        .map(|s| Published {
            group_id: s.imp().group_id.clone(),
            room: s.imp().room.clone(),
            members: s.imp().members(),
        })
        .collect();
    still_published(&published, groups)
}

/// What one published player says about its group: the parts a groups event
/// can make wrong.
struct Published {
    group_id: String,
    room: String,
    members: Vec<(String, String)>,
}

/// Whether `groups` is what is already published.
///
/// A group `publish` skipped has no player carrying its id, so the `all`
/// below fails and any groups event republishes - which is the retry for it.
/// The length check guards the other direction: a player whose group has gone.
///
/// **Names count as well as ids.** A rename moves no id, so comparing ids
/// alone kept the old name published - in `Identity`, the bus name and the
/// member list - and the TUI, which addresses rooms by that name, could no
/// longer find the room. Republishing is the smallest way to put every name
/// right at once.
fn still_published(published: &[Published], groups: &Groups) -> bool {
    published.len() == groups.groups.len()
        && groups.groups.iter().all(|g| {
            published.iter().any(|p| {
                // Members resolved the way `publish` resolved them: a player id
                // the snapshot cannot name (transiently, while a player
                // rejoins) is absent from both sides, rather than making every
                // snapshot look like a change.
                p.group_id == g.id
                    && p.room == room_of(groups, g)
                    && p.members
                        .iter()
                        .map(|(id, name)| (id.as_str(), name.as_str()))
                        .eq(groups
                            .members(g)
                            .iter()
                            .map(|m| (m.id.as_str(), m.name.as_str())))
            })
        })
}

/// The queue-version fetches out, per group, and which groups have had an
/// event since theirs went out.
///
/// One fetch per group in flight: the events of a burst all want the same
/// answer. But an event that lands while one is out can mean a queue change
/// that fetch read too early to see, and it used to be dropped - the old
/// version was published and nothing asked again until some later event. So
/// it is remembered, and the fetch's return sends exactly one more.
#[derive(Default)]
struct QueueFetches {
    in_flight: HashSet<String>,
    dirty: HashSet<String>,
}

impl QueueFetches {
    /// A playback event says the version may have moved: fetch it now, or if
    /// one is already out, once more when it returns.
    fn want(
        &mut self,
        player: &RoomPlayer,
        versions: &mpsc::UnboundedSender<(String, Option<String>)>,
    ) {
        if !self.start(&player.group_id) {
            return;
        }
        let fetch = player.queue_version_fetch();
        let versions = versions.clone();
        let group_id = player.group_id.clone();
        tokio::spawn(async move {
            let _ = versions.send((group_id, fetch.await));
        });
    }

    /// Whether to send a fetch for `group` now: not while one is out, which
    /// marks it to go again instead.
    fn start(&mut self, group: &str) -> bool {
        if self.in_flight.contains(group) {
            self.dirty.insert(group.to_owned());
            return false;
        }
        self.in_flight.insert(group.to_owned());
        true
    }

    /// A fetch for `group` is back. Whether another is owed.
    fn done(&mut self, group: &str) -> bool {
        self.in_flight.remove(group);
        self.dirty.remove(group)
    }
}

async fn apply(
    server: &Server<RoomPlayer>,
    event: &Arc<Event>,
    versions: &mpsc::UnboundedSender<(String, Option<String>)>,
    fetching: &mut QueueFetches,
) -> Result<()> {
    let player = server.imp();
    let body = &event.body;
    // Under X2ROCK_LOG_EVENTS, the body exactly as it arrived. A partial
    // `playbackStatus` - one with no `playbackState` - is now folded in
    // silently and leaves no other trace, so this is the only way to catch one
    // in the act. Logged before the match, so a body that still fails to parse
    // is shown too.
    if log_events() {
        log(&format!(
            "{}: {} {}",
            player.room, event.namespace, event.body
        ));
    }
    let properties = match event.namespace.as_str() {
        "playback:1" => {
            // The namespace delivers failures as well as statuses, and a
            // `playbackError` deserializes *cleanly* into a `PlaybackStatus`
            // whose every field is `None` - so unless it is told apart here it
            // folds in as "nothing changed" and the only notice that a stream
            // died is thrown away. Logged as well as published: the journal is
            // where the answer to "why did the music stop overnight" has to be.
            if let Some(error) = proto::playback_error(&event.body) {
                log(&format!("{}: playback failed: {error}", player.room));
                let properties = player.apply_error(error);
                announce(server, properties).await;
                return Ok(());
            }
            let properties = player.apply_playback(&proto::PlaybackStatus::deserialize(body)?);
            // The queue's version - its `UpdateID` - has to be fetched rather
            // than read off the event; see `RoomPlayer::queue_version_fetch`,
            // which says why the pushed `queueVersion` cannot even say when.
            // Fetched off the event loop and folded in by `follow` when it
            // answers, as a Metadata of its own that supersedes the one built
            // here. One fetch per group at a time: the events of a burst all
            // want the same answer.
            fetching.want(player, versions);
            properties
        }
        "playbackMetadata:1" => {
            let status = proto::MetadataStatus::deserialize(body)?;
            remember(&status, player);
            player.apply_metadata(&status)
        }
        "groupVolume:1" => player.apply_volume(&proto::Volume::deserialize(body)?),
        _ => return Ok(()),
    };
    announce(server, properties).await;
    Ok(())
}

/// Note what just started playing, so it can be played again later.
///
/// **Nothing here may fail the caller.** This is the daemon, whose job is MPRIS
/// and transport, and a history is a convenience: every error is logged and
/// swallowed, and the `?`-free body is deliberate. A full disk must cost a line
/// in the journal, not a room that will no longer pause.
///
/// Cheap by construction too: the store is only rewritten when the object id
/// actually changes - [`RoomPlayer::track_changed`] remembers the last one per
/// room - so a track playing for four minutes writes once, however many
/// metadata events it sends.
fn remember(status: &proto::MetadataStatus, player: &RoomPlayer) {
    let Some(track) = status.track() else {
        return;
    };
    let (Some(id), Some(name)) = (track.id.as_ref(), track.name.as_deref()) else {
        return;
    };
    let Ok(mut bookmark) = crate::bookmarks::Bookmark::from_id(name, id) else {
        // A live stream has no id worth storing; that is normal, not an error.
        return;
    };
    // Only when the track changes. Every `playbackMetadata` event names the
    // current track - a queue edit, a new `nextItem`, a re-sent status - and
    // without this each one cost a lock, a read and an atomic rewrite of the
    // store for a track that was already the last thing remembered.
    if !player.track_changed(&bookmark.object_id) {
        return;
    }
    bookmark.artist = track.artist_name().map(str::to_owned);
    bookmark.art_url = track.image_url.clone();
    bookmark.kind = Some("track".into());
    bookmark.service_name = status
        .container
        .as_ref()
        .and_then(|c| c.service.as_ref())
        .and_then(|s| s.name.clone());

    let now = crate::credentials::now();

    // Under the file's lock: `x2rock keep` may be writing the same file at
    // this very moment, and without the lock one of the two was lost. Off the
    // event loop, since the lock can wait on that other process and the
    // events of every room would wait with it; nothing here reports back.
    tokio::task::spawn_blocking(move || {
        if let Err(e) = crate::bookmarks::Bookmarks::update(|list| Ok(list.note(bookmark, now))) {
            log(&format!("not recording history: {e:#}"));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A network change during the wait retries at once, from the floor; with
    /// none the backoff runs its full length and doubles.
    #[tokio::test(start_paused = true)]
    async fn a_network_change_cuts_the_backoff_short() {
        let (tx, mut rx) = broadcast::channel(1);
        let mut backoff = MAX_BACKOFF;
        let started = tokio::time::Instant::now();
        let signal = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let _ = tx.send(Restart {
                reason: crate::restart::Reason::NetworkChanged,
                at: Instant::now(),
            });
            tx
        });
        let reason = wait_to_retry(&mut backoff, &mut rx).await;
        assert!(matches!(
            reason,
            Some(crate::restart::Reason::NetworkChanged)
        ));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "sat out the backoff"
        );
        assert_eq!(backoff, MIN_BACKOFF);
        let _tx = signal.await.unwrap();

        let started = tokio::time::Instant::now();
        assert!(wait_to_retry(&mut backoff, &mut rx).await.is_none());
        assert!(started.elapsed() >= MIN_BACKOFF);
        assert_eq!(backoff, MIN_BACKOFF * 2);
    }

    /// An event during a fetch is answered by exactly one more fetch, however
    /// many arrive; without one, none follows.
    #[test]
    fn an_event_during_a_fetch_owes_one_more() {
        let mut fetches = QueueFetches::default();
        assert!(fetches.start("g"));
        assert!(!fetches.start("g"));
        assert!(!fetches.start("g"), "a burst folds into one");
        assert!(fetches.done("g"), "owed one more");
        assert!(fetches.start("g"));
        assert!(!fetches.done("g"), "nothing arrived during that one");
        assert!(fetches.start("g"), "idle again");
        assert!(fetches.start("h"), "groups are independent");
    }

    /// A rename moves no id and must still republish; an unchanged snapshot
    /// must not.
    #[test]
    fn a_rename_is_a_change_to_what_is_published() {
        let groups = |room: &str| -> Groups {
            serde_json::from_value(serde_json::json!({
                "groups": [{"id": "g", "name": room, "coordinatorId": "p", "playerIds": ["p", "q"]}],
                "players": [
                    {"id": "p", "name": room, "websocketUrl": "wss://10.0.0.2:1443/websocket/api"},
                    {"id": "q", "name": "Kitchen", "websocketUrl": "wss://10.0.0.3:1443/websocket/api"}
                ]
            }))
            .unwrap()
        };
        let published = [Published {
            group_id: "g".into(),
            room: "Den".into(),
            members: vec![("p".into(), "Den".into()), ("q".into(), "Kitchen".into())],
        }];
        assert!(still_published(&published, &groups("Den")));
        assert!(
            !still_published(&published, &groups("Study")),
            "renamed coordinator"
        );
        let mut member = groups("Den");
        member.players[1].name = "Pantry".into();
        assert!(!still_published(&published, &member), "renamed member");
    }

    /// The daemon names no room, so on a network with two households it can
    /// never resolve one by itself: it retries on backoff forever and the
    /// journal is the only place anyone will look. The line therefore has to
    /// carry the whole remedy - and name the **env var**, because nothing
    /// passes `--household` to a systemd unit.
    #[test]
    fn the_household_lines_name_the_env_var_not_the_flag() {
        let e = anyhow::anyhow!("2 Sonos households are reachable");
        let line = connect_failure_line(crate::hint::Code::MultipleHouseholds, &e);
        assert!(line.contains("X2ROCK_HOUSEHOLD"), "{line}");
        assert!(
            !line.contains("--household"),
            "a unit takes no flags: {line}"
        );
        assert!(line.contains("systemctl"), "say how to set it: {line}");

        let line = connect_failure_line(crate::hint::Code::UnknownHousehold, &e);
        assert!(line.contains("X2ROCK_HOUSEHOLD"), "{line}");
        assert!(!line.contains("--household"), "{line}");

        // This one is not misconfiguration - the selector is right and the
        // household is away - so it must not tell anyone to go edit the unit.
        let line = connect_failure_line(crate::hint::Code::HouseholdUnreachable, &e);
        assert!(!line.contains("X2ROCK_HOUSEHOLD"), "{line}");
        assert!(line.contains("retrying"), "{line}");
    }

    /// Authentication switched on is the speakers refusing, not anything the
    /// unit got wrong: the line keeps the refusal, which names the switch, and
    /// says the daemon carries on, since the switch going off is the whole fix.
    #[test]
    fn authentication_on_keeps_retrying_and_names_no_unit_setting() {
        let e = anyhow::anyhow!("the speakers refused x2rock: Authentication is on");
        let line = connect_failure_line(crate::hint::Code::AuthenticationRequired, &e);
        assert!(line.starts_with("the speakers refused x2rock"), "{line}");
        assert!(line.contains("retrying"), "{line}");
        assert!(!line.contains("X2ROCK_HOUSEHOLD"), "{line}");
        assert!(!line.starts_with("no player"), "{line}");
    }

    /// A generic failure is framed by its consequence, and the
    /// unregistered-network line must not lead with the name of the other
    /// code - agents are taught to tell them apart here.
    #[test]
    fn a_generic_failure_says_no_player_and_an_unregistered_network_says_only_that() {
        let e = anyhow::anyhow!("unregistered network (gateway aa:bb)");
        assert_eq!(
            connect_failure_line(crate::hint::Code::UnregisteredNetwork, &e),
            "unregistered network (gateway aa:bb)"
        );

        let e = anyhow::anyhow!("connection refused");
        assert_eq!(
            connect_failure_line(crate::hint::Code::Unknown, &e),
            "no player: connection refused"
        );
    }

    #[test]
    fn a_held_status_is_silent_until_the_heartbeat_then_counts_the_silence() {
        let t0 = Instant::now();
        let mut s = StatusLog::new(false);
        // First sighting of a status logs.
        assert_eq!(s.decide("unreg|net-a".into(), t0), Some(Emit::Fresh));
        // Same status inside the window says nothing, however many passes.
        assert_eq!(
            s.decide("unreg|net-a".into(), t0 + Duration::from_secs(60)),
            None
        );
        assert_eq!(
            s.decide("unreg|net-a".into(), t0 + Duration::from_secs(120)),
            None
        );
        // Past the window, one line, counting itself plus the two it held.
        assert_eq!(
            s.decide(
                "unreg|net-a".into(),
                t0 + HEARTBEAT + Duration::from_secs(1)
            ),
            Some(Emit::Heartbeat(3))
        );
        // And the window starts over from that heartbeat.
        assert_eq!(
            s.decide(
                "unreg|net-a".into(),
                t0 + HEARTBEAT + Duration::from_secs(2)
            ),
            None
        );
    }

    #[test]
    fn a_network_switch_flushes_at_once_without_waiting_for_the_heartbeat() {
        let t0 = Instant::now();
        let mut s = StatusLog::new(false);
        assert_eq!(s.decide("unreg|net-a".into(), t0), Some(Emit::Fresh));
        assert_eq!(
            s.decide("unreg|net-a".into(), t0 + Duration::from_secs(1)),
            None
        );
        // The fingerprint is in the key, so moving to another network is a
        // different status and logs immediately - a move is worth seeing.
        assert_eq!(
            s.decide("unreg|net-b".into(), t0 + Duration::from_secs(2)),
            Some(Emit::Fresh)
        );
    }

    #[test]
    fn reset_makes_the_next_identical_status_log_rather_than_coalesce() {
        let t0 = Instant::now();
        let mut s = StatusLog::new(false);
        assert_eq!(s.decide("fail|net-a".into(), t0), Some(Emit::Fresh));
        // A connection came and went; the failure that follows must not be read
        // as a continuation of the run before it.
        s.reset();
        assert_eq!(
            s.decide("fail|net-a".into(), t0 + Duration::from_secs(1)),
            Some(Emit::Fresh)
        );
    }

    #[test]
    fn verbose_logs_every_pass_with_no_coalescing() {
        let t0 = Instant::now();
        let mut s = StatusLog::new(true);
        // The same status, back to back inside the window, still logs each time -
        // never suppressed, never folded into a heartbeat.
        assert_eq!(s.decide("unreg|net-a".into(), t0), Some(Emit::Fresh));
        assert_eq!(
            s.decide("unreg|net-a".into(), t0 + Duration::from_secs(1)),
            Some(Emit::Fresh)
        );
        assert_eq!(
            s.decide("unreg|net-a".into(), t0 + Duration::from_secs(2)),
            Some(Emit::Fresh)
        );
    }
}
