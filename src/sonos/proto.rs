//! Wire types for the Sonos Control API.
//!
//! The same JSON protocol is spoken by the cloud API and by players on the LAN.
//! Every exchange is a two-element array: `[header, body]`.
//!
//! These mirror the wire format rather than current use, so some fields are
//! deserialized before anything reads them.
#![allow(dead_code)]

use std::fmt;
use std::net::IpAddr;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// First element of every response and event.
///
/// `Serialize` is here for `x2rock raw`, which prints the header back out: a
/// probe that hid the header would hide half of what it went to find.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Header {
    pub namespace: Option<String>,
    pub household_id: Option<String>,
    pub group_id: Option<String>,
    pub player_id: Option<String>,
    /// Echoed from the command, so replies can be matched to callers.
    pub cmd_id: Option<String>,
    pub response: Option<String>,
    pub success: Option<bool>,
    /// Present on events; also `globalError` on failures.
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

/// Something the player told us unprompted, after a `subscribe`.
#[derive(Debug)]
pub struct Event {
    pub namespace: String,
    /// `playbackStatus`, `metadataStatus`, `groupVolume`, `groups`, ...
    pub kind: String,
    pub group_id: Option<String>,
    pub player_id: Option<String>,
    pub body: serde_json::Value,
}

impl Event {
    /// Synthetic: the connection died. Delivered last, so listeners can stop waiting.
    pub const LOST: &str = "connectionLost";

    pub fn new(header: Header, body: serde_json::Value) -> Self {
        Self {
            namespace: header.namespace.unwrap_or_default(),
            kind: header.kind.unwrap_or_default(),
            group_id: header.group_id,
            player_id: header.player_id,
            body,
        }
    }

    pub fn lost() -> Self {
        Self {
            namespace: "x2rock".into(),
            kind: Self::LOST.into(),
            group_id: None,
            player_id: None,
            body: serde_json::Value::Null,
        }
    }
}

/// Body of a failed command.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorBody {
    pub error_code: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Groups {
    pub groups: Vec<Group>,
    pub players: Vec<Player>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    pub id: String,
    pub name: String,
    pub coordinator_id: String,
    /// Present in `getGroups` replies, absent from `groups` events.
    #[serde(default)]
    pub playback_state: String,
    pub player_ids: Vec<String>,
}

impl Group {
    /// `PLAYBACK_STATE_PLAYING` -> `PLAYING`, as [`PlaybackStatus::state`]
    /// reads it; empty off a `groups` event, which carries no state.
    pub fn state(&self) -> &str {
        self.playback_state
            .strip_prefix("PLAYBACK_STATE_")
            .unwrap_or(&self.playback_state)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Player {
    pub id: String,
    pub name: String,
    /// Each player reports its own URL, so reaching one player reveals them all.
    pub websocket_url: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl Player {
    /// The player's address, taken from its own `wss://<ip>:1443/...` URL.
    pub fn ip(&self) -> Option<IpAddr> {
        super::host_ip(&self.websocket_url)
    }

    /// [`ip`](Self::ip), or the error every per-speaker path gives when the
    /// player reported no address - a speaker-scoped call must go to that
    /// speaker, so there is nothing to fall back to.
    pub fn reach_ip(&self) -> anyhow::Result<IpAddr> {
        self.ip().ok_or_else(|| {
            anyhow::anyhow!("{} did not report an address to reach it on", self.name)
        })
    }

    /// Whether this speaker has a TV input - a soundbar.
    ///
    /// The capability string was written out at six call sites across three
    /// files, which made it the only thing tying them together; a second name
    /// for the same idea, or a rename by Sonos, was a six-site grep with two of
    /// the sites in a file nobody editing the others would open.
    pub fn has_tv(&self) -> bool {
        self.capabilities.iter().any(|c| c == "HT_PLAYBACK")
    }
}

impl Groups {
    pub fn player(&self, id: &str) -> Option<&Player> {
        self.players.iter().find(|p| p.id == id)
    }

    pub fn members(&self, group: &Group) -> Vec<&Player> {
        group
            .player_ids
            .iter()
            .filter_map(|id| self.player(id))
            .collect()
    }

    /// The group to act on: the one containing a player with this room name, or
    /// with no name given, the only group there is.
    pub fn resolve(&self, room: Option<&str>) -> Result<&Group> {
        match room {
            Some(name) => {
                let wanted = name.to_lowercase();
                self.groups
                    .iter()
                    .find(|g| {
                        self.members(g)
                            .iter()
                            .any(|p| p.name.to_lowercase() == wanted)
                    })
                    .ok_or_else(|| self.unknown_room(name))
            }
            None => match self.groups.as_slice() {
                [only] => Ok(only),
                [] => bail!("this household has no groups"),
                _ => bail!(
                    "this household has several groups; choose one with --room. Rooms: {}",
                    self.room_names()
                ),
            },
        }
    }

    /// The player with this name. Rooms are players, but groups are named after
    /// whichever player coordinates them, so grouping has to resolve players
    /// rather than groups - "Kitchen" the speaker outlives "Kitchen" the group.
    pub fn player_named(&self, name: &str) -> Result<&Player> {
        let wanted = name.to_lowercase();
        self.players
            .iter()
            .find(|p| p.name.to_lowercase() == wanted)
            .ok_or_else(|| self.unknown_room(name))
    }

    /// The `unknown_room` error, shared by every name-resolution site: the room
    /// list and the typo-tolerant near-misses ride along in its `data`, so an
    /// agent fixes a mistyped name from this one reply. Both `resolve` and
    /// `player_named` raise it, so they cannot word or shape it differently.
    fn unknown_room(&self, name: &str) -> anyhow::Error {
        let rooms: Vec<&str> = self.players.iter().map(|p| p.name.as_str()).collect();
        let did_you_mean = near_matches(name, &rooms);
        crate::hint::Hint::new(
            format!("no room named {name:?}. Rooms: {}", rooms.join(", ")),
            crate::hint::Code::UnknownRoom,
            Some("x2rock rooms".into()),
        )
        .with_data(serde_json::json!({
            "did_you_mean": did_you_mean,
            "rooms": rooms,
        }))
        .into()
    }

    /// The group a player currently belongs to.
    pub fn group_of(&self, player_id: &str) -> Option<&Group> {
        self.groups
            .iter()
            .find(|g| g.player_ids.iter().any(|id| id == player_id))
    }

    pub fn room_names(&self) -> String {
        self.players
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Room names close enough to a mistyped one to be worth suggesting: a small
/// edit distance (so "bedoom" finds "Bedroom") or one name containing the other
/// (so a fragment finds its room). Ordered nearest-first, and capped, because a
/// long list of guesses is no better than none.
fn near_matches(query: &str, candidates: &[&str]) -> Vec<String> {
    let q = query.to_lowercase();
    let mut scored: Vec<(usize, &str)> = candidates
        .iter()
        .filter_map(|&name| {
            let lower = name.to_lowercase();
            let distance = levenshtein(&q, &lower);
            // A third of the longer word (at least one edit), or a containment
            // either way - loose enough for a typo, tight enough to stay useful.
            let tolerance = (q.len().max(lower.len()) / 3).max(1);
            (distance <= tolerance || lower.contains(&q) || q.contains(&lower))
                .then_some((distance, name))
        })
        .collect();
    scored.sort_by_key(|&(distance, _)| distance);
    scored
        .into_iter()
        .take(3)
        .map(|(_, n)| n.to_string())
        .collect()
}

/// Ordinary Levenshtein edit distance, two rolling rows.
fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        curr[0] = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// `playback:1 getPlaybackStatus`, and the body of `playbackStatus` events.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackStatus {
    /// **Absent from some event bodies**, though present in every
    /// `getPlaybackStatus` reply seen here. Observed missing four times in a day
    /// on firmware 95.0-77060 (2026-09-02/03), which used to fail the whole
    /// event's deserialization and drop it - position, play modes and the
    /// queue-version refresh going with it, leaving MPRIS stale until the next
    /// event.
    ///
    /// `None` therefore means *unchanged*, never stopped: a consumer keeps the
    /// state it already had. Defaulting it to an empty string instead would
    /// report a playing room as stopped, because that is the arm an unknown
    /// state falls into.
    pub playback_state: Option<String>,
    /// `None` means unchanged, for the same reason and in the same events: a
    /// partial body omits this alongside `playback_state`, and defaulting it to
    /// 0 would rewind the position every time one arrived.
    pub position_millis: Option<u64>,
    /// Bumps whenever the queue changes - the cue to re-read it over UPnP.
    pub queue_version: Option<String>,
    /// The current item's id, which is **the 1-based queue position** whenever
    /// the queue is what is driving, and an opaque hash otherwise (a radio
    /// stream, a service station).
    ///
    /// Verified by moving a track: removing the queue's second entry left "Zero
    /// to Hero" at position 2 instead of 3, and its `itemId` read 2 - so this
    /// follows the position rather than identifying an item, and renumbers when
    /// the queue is edited. See [`Self::queue_position`].
    pub item_id: Option<String>,
    /// `None` means unchanged, for the same reason as the fields above.
    ///
    /// This used to be `#[serde(default)]`, which is all-false - "nothing is
    /// allowed". A body that simply does not mention the actions was therefore
    /// read as a source that cannot play, pause, skip or seek, and a consumer
    /// tracking state across events published exactly that. A `playbackError`
    /// carries none of these fields, so every failed stream did it.
    pub available_playback_actions: Option<PlaybackActions>,
    /// `None` means unchanged, as above: defaulting to all-false reported a
    /// queue on repeat as a queue on nothing.
    pub play_modes: Option<PlayModes>,
}

/// What the current source allows. A radio stream, for instance, cannot skip,
/// and neither it nor a service's station can be shuffled or repeated.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackActions {
    #[serde(default)]
    pub can_play: bool,
    #[serde(default)]
    pub can_pause: bool,
    #[serde(default)]
    pub can_skip: bool,
    #[serde(default)]
    pub can_skip_back: bool,
    #[serde(default)]
    pub can_seek: bool,
    #[serde(default)]
    pub can_repeat: bool,
    #[serde(default)]
    pub can_repeat_one: bool,
    #[serde(default)]
    pub can_shuffle: bool,
    /// Confirmed sent by this household's firmware (2026-09-09), true on a
    /// queue and alongside every other flag here.
    #[serde(default)]
    pub can_crossfade: bool,
}

impl PlaybackActions {
    /// Turning repeat off is always allowed; turning it on is not. One place for
    /// the rule, so the CLI and the MPRIS setter cannot drift apart.
    pub fn allows(&self, repeat: Repeat) -> bool {
        match repeat {
            Repeat::Off => true,
            Repeat::All => self.can_repeat,
            Repeat::One => self.can_repeat_one,
        }
    }
}

/// How the queue is traversed. Sonos keeps `repeat` and `repeatOne` as two flags;
/// [`PlayModes::repeat`] folds them into the one three-way setting that the
/// Sonos app, MPRIS `LoopStatus` and everyone else actually present.
#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayModes {
    #[serde(default)]
    pub repeat: bool,
    #[serde(default)]
    pub repeat_one: bool,
    #[serde(default)]
    pub shuffle: bool,
    #[serde(default)]
    pub crossfade: bool,
}

impl PlayModes {
    pub fn repeat(&self) -> Repeat {
        if self.repeat_one {
            Repeat::One
        } else if self.repeat {
            Repeat::All
        } else {
            Repeat::Off
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Repeat {
    #[default]
    Off,
    /// The whole queue.
    All,
    /// The current track.
    One,
}

impl Repeat {
    pub fn as_str(self) -> &'static str {
        match self {
            Repeat::Off => "off",
            Repeat::All => "all",
            Repeat::One => "one",
        }
    }

    pub fn parse(text: &str) -> Option<Repeat> {
        match text {
            "off" => Some(Repeat::Off),
            "all" => Some(Repeat::All),
            "one" => Some(Repeat::One),
            _ => None,
        }
    }

    /// Fills in "what <room> is playing cannot be ___", so the CLI error and the
    /// D-Bus `NotSupported` say the same thing.
    pub fn denied_as(self) -> &'static str {
        match self {
            Repeat::Off => "unrepeated",
            Repeat::All => "repeated",
            Repeat::One => "repeated one track at a time",
        }
    }
}

impl PlaybackStatus {
    /// `PLAYBACK_STATE_PLAYING` -> `PLAYING`, and `None` when the player sent
    /// no state at all - see [`PlaybackStatus::playback_state`].
    pub fn state(&self) -> Option<&str> {
        self.playback_state
            .as_deref()
            .map(|state| state.strip_prefix("PLAYBACK_STATE_").unwrap_or(state))
    }

    /// The actions the source allows, reading an absent set as all-false.
    ///
    /// For a one-shot reader - the CLI, off a `getPlaybackStatus` reply, which
    /// has always carried them. Anything tracking state across events wants the
    /// `Option` itself, because there "absent" means keep what you had.
    pub fn actions(&self) -> PlaybackActions {
        self.available_playback_actions.unwrap_or_default()
    }

    /// The play modes, reading an absent set as all-false. Same caveat as
    /// [`Self::actions`].
    pub fn modes(&self) -> PlayModes {
        self.play_modes.unwrap_or_default()
    }

    /// Where in the queue this is, 1-based, or `None` when the queue is not the
    /// source.
    ///
    /// `itemId` carries the position for a queue and an opaque hash for a
    /// stream, so parsing is the discriminator: a hash never reads as a number.
    /// The *length* is not here - that needs the queue itself, over UPnP - so
    /// this is a position without a total on purpose.
    pub fn queue_position(&self) -> Option<u32> {
        self.item_id.as_deref()?.parse().ok()
    }
}

/// The other body `playback:1` delivers: a failure to play something.
///
/// Every field is optional because the players do not send them all - a second
/// error moments after the first arrived here with no `itemId` at all.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackError {
    pub error_code: Option<String>,
    pub reason: Option<String>,
    pub track_name: Option<String>,
    pub service_name: Option<String>,
    /// The queue it was playing from, where it was a queue.
    pub queue_version: Option<String>,
}

impl PlaybackError {
    /// The music service that failed, where the player names one. A direct
    /// stream's error carries its URL's scheme there instead (`"https:"`).
    pub fn service(&self) -> Option<&str> {
        self.service_name
            .as_deref()
            .filter(|s| !s.trim().is_empty() && !s.ends_with(':'))
    }

    /// Why, in words, for the reasons seen from a real player.
    pub fn why(&self) -> String {
        match self.reason.as_deref().or(self.error_code.as_deref()) {
            Some("ERROR_LOST_CONNECTION") => "lost the connection".into(),
            Some("ERROR_CANT_REACH_SERVER") => "couldn't reach its server".into(),
            Some("ERROR_NO_PLAYABLE_CONTENT" | "ERROR_PLAYBACK_NO_PLAYABLE_CONTENT") => {
                "found nothing it could play".into()
            }
            Some(code) => code
                .trim_start_matches("ERROR_")
                .to_ascii_lowercase()
                .replace('_', " "),
            None => "no reason given".into(),
        }
    }

    /// One line for a person: the service if it is named, else the track.
    pub fn sentence(&self) -> String {
        let why = self.why();
        match (self.service(), self.track_name.as_deref()) {
            (Some(service), _) => format!("Couldn't play from {service}: {why}"),
            (None, Some(track)) => format!("Couldn't play {track:?}: {why}"),
            (None, None) => format!("Couldn't play this: {why}"),
        }
    }

    /// This error, or the `standing` one where this is only the player giving
    /// up on the same queue. It fails each track by name, then sends a last
    /// error naming nothing, which would bury the ones that say which service
    /// it was (captured by x2rocktv off a lapsed Saavn account, 2026-10-23).
    pub fn or_standing(self, standing: Option<PlaybackError>) -> PlaybackError {
        match standing {
            Some(old)
                if old.service().is_some()
                    && self.service().is_none()
                    && self.track_name.is_none()
                    && self.queue_version.is_some()
                    && self.queue_version == old.queue_version =>
            {
                old
            }
            _ => self,
        }
    }
}

impl fmt::Display for PlaybackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `reason` is the specific half (ERROR_CANT_REACH_SERVER) and
        // `errorCode` the general one (ERROR_PLAYBACK_FAILED), so prefer the
        // first and fall back rather than printing both.
        let why = self
            .reason
            .as_deref()
            .or(self.error_code.as_deref())
            .unwrap_or("no reason given");
        match self.track_name.as_deref() {
            Some(track) => write!(f, "{why} on {track:?}"),
            None => write!(f, "{why}"),
        }
    }
}

/// Why a room is silent, for as long as that is true: its last
/// [`PlaybackError`], held against everything the room reports since.
///
/// The player says it once, in an event, and takes nothing back; when it stops
/// being the answer is worked out here, for the daemon and the deck alike.
#[derive(Debug, Clone, Default)]
pub struct StandingError {
    error: Option<PlaybackError>,
    /// The last raw state, without its prefix.
    state: Option<String>,
    /// What the room fell back to after the error, once it stopped trying.
    fell_back_to: Option<String>,
}

impl StandingError {
    /// The player failed to play something. Over music it is not kept: a track
    /// skipped inside an album can be reported after the next has started, and
    /// nothing about it explains a silence that comes later.
    pub fn raised(&mut self, error: PlaybackError) {
        if self.state.as_deref() != Some("PLAYING") {
            self.error = Some(error.or_standing(self.error.take()));
        }
    }

    /// The room's state, as [`PlaybackStatus::state`] gives it.
    ///
    /// Buffering ends an error only from a stop, where it is a new attempt: a
    /// queue failing its way down buffers each track in turn and goes idle only
    /// when it gives up (Media Room, 2026-12-29).
    pub fn state(&mut self, state: &str) {
        let stopped = matches!(self.state.as_deref(), Some("IDLE" | "STOPPED"));
        if matches!(state, "PLAYING" | "PAUSED") || (state == "BUFFERING" && stopped) {
            self.error = None;
        }
        if !matches!(state, "IDLE" | "STOPPED") {
            self.fell_back_to = None;
        }
        self.state = Some(state.to_string());
    }

    /// What the room has loaded. It lets go of an error the room has moved on
    /// from without playing: the TV input, an emptied room, or something new
    /// loaded and not started.
    ///
    /// The room moves by itself first. Giving up on a TIDAL album, it went back
    /// to the queue's first row within 0.02 s of the last error, so the first
    /// thing it settles on is not a change (Media Room, 2026-12-29).
    pub fn loaded(&mut self, meta: &MetadataStatus) {
        if meta.input_format().is_some() || meta.nothing_loaded() {
            self.error = None;
        }
        if self.error.is_none() || !matches!(self.state.as_deref(), Some("IDLE" | "STOPPED")) {
            return;
        }
        let container = meta.container.as_ref().map(|c| {
            let id = c.id.as_ref().map(|id| id.object_id.as_str());
            format!("{id:?} {:?}", c.name)
        });
        match &self.fell_back_to {
            Some(before) if container.as_ref() != Some(before) => self.error = None,
            Some(_) => {}
            None => self.fell_back_to = container,
        }
    }

    /// The error as one line for a person, while it stands.
    pub fn sentence(&self) -> Option<String> {
        self.error.as_ref().map(PlaybackError::sentence)
    }
}

/// A `playback:1` body read as an error, or `None` if it is a status.
///
/// The namespace carries both shapes and only `_objectType` tells them apart.
/// It matters because a `PlaybackError` deserializes *cleanly* into a
/// `PlaybackStatus` - every field of one is optional and none of them appears
/// in the other - so an error folds in silently as "nothing changed" unless it
/// is caught here first.
pub fn playback_error(body: &serde_json::Value) -> Option<PlaybackError> {
    if body.get("_objectType")?.as_str()? != "playbackError" {
        return None;
    }
    PlaybackError::deserialize(body).ok()
}

/// `playlists:1 getPlaylists`: the household's saved queues.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistsList {
    #[serde(default)]
    pub playlists: Vec<Playlist>,
}

/// One saved queue - what the Sonos app calls a Sonos playlist.
///
/// **The id here is bare** (`"0"`), where UPnP's `SaveQueue` answers `SQ:0` and
/// `queue sources` reports that form. They are not interchangeable:
/// `loadPlaylist` refuses `SQ:0` with `ERROR_INVALID_OBJECT_ID`, so a caller
/// holding the UPnP form has to resolve it through this list rather than
/// trimming the prefix and hoping.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Playlist {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub track_count: Option<u32>,
}

/// `playbackMetadata:1 getMetadataStatus`, and the body of `metadataStatus` events.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataStatus {
    /// The album, playlist or station being played from.
    pub container: Option<Container>,
    pub current_item: Option<QueueItem>,
    pub next_item: Option<QueueItem>,
    /// The station's own free-form text about what is playing *now* - ICY
    /// metadata read off the stream by the player and passed through verbatim,
    /// e.g. `"Eguana - Kineta Lounge"`.
    ///
    /// **The only now-playing a service-less stream has.** A stream loaded by
    /// URL has no `currentItem` and no track object at all, so without this a
    /// room playing internet radio reports its station name and nothing else.
    /// The same string appears in UPnP's DIDL as `r:streamContent`; this is the
    /// cheaper source, since the metadata reply is already being fetched.
    ///
    /// Deliberately not parsed. "Artist - Title" is an Icecast *convention*,
    /// not a format - stations put a show name, a slogan or nothing at all in
    /// the same field - so splitting it on a hyphen would invent an artist
    /// wherever the guess happened to fit.
    #[serde(default)]
    pub stream_info: Option<String>,
}

impl MetadataStatus {
    /// The current item's track, when there is one.
    pub fn track(&self) -> Option<&Track> {
        self.current_item.as_ref()?.track.as_ref()
    }

    /// What the room is showing: the track's name, else the container's. The
    /// one derivation, so `now`, the MPRIS title and anything else that says
    /// "what is on" say the same thing.
    pub fn title(&self) -> Option<&str> {
        self.track()
            .and_then(|t| t.name.as_deref())
            .or_else(|| self.container.as_ref().and_then(|c| c.name.as_deref()))
    }

    /// The current track's artist.
    pub fn artist(&self) -> Option<&str> {
        self.track()?.artist_name()
    }

    /// The track's art, else the container's - a station has art of its own
    /// and no track to hang it on.
    pub fn art_url(&self) -> Option<&str> {
        self.track()
            .and_then(|t| t.image_url.as_deref())
            .or_else(|| self.container.as_ref()?.image_url.as_deref())
    }

    /// What a soundbar is receiving over HDMI - present only on its TV input,
    /// which makes its presence the answer to "is this the TV?".
    pub fn input_format(&self) -> Option<&HomeTheaterFormat> {
        self.container.as_ref()?.ht_input_format.as_ref()
    }

    /// Nothing is loaded: no item and no container. A URL stream has no item
    /// but names its host in the container; the TV input has no item but its
    /// format in the container; only an emptied room has neither.
    pub fn nothing_loaded(&self) -> bool {
        let named = |c: &Container| c.id.is_some() || c.name.is_some();
        self.current_item.is_none()
            && !self.container.as_ref().is_some_and(named)
            && self.input_format().is_none()
    }

    /// [`stream_info`](Self::stream_info) trimmed, and `None` when that
    /// leaves nothing - a station that sends blank text has said nothing.
    pub fn stream_info(&self) -> Option<&str> {
        self.stream_info
            .as_deref()
            .map(str::trim)
            .filter(|info| !info.is_empty())
    }
}

/// How Sonos names a piece of a service's catalogue: what it is, which service
/// it belongs to, and which of the household's accounts on that service.
///
/// The three together are enough to enqueue the item again later, without any
/// credential of our own - the player resolves the account it already holds.
/// `accountId` reads like `sn_3`, and the same `3` appears as `sn=3` inside the
/// player's own `x-sonosapi-*` URIs.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MusicObjectId {
    pub object_id: String,
    pub service_id: Option<String>,
    pub account_id: Option<String>,
}

impl MusicObjectId {
    /// The account serial from `sn_3`, as the `sn=` a playback URI wants.
    pub fn account_serial(&self) -> Option<&str> {
        self.account_id.as_deref()?.strip_prefix("sn_")
    }

    /// Whether this names real service content. A player reports `objectId: "-1"`
    /// for a container it has nothing to say about - a radio station's "album",
    /// for instance - and that is not something to store or replay.
    pub fn is_real(&self) -> bool {
        !self.object_id.is_empty() && self.object_id != "-1"
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Container {
    pub id: Option<MusicObjectId>,
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub service: Option<Named>,
    pub image_url: Option<String>,
    /// Present only while a soundbar is on its TV input.
    pub ht_input_format: Option<HomeTheaterFormat>,
}

/// What a soundbar is actually receiving over HDMI, which is not the same as
/// what the source claims to send: a TV or streaming box that has quietly
/// dropped to stereo reports `Dolby Digital` with two channels and no LFE.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeTheaterFormat {
    #[serde(default)]
    pub num_ground_channels: u8,
    /// The player spells this one `numLFEChannels`, which is not the casing
    /// `rename_all` derives from the field name.
    #[serde(default, rename = "numLFEChannels")]
    pub num_lfe_channels: u8,
    #[serde(default)]
    pub num_height_channels: u8,
    /// The codec, e.g. `Dolby Digital`, `Dolby Digital Plus`, `PCM`.
    pub stream_description: Option<String>,
}

impl HomeTheaterFormat {
    /// The channel layout as people write it: `2.0`, `5.1`, `5.1.2`.
    pub fn channels(&self) -> String {
        let base = format!("{}.{}", self.num_ground_channels, self.num_lfe_channels);
        if self.num_height_channels > 0 {
            format!("{base}.{}", self.num_height_channels)
        } else {
            base
        }
    }

    /// Codec and layout together, which is the pair that tells you whether the
    /// source fell back - "Dolby Digital 2.0" rather than "Dolby Digital 5.1".
    pub fn summary(&self) -> String {
        // With the television off the player reports "No Signal" and no
        // channels at all, and "No Signal 0.0" reads worse than "No Signal".
        let silent = self.num_ground_channels == 0
            && self.num_lfe_channels == 0
            && self.num_height_channels == 0;
        match self.stream_description.as_deref() {
            Some(codec) if !codec.is_empty() && silent => codec.to_owned(),
            Some(codec) if !codec.is_empty() => format!("{codec} {}", self.channels()),
            _ if silent => String::new(),
            _ => self.channels(),
        }
    }

    /// Whether more than plain stereo is arriving.
    pub fn is_surround(&self) -> bool {
        self.num_ground_channels > 2 || self.num_lfe_channels > 0 || self.num_height_channels > 0
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct QueueItem {
    pub track: Option<Track>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Track {
    pub id: Option<MusicObjectId>,
    pub name: Option<String>,
    pub artist: Option<Named>,
    pub album: Option<Named>,
    /// The show an episode belongs to. A podcast episode carries this and
    /// neither `artist` nor `album`, so reading only those two leaves every
    /// episode with a bare title - seen on a YouTube Music podcast playing to
    /// a real room, where the show name was sitting here unread.
    pub podcast: Option<Named>,
    /// Served by the player itself on port 1400 - usable as MPRIS `mpris:artUrl`.
    pub image_url: Option<String>,
    pub duration_millis: Option<u64>,
    /// The explicit-content flag, which every controller shows as a badge on
    /// the row. The player also sends `tags: ["TAG_EXPLICIT"]` beside it; this
    /// is the boolean form and the one worth reading.
    pub explicit: Option<bool>,
}

impl Track {
    /// What this track belongs to: its album, or for a podcast episode the show.
    ///
    /// One accessor rather than three sites reading `album` directly, because
    /// the fallback has to be the same everywhere - `now`, its JSON and the
    /// MPRIS metadata the desktop reads - or a podcast is named in one place
    /// and blank in the next.
    pub fn collection(&self) -> Option<&str> {
        self.album
            .as_ref()
            .and_then(|v| v.name.as_deref())
            .or_else(|| self.podcast.as_ref().and_then(|v| v.name.as_deref()))
    }

    /// The artist's name.
    pub fn artist_name(&self) -> Option<&str> {
        self.artist.as_ref()?.name.as_deref()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Named {
    pub name: Option<String>,
}

/// A `zones:1` event: the household's bonded setups - stereo pairs and home
/// theatre - each with its members. It arrives in two kinds, one carrying each
/// member's `state` and one its `settings`; a member's other half is absent.
#[derive(Debug, Clone, Deserialize)]
pub struct Zones {
    #[serde(default)]
    pub zones: Vec<Zone>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Zone {
    pub name: String,
    #[serde(default)]
    pub members: Vec<ZoneMember>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ZoneMember {
    /// The player's `RINCON_…` id, the topology's uuid.
    pub id: String,
    #[serde(default)]
    pub channel_map: Vec<String>,
    pub state: Option<ZoneMemberState>,
    pub settings: Option<ZoneMemberSettings>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ZoneMemberState {
    pub disconnected: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ZoneMemberSettings {
    #[serde(rename = "gainTrimDB")]
    pub gain_trim_db: Option<f64>,
}

/// What `zones:1` says about one bonded player, both halves merged.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Bond {
    pub zone: String,
    pub channels: Vec<String>,
    pub disconnected: Option<bool>,
    pub gain_trim_db: Option<f64>,
}

impl Bond {
    /// Fold one event's members into the bonds already read, by player id.
    pub fn merge(bonds: &mut std::collections::BTreeMap<String, Bond>, event: Zones) {
        for zone in event.zones {
            for member in zone.members {
                let bond = bonds.entry(member.id).or_default();
                bond.zone.clone_from(&zone.name);
                if !member.channel_map.is_empty() {
                    bond.channels = member.channel_map;
                }
                if let Some(state) = member.state {
                    bond.disconnected = Some(state.disconnected);
                }
                if let Some(settings) = member.settings {
                    bond.gain_trim_db = settings.gain_trim_db.or(bond.gain_trim_db);
                }
            }
        }
    }
}

/// `history:1 getHistory`: what the household has played lately, newest first -
/// the Sonos app's "Recently played". Household-scoped, and forty items here.
#[derive(Debug, Clone, Deserialize)]
pub struct History {
    #[serde(default)]
    pub resources: Vec<HistoryItem>,
}

/// One thing played: an album, a playlist, a station or a program, rarely a
/// track. Named by the triple `playback:1 loadContent` takes back, so an item
/// can be played again without knowing anything about its service.
#[derive(Debug, Clone, Deserialize)]
pub struct HistoryItem {
    pub name: String,
    /// `album`, `playlist`, `stream`, `program`, `container`, `track`.
    #[serde(rename = "type")]
    pub kind: String,
    pub id: ContentId,
    #[serde(default)]
    pub images: Vec<ImageUrl>,
}

impl HistoryItem {
    pub fn art_url(&self) -> Option<&str> {
        self.images.first().map(|i| i.url.as_str())
    }
}

/// A `universalMusicObjectId`: which service, which of the household's accounts
/// on it (`sn_<serial>`), and the service's own id. The account is the one the
/// item was played *from*, which can be one the household no longer holds.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentId {
    pub service_id: Option<String>,
    pub account_id: Option<String>,
    pub object_id: String,
}

impl ContentId {
    /// The account serial from `sn_3`, as a number - what the store files an
    /// account's household serial as. Mirrors [`MusicObjectId::account_serial`].
    pub fn serial(&self) -> Option<u32> {
        self.account_id
            .as_deref()?
            .strip_prefix("sn_")?
            .parse()
            .ok()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ImageUrl {
    pub url: String,
}

/// `groups:1 modifyGroupMembers`, which answers with the group as it ended up.
#[derive(Debug, Clone, Deserialize)]
pub struct GroupInfo {
    pub group: Group,
}

/// `favorites:1 getFavorites`.
#[derive(Debug, Clone, Deserialize)]
pub struct FavoritesList {
    pub items: Vec<Favorite>,
}

/// One saved favorite. Only `id` and `name` are dependable: of the 70 on the
/// household this was built against, 26 carry no service at all, and the
/// resource - and so the kind - is missing from some too.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Favorite {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub image_url: Option<String>,
    pub service: Option<Named>,
    pub resource: Option<Resource>,
}

impl Favorite {
    /// The service it plays from, when it names one.
    pub fn service(&self) -> Option<&str> {
        self.service.as_ref()?.name.as_deref()
    }

    /// `STREAM`, `PLAYLIST`, `ALBUM`, `TRACK`, `PROGRAM` - when given.
    pub fn kind(&self) -> Option<&str> {
        self.resource.as_ref()?.kind.as_deref()
    }

    /// The service's own id for what this plays, e.g. Saavn's
    /// `1004206cALBUM:79488223` - with the container prefix the player wrote
    /// on it; see `bookmarks::without_container_prefix`.
    pub fn object(&self) -> Option<&MusicObjectId> {
        self.resource.as_ref()?.id.as_ref()
    }

    /// Which section of the Sonos app's favorites this falls under: its
    /// Playlists, Songs, Albums and Stations, as one word each. `other` for a
    /// kind the app was not seen to section, or none.
    pub fn category(&self) -> &'static str {
        match self.kind().map(str::to_ascii_uppercase).as_deref() {
            Some("PLAYLIST") => "playlist",
            Some("TRACK") => "song",
            Some("ALBUM") => "album",
            Some("PROGRAM" | "STREAM" | "STATION") => "station",
            _ => "other",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Resource {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub id: Option<MusicObjectId>,
}

/// `groupVolume:1` / `playerVolume:1` `getVolume`, and their events.
#[derive(Debug, Clone, Deserialize)]
pub struct Volume {
    pub volume: u8,
    pub muted: bool,
    /// Line-level output with no volume control, e.g. a Port feeding an amp.
    #[serde(default)]
    pub fixed: bool,
}

/// The soundbar half of `settings:1 getPlayerSettings`.
///
/// Only the two fields x2rock reports are kept - night mode and dialog
/// enhancement - which are the home-theatre settings the Control API exposes on
/// the read side (writing them stays on UPnP; see the EQ section of
/// docs/architecture.md). The block is present on every player, but its values
/// are inert on anything that is not a soundbar, so callers read it only for a
/// soundbar.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeTheaterOptions {
    #[serde(default)]
    pub night_mode: bool,
    #[serde(default)]
    pub enhance_dialog: bool,
    #[serde(default)]
    pub enhance_dialog_level: i32,
}

/// A `homeTheater:1` event body, where **every field is `Option` because absent
/// means unchanged, not off**.
///
/// [`HomeTheaterOptions`] cannot be used here. Its bools are `#[serde(default)]`,
/// which is right for `getOptions` and `getPlayerSettings` - a reply always
/// carries the whole block - and wrong for an event: subscribing to
/// `homeTheater:1` delivers a confirmation carrying no options at all, which
/// through those defaults reads as "night off, dialog off" and overwrote a
/// freshly-seeded Beam with the opposite of its real settings. The same trap
/// [`PlaybackActions`] documents, in the same shape, one namespace over.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeTheaterUpdate {
    pub night_mode: Option<bool>,
    pub enhance_dialog: Option<bool>,
}

impl From<&HomeTheaterOptions> for HomeTheaterUpdate {
    /// A full read is an update that names both fields.
    fn from(options: &HomeTheaterOptions) -> Self {
        Self {
            night_mode: Some(options.night_mode),
            enhance_dialog: Some(options.enhance_dialog),
        }
    }
}

/// `settings:1 getPlayerSettings` - player-scoped, and answered without an
/// account, unlike `getSettings`, which wants a `userId`. Only the home-theatre
/// block and the volume limit are deserialized; the object carries more (room name, volume mode,
/// spatial audio) that x2rock does not report - see docs/architecture.md on why
/// spatial audio and volume mode are deliberately left out.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerSettings {
    pub home_theater: Option<HomeTheaterOptions>,
    /// The speaker's volume limit, 0.0-1.0: the Sonos app's Volume Limit.
    /// Absent reads as no limit.
    pub volume_scaling_factor: Option<f64>,
}

/// The household's Connection security switches, as a player applies them:
/// `effectiveSettings:1 getSettingsGroup {"groupName": "security"}`,
/// player-scoped and answered with no `userId` or `locationId` (verified on the
/// office One SL, 2026-09-28). Account > Privacy and Security > Connection
/// Security in the Sonos app; see docs/architecture.md for which switch is
/// which. The daemon acts on UPnP alone; all three are shown by `x2rock
/// security`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecuritySettings {
    pub attributes: SecurityAttributes,
    /// Moves on every change to the group, and matches the `timestamp` a
    /// `settingsChanged` event lists for `security`.
    #[serde(default)]
    pub timestamp: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SecurityAttributes {
    /// The UPnP switch. Off, every SOAP action on :1400 answers 403 - the
    /// queue, alarms, tone, the sleep timer and the TV input with it.
    #[serde(rename = "allowInsecureUPnP")]
    pub allow_insecure_upnp: bool,
    /// Authentication, inverted: `true` is the app's "Authentication: Off".
    /// On, a connection like this one is refused before it could read this.
    #[serde(rename = "allowUnauthenticatedControl", default)]
    pub allow_unauthenticated_control: Option<bool>,
    /// Guest Access: whether people on the network without a Sonos account
    /// may control the system from the app.
    #[serde(rename = "allowGuestAccess", default)]
    pub allow_guest_access: Option<bool>,
}

/// An `effectiveSettings:1` `settingsChanged` event: which settings groups
/// exist, each with the version it is at. No values - a group whose version
/// moved has to be read again. The first one arrives on subscribing.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsChanged {
    #[serde(default)]
    pub settings_group_metadata: Vec<SettingsGroupVersion>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SettingsGroupVersion {
    pub name: String,
    #[serde(default)]
    pub timestamp: String,
}

impl SettingsChanged {
    /// The version the `security` group is at, if the event lists it.
    pub fn security(&self) -> Option<&str> {
        self.settings_group_metadata
            .iter()
            .find(|g| g.name == "security")
            .map(|g| g.timestamp.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Sonos app's favorites sections, read off the resource's type, and
    /// the object id a favorite opens to.
    #[test]
    fn a_favorite_falls_in_the_app_s_section_for_its_kind() {
        let favorite = |kind: &str| -> Favorite {
            serde_json::from_value(serde_json::json!({
                "id": "9", "name": "Irumudi",
                "resource": {"type": kind, "id": {"objectId": "1004206cALBUM:79488223", "serviceId": "164"}}
            }))
            .unwrap()
        };
        assert_eq!(favorite("ALBUM").category(), "album");
        assert_eq!(favorite("PLAYLIST").category(), "playlist");
        assert_eq!(favorite("TRACK").category(), "song");
        assert_eq!(favorite("PROGRAM").category(), "station");
        assert_eq!(favorite("STREAM").category(), "station");
        assert_eq!(favorite("PODCAST").category(), "other");
        assert_eq!(
            favorite("ALBUM").object().map(|o| o.object_id.as_str()),
            Some("1004206cALBUM:79488223")
        );
    }

    /// Both shapes as the office One SL sent them, 2026-09-28.
    #[test]
    fn the_upnp_switch_and_its_version_are_read_off_the_security_group() {
        let read: SecuritySettings = serde_json::from_value(serde_json::json!({
            "attributes": {
                "allowGuestAccess": true,
                "allowInsecureUPnP": false,
                "allowUnauthenticatedControl": true,
                "authPin": ""
            },
            "eTag": "\"x\"",
            "schemaVersion": 9,
            "timestamp": "6"
        }))
        .unwrap();
        assert!(!read.attributes.allow_insecure_upnp);
        assert_eq!(read.timestamp, "6");

        let changed: SettingsChanged = serde_json::from_value(serde_json::json!({
            "_objectType": "settingsChanged",
            "settingsGroupMetadata": [
                {"_objectType": "settingsGroupMetadata", "name": "global", "timestamp": "1"},
                {"_objectType": "settingsGroupMetadata", "name": "security", "timestamp": "5"},
                {"_objectType": "settingsGroupMetadata", "name": "playerBasic", "timestamp": "5"}
            ]
        }))
        .unwrap();
        assert_eq!(changed.security(), Some("5"));
    }

    /// `zones:1` sends each member's state and its settings in separate events;
    /// the bond is both halves, and a half that is absent changes nothing.
    #[test]
    fn a_bond_is_both_zones_events_merged() {
        let state: Zones = serde_json::from_value(serde_json::json!({"zones": [{
        "name": "Living Room", "zoneId": "z",
        "members": [
            {"id": "RINCON_SUB", "channelMap": ["SW"], "state": {"disconnected": true}},
            {"id": "RINCON_BAR", "channelMap": ["LF", "RF"], "state": {"disconnected": false}}
        ]}]}))
        .unwrap();
        let settings: Zones = serde_json::from_value(serde_json::json!({"zones": [{
            "name": "Living Room", "zoneId": "z", "primaryId": "RINCON_BAR",
            "members": [{"id": "RINCON_SUB", "channelMap": ["SW"],
                         "settings": {"gainTrimDB": -3.5}}]}]}))
        .unwrap();
        let mut bonds = std::collections::BTreeMap::new();
        Bond::merge(&mut bonds, state);
        Bond::merge(&mut bonds, settings);
        assert_eq!(
            bonds["RINCON_SUB"],
            Bond {
                zone: "Living Room".into(),
                channels: vec!["SW".into()],
                disconnected: Some(true),
                gain_trim_db: Some(-3.5),
            }
        );
        assert_eq!(bonds["RINCON_BAR"].disconnected, Some(false));
        assert_eq!(
            bonds["RINCON_BAR"].gain_trim_db, None,
            "no settings sent for it"
        );
    }

    #[test]
    fn near_matches_catches_a_typo_and_ignores_the_unrelated() {
        let rooms = [
            "Bedroom",
            "Living Room",
            "Dining Room",
            "Guest TV",
            "Kitchen",
        ];
        // A one-letter typo finds its room.
        assert_eq!(near_matches("bedoom", &rooms), vec!["Bedroom"]);
        // A fragment finds its room by containment.
        assert_eq!(near_matches("kitch", &rooms), vec!["Kitchen"]);
        // Something unlike any room suggests nothing rather than a bad guess.
        assert!(near_matches("garage", &rooms).is_empty());
        // The list is capped, and ordered nearest-first.
        assert!(near_matches("room", &rooms).len() <= 3);
    }

    #[test]
    fn player_ip_comes_from_its_websocket_url() {
        let player = Player {
            id: "RINCON_1".into(),
            name: "Media Room".into(),
            websocket_url: "wss://192.168.77.94:1443/websocket/api".into(),
            capabilities: vec![],
        };
        assert_eq!(player.ip(), "192.168.77.94".parse().ok());
    }

    #[test]
    fn playback_state_prefix_is_stripped() {
        let status = PlaybackStatus {
            playback_state: Some("PLAYBACK_STATE_PLAYING".into()),
            position_millis: Some(0),
            queue_version: None,
            item_id: None,
            available_playback_actions: None,
            play_modes: None,
        };
        assert_eq!(status.state(), Some("PLAYING"));
    }

    /// A `playbackStatus` body without the state field. This used to fail the
    /// whole event with "missing field `playbackState`" and drop it; it must now
    /// parse, and say "unchanged" rather than a state of its own.
    #[test]
    fn a_partial_playback_body_parses_as_unchanged() {
        let status: PlaybackStatus = serde_json::from_str(
            r#"{"availablePlaybackActions":{"canSkip":true},"playModes":{"shuffle":true}}"#,
        )
        .expect("a body without playbackState still parses");
        assert_eq!(status.state(), None);
        assert_eq!(status.position_millis, None);
        // The rest of the body is still read, which is the point of not
        // dropping the event.
        assert!(status.actions().can_skip);
        assert!(status.modes().shuffle);
    }

    /// The two `playback:1` bodies captured on 2026-09-03/04 when a stream
    /// failed. They must not be read as statuses: every field of a
    /// `PlaybackStatus` is optional and none of them appears here, so one
    /// parses perfectly and says "nothing changed" while carrying the only
    /// notice that the music stopped.
    fn tidal_error() -> PlaybackError {
        playback_error(&serde_json::json!({
            "_objectType": "playbackError", "serviceName": "TIDAL"
        }))
        .unwrap()
    }

    fn loaded(container: &str) -> MetadataStatus {
        serde_json::from_value(serde_json::json!({ "container": { "name": container } })).unwrap()
    }

    #[test]
    fn an_error_stands_while_its_queue_fails_and_until_the_next_attempt() {
        let mut standing = StandingError::default();
        // As captured: each track buffers and fails, then the room gives up.
        standing.state("BUFFERING");
        standing.raised(tidal_error());
        standing.state("BUFFERING");
        assert!(standing.sentence().is_some());
        standing.raised(tidal_error());
        standing.state("IDLE");
        assert!(standing.sentence().is_some());
        // Something else picked: that is what the room is doing now.
        standing.state("BUFFERING");
        assert_eq!(standing.sentence(), None);
        // And a lone track's error, which comes after its idle.
        standing.state("IDLE");
        standing.raised(tidal_error());
        assert!(standing.sentence().is_some());
        standing.state("PLAYING");
        assert_eq!(standing.sentence(), None);
    }

    #[test]
    fn an_error_heard_over_music_is_not_blamed_when_the_music_ends() {
        let mut standing = StandingError::default();
        standing.state("PLAYING");
        standing.raised(tidal_error());
        standing.state("IDLE");
        assert_eq!(standing.sentence(), None);
    }

    #[test]
    fn an_error_outlives_the_rooms_own_fallback_and_nothing_else() {
        let failed = || {
            let mut standing = StandingError::default();
            standing.state("IDLE");
            standing.raised(tidal_error());
            standing.loaded(&loaded("old queue"));
            standing.loaded(&loaded("old queue"));
            assert!(standing.sentence().is_some());
            standing
        };
        let mut standing = failed();
        standing.loaded(&loaded("a station"));
        assert_eq!(standing.sentence(), None);

        let mut standing = failed();
        standing.loaded(&serde_json::from_value(serde_json::json!({})).unwrap());
        assert_eq!(standing.sentence(), None, "an emptied room");

        let mut standing = failed();
        let tv = serde_json::json!({ "container": { "htInputFormat": {} } });
        standing.loaded(&serde_json::from_value(tv).unwrap());
        assert_eq!(standing.sentence(), None, "the TV");
    }

    #[test]
    fn a_playback_error_is_told_apart_from_a_status() {
        let body: serde_json::Value = serde_json::from_str(
            r#"{"_objectType":"playbackError","errorCode":"ERROR_PLAYBACK_FAILED",
                "itemId":"VXiDuCccgtRrXdIc81isYseHrI4=","reason":"ERROR_CANT_REACH_SERVER",
                "serviceId":-1,"serviceName":"https:","trackName":"Apple Music Chill"}"#,
        )
        .unwrap();
        let error = playback_error(&body).expect("an error body reads as an error");
        // Reason before code: the specific half is the useful one.
        assert_eq!(
            error.to_string(),
            "ERROR_CANT_REACH_SERVER on \"Apple Music Chill\""
        );
        // It would otherwise have parsed, which is exactly the trap.
        let as_status: PlaybackStatus = serde_json::from_value(body).unwrap();
        assert_eq!(as_status.state(), None);
        assert_eq!(as_status.available_playback_actions, None);

        // The second one arrived seconds later with no itemId at all.
        let terse: serde_json::Value = serde_json::from_str(
            r#"{"_objectType":"playbackError","errorCode":"ERROR_PLAYBACK_FAILED",
                "reason":"ERROR_CANT_REACH_SERVER","serviceId":-1,"serviceName":"https:",
                "trackName":"Apple Music Chill"}"#,
        )
        .unwrap();
        assert!(playback_error(&terse).is_some());

        // And a real status is not mistaken for an error.
        let status: serde_json::Value = serde_json::from_str(
            r#"{"_objectType":"playbackStatus","playbackState":"PLAYBACK_STATE_PLAYING"}"#,
        )
        .unwrap();
        assert!(playback_error(&status).is_none());
        // Nor is a body that names no type - the partial statuses seen in the
        // wild carry no `_objectType` either.
        assert!(playback_error(&serde_json::json!({"positionMillis": 1})).is_none());
    }

    /// Both captured by x2rocktv off the office One SL, 2026-10-23: a lapsed
    /// Saavn queue's per-track error, then the player giving up on it.
    #[test]
    fn a_queue_the_player_gives_up_on_still_names_the_service() {
        let read = |s: &str| playback_error(&serde_json::from_str(s).unwrap()).unwrap();
        let track = read(
            r#"{"_objectType":"playbackError","errorCode":"ERROR_PLAYBACK_FAILED",
                "reason":"ERROR_LOST_CONNECTION","queueVersion":"252","serviceId":164,
                "serviceName":"Saavn","trackName":"God Mode"}"#,
        );
        let end = r#"{"_objectType":"playbackError",
                "errorCode":"ERROR_PLAYBACK_NO_PLAYABLE_CONTENT",
                "reason":"ERROR_NO_PLAYABLE_CONTENT","queueVersion":"252","serviceId":-1}"#;
        let said = "Couldn't play from Saavn: lost the connection";
        assert_eq!(track.sentence(), said);
        assert_eq!(read(end).or_standing(Some(track.clone())).sentence(), said);
        // Another queue's failure is its own, and so is one with none standing.
        let other = read(&end.replace("252", "253")).or_standing(Some(track));
        assert_eq!(
            other.sentence(),
            "Couldn't play this: found nothing it could play"
        );
        assert!(read(end).or_standing(None).service().is_none());
        // A direct stream's "service" is a URL scheme.
        let stream = read(
            r#"{"_objectType":"playbackError","reason":"ERROR_CANT_REACH_SERVER",
                "serviceName":"https:","trackName":"Chill"}"#,
        );
        assert_eq!(
            stream.sentence(),
            "Couldn't play \"Chill\": couldn't reach its server"
        );
    }

    #[test]
    fn an_error_with_no_track_still_says_why() {
        let error: PlaybackError =
            serde_json::from_str(r#"{"errorCode":"ERROR_PLAYBACK_FAILED"}"#).unwrap();
        // Falls back to the code when there is no reason, and says something
        // rather than nothing when there is neither.
        assert_eq!(error.to_string(), "ERROR_PLAYBACK_FAILED");
        let bare: PlaybackError = serde_json::from_str("{}").unwrap();
        assert_eq!(bare.to_string(), "no reason given");
    }

    #[test]
    fn repeat_one_wins_over_repeat() {
        let modes = |repeat, repeat_one| PlayModes {
            repeat,
            repeat_one,
            shuffle: false,
            crossfade: false,
        };
        assert_eq!(modes(false, false).repeat(), Repeat::Off);
        assert_eq!(modes(true, false).repeat(), Repeat::All);
        assert_eq!(modes(false, true).repeat(), Repeat::One);
        assert_eq!(modes(true, true).repeat(), Repeat::One);
        assert_eq!(Repeat::parse("all"), Some(Repeat::All));
        assert_eq!(Repeat::parse("queue"), None);

        let radio = PlaybackActions::default();
        assert!(radio.allows(Repeat::Off));
        assert!(!radio.allows(Repeat::All));
        assert!(!radio.allows(Repeat::One));
    }

    #[test]
    fn player_settings_reads_the_home_theatre_block() {
        // Trimmed from a real getPlayerSettings body, 2026-09-05: the nested
        // homeTheater block is the only part x2rock keeps, and its camelCase
        // fields must map through.
        let wire = r#"{"_objectType":"playerSettings","roomName":"Living Room",
            "volumeMode":"VARIABLE","enableSpatialAudio":true,
            "homeTheater":{"_objectType":"homeTheaterOptions","nightMode":true,
            "enhanceDialog":true,"enhanceDialogLevel":2,"enableTrueRoom":false}}"#;
        let settings: PlayerSettings = serde_json::from_str(wire).unwrap();
        let ht = settings.home_theater.expect("has a home theatre block");
        assert!(ht.night_mode);
        assert!(ht.enhance_dialog);
        assert_eq!(ht.enhance_dialog_level, 2);

        // A player that returns no block (or an unparseable one) is not an
        // error - it is a non-soundbar, and the caller reports nothing for it.
        let bare: PlayerSettings = serde_json::from_str(r#"{"roomName":"Kitchen"}"#).unwrap();
        assert!(bare.home_theater.is_none());
    }

    #[test]
    fn lfe_channel_survives_the_wire_name() {
        // Verbatim from a Beam on its TV input: the player spells LFE in caps,
        // which is not what camelCase would produce from `num_lfe_channels`.
        let wire = r#"{"numGroundChannels":5,"numLFEChannels":1,
            "numHeightChannels":0,"streamDescription":"Dolby Digital Surround"}"#;
        let format: HomeTheaterFormat = serde_json::from_str(wire).unwrap();
        assert_eq!(format.channels(), "5.1");
        assert_eq!(format.summary(), "Dolby Digital Surround 5.1");
        assert!(format.is_surround());
    }
}
