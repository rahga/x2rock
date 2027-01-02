//! Things worth playing again, remembered by id.
//!
//! Sonos favorites are the household's, saved from the Sonos app, and this
//! household has none. These are x2rock's own, saved from whatever is playing,
//! and they exist because **discovery and repetition are different problems**.
//! Searching a service like YouTube Music needs a credential x2rock cannot get;
//! *replaying* something it has already seen needs none at all, because the id
//! is enough and the player resolves the account it already holds.
//!
//! So: start it in the Sonos app once, `x2rock keep` it, and it is on the bar
//! from then on.
//!
//! Stored under `$XDG_STATE_HOME/x2rock/` with the player list and the service
//! catalogue. Regenerable in principle - everything here can be re-kept from the
//! app - but losing it would be a real annoyance, so it is written atomically.

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::hint::{self, Match};
use crate::sonos::http;
use crate::sonos::proto::MusicObjectId;
use crate::sonos::xml_escape;
use crate::store;

/// How many unpinned entries the history keeps. Pinned ones never count.
const RECENT_CAP: usize = 50;

/// The shape of the file. Unlike the service catalogue, a mismatch here is
/// **migrated rather than discarded**: a cache can be refetched in a second and
/// this is the only copy of something a person chose to save. `pinned` defaults
/// to true precisely because everything written before it existed got there by
/// someone running `keep`.
const SCHEMA: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Bookmarks {
    #[serde(default)]
    pub schema: u32,
    #[serde(default)]
    pub items: Vec<Bookmark>,
}

fn pinned_by_default() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bookmark {
    /// What to call it. The track or container name unless one was given.
    pub name: String,
    pub object_id: String,
    pub service_id: String,
    /// The account serial, as it appears in a playback URI's `sn=`.
    pub account: String,
    /// Purely for display: which service, what artist, what cover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art_url: Option<String>,
    /// `album`, `station`, `track`, ... as the player described it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Kept on purpose, rather than merely seen. Pinned entries are never
    /// evicted and are what `x2rock bookmarks` shows by default.
    #[serde(default = "pinned_by_default")]
    pub pinned: bool,
    /// Unix seconds, for ordering the history. Absent on anything saved before
    /// the daemon started noticing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played: Option<u64>,
}

impl Bookmark {
    /// Build one from an id the player reported, or explain what was missing.
    ///
    /// A container with `objectId: "-1"` is the player saying it has nothing to
    /// name - a radio stream's notional "album" - and keeping that would store a
    /// bookmark that could never be played.
    pub fn from_id(name: &str, id: &MusicObjectId) -> Result<Self> {
        if !id.is_real() {
            bail!("what is playing has no id to remember - a live stream, most likely");
        }
        let service_id = id
            .service_id
            .clone()
            .ok_or_else(|| anyhow!("{name:?} names no service, so it could not be played back"))?;
        let account = id
            .account_serial()
            .ok_or_else(|| {
                anyhow!("{name:?} names no account, so the player could not resolve it")
            })?
            .to_string();
        Ok(Self {
            name: name.to_string(),
            object_id: id.object_id.clone(),
            service_id,
            account,
            service_name: None,
            artist: None,
            art_url: None,
            kind: None,
            pinned: false,
            last_played: None,
        })
    }

    /// The URI a player is handed to play this.
    ///
    /// `flags=65544` is what the player puts in the URIs it builds for YouTube
    /// Music, carried across verbatim rather than reasoned about because nothing
    /// here knows what the bits mean. It is *not* universal - the player uses
    /// `flags=8232` for Mixcloud - but both values were enqueued and played
    /// successfully for Mixcloud, so the field is not load-bearing for these two
    /// services and is left alone rather than guessed at per service.
    pub fn uri(&self) -> String {
        service_uri(&self.object_id, &self.service_id, Some(&self.account))
    }

    /// The DIDL-Lite that must travel with the URI.
    ///
    /// Synthesized rather than copied: a service item in the queue carries no
    /// `r:resMD` to reuse. The `cdudn` is the load-bearing part - it names the
    /// account the player resolves the content with, and without it the player
    /// accepts the item and then has nothing to show, for the whole queue rather
    /// than just the new row.
    pub fn didl(&self, cdudn: &str) -> String {
        item_didl(
            &prefixed_id(TRACK_PREFIX, &self.object_id),
            "-1",
            &self.name,
            self.artist.as_deref(),
            TRACK_CLASS,
            cdudn,
        )
    }
}

/// The DIDL-Lite envelope every item here travels in: the namespaces, one
/// `<item>` with `id` and `parentID`, its title, creator if any, and class,
/// and the cdudn that tells the player whose item it is. Everything is passed
/// unescaped; `item_id` is already [`prefixed_id`]'s percent-encoded form.
fn item_didl(
    item_id: &str,
    parent: &str,
    title: &str,
    creator: Option<&str>,
    class: &str,
    cdudn: &str,
) -> String {
    let creator = creator
        .map(|a| format!("<dc:creator>{}</dc:creator>", xml_escape(a)))
        .unwrap_or_default();
    format!(
        concat!(
            r#"<DIDL-Lite xmlns:dc="http://purl.org/dc/elements/1.1/" "#,
            r#"xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" "#,
            r#"xmlns:r="urn:schemas-rinconnetworks-com:metadata-1-0/" "#,
            r#"xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/">"#,
            r#"<item id="{id}" parentID="{parent}" restricted="true">"#,
            "<dc:title>{title}</dc:title>{creator}<upnp:class>{class}</upnp:class>",
            r#"<desc id="cdudn" nameSpace="urn:schemas-rinconnetworks-com:metadata-1-0/">"#,
            "{cdudn}</desc></item></DIDL-Lite>"
        ),
        id = xml_escape(item_id),
        parent = parent,
        title = xml_escape(title),
        creator = creator,
        class = class,
        cdudn = xml_escape(cdudn),
    )
}

/// The item-id prefix the player writes on a track.
const TRACK_PREFIX: &str = "00032020";

/// The item-id prefix the player writes on a container, in its URI and its
/// DIDL alike. See [`container_uri`].
const CONTAINER_PREFIX: &str = "1004206c";

/// The item-id prefix the Sonos app writes on a radio program. See [`radio_didl`].
const RADIO_PREFIX: &str = "000c0000";

/// The DIDL class of a queue row.
const TRACK_CLASS: &str = "object.item.audioItem.musicTrack";

/// An object id percent-encoded, lowercase hex, as the player does, behind one
/// of the prefixes above.
///
/// **This is what UPnP 800 was.** The id sits between the scheme and the `?`, so
/// anything meaning something to a URI parser has to be escaped - and a colon is
/// exactly that. Every id this was ever tested against came from YouTube Music,
/// whose ids are alphanumeric with `_` and `-`, so the encoding was a no-op and
/// its absence invisible. Mixcloud names its shows `cloudcast:2191051074`, and
/// `AddURIToQueue` refused every such URI with UPnP 800 until the colon was
/// escaped. Verified by isolating it: with the colon encoded, both `flags`
/// values are accepted and play; with it raw, both are refused.
///
/// The escape set is RFC 3986's unreserved characters ([`http::urlencode`]),
/// which is stricter than strictly required and cannot break an id that needed
/// no escaping.
fn prefixed_id(prefix: &str, object_id: &str) -> String {
    format!("{prefix}{}", http::urlencode(object_id))
}

/// A playback URI: `<scheme>:<id>?sid=<service>&flags=<flags>`, then the
/// account's `&sn=` if one is named. `id` is [`prefixed_id`]'s encoded form.
fn playback_uri(
    scheme: &str,
    id: &str,
    service_id: &str,
    flags: u32,
    account: Option<&str>,
) -> String {
    format!(
        "{scheme}:{id}?sid={service_id}&flags={flags}{}",
        sn_param(account)
    )
}

/// `&sn=<serial>` for a playback URI, or nothing: an empty account names none.
fn sn_param(account: Option<&str>) -> String {
    account
        .filter(|a| !a.is_empty())
        .map(|a| format!("&sn={a}"))
        .unwrap_or_default()
}

/// Spotify's own service id in the catalogue, per `services.json`.
const SPOTIFY_SERVICE_ID: &str = "12";

/// The URI scheme a service's own object ids need to be wrapped in.
///
/// `x-sonosapi-hls-static` is what the player writes for a service it reaches
/// over an HLS-backed stream - verified against YouTube Music and Mixcloud,
/// which both enqueue and play under it regardless of their own native
/// `flags` value (see [`Bookmark::uri`]'s doc). It is **not universal**:
/// Spotify's own queue items, read directly off a track the official Sonos
/// app enqueued, carry `x-sonos-spotify` instead. Enqueuing a Spotify id under
/// the generic scheme is accepted - `AddURIToQueue` succeeds, the row shows
/// correct metadata - but is never actually playable: `Seek` answers UPnP 711
/// against a queue that visibly holds the item. See "Enqueue URIs follow the
/// player's own scheme" in docs/architecture.md.
fn native_scheme(service_id: &str) -> &'static str {
    match service_id {
        SPOTIFY_SERVICE_ID => "x-sonos-spotify",
        _ => "x-sonosapi-hls-static",
    }
}

/// Whether a container of this kind holds *tracks*, and so can go in a queue.
///
/// An `album` and a `playlist` are lists of tracks, which is exactly what a
/// queue takes. An `artist` is a list of sub-containers - albums, playlists,
/// programs - so there is nothing to enqueue, and a player says so with UPnP
/// error 804 rather than a polite refusal. Verified against Deezer 2026-09-18:
/// an album added 51 rows, a playlist added its own, an artist was refused.
///
/// The conservative default is `false`: an unknown kind is not offered, because
/// the cost of guessing wrong is an error where there was a working row.
pub fn container_holds_tracks(item_type: &str) -> bool {
    matches!(
        item_type.to_ascii_lowercase().as_str(),
        "album" | "playlist" | "tracklist" | "artisttracklist" | "audiobook"
    )
}

/// Whether this kind is a container that holds *other containers*, so a queue
/// can do nothing with it.
///
/// Named separately from [`container_holds_tracks`] rather than inverting it,
/// because the two are not complements: a kind nobody recognises is neither, and
/// belongs to the player to refuse rather than to this to guess about.
pub fn container_of_containers(item_type: &str) -> bool {
    matches!(
        item_type.to_ascii_lowercase().as_str(),
        "artist" | "albumlist" | "genre" | "collection" | "container"
    )
}

/// The DIDL `upnp:class` a container of this kind is announced as.
fn container_class(item_type: &str) -> &'static str {
    match item_type.to_ascii_lowercase().as_str() {
        "album" => "object.container.album.musicAlbum",
        "playlist" => "object.container.playlistContainer",
        "audiobook" => "object.container.playlistContainer",
        _ => "object.container",
    }
}

/// The enqueue URI for a *container* - a different scheme from a track's.
///
/// A track is fetched (`x-sonos-http:<id>.flac`); a container is expanded by the
/// player, which walks it and adds each track. The prefix on the object id is
/// Sonos's own convention for a container id. `1004206c` and `0004206c` were
/// both accepted, and the query string turned out to be optional entirely - the
/// player resolves the service from the cdudn in the DIDL - but both are sent,
/// because that is what the player writes for itself.
pub fn container_uri(object_id: &str, service_id: &str, account: Option<&str>) -> String {
    playback_uri(
        "x-rincon-cpcontainer",
        &prefixed_id(CONTAINER_PREFIX, object_id),
        service_id,
        8300,
        account,
    )
}

/// A container id with the prefix the player writes on it taken back off:
/// `1004206cALBUM:79488223` is Saavn's `ALBUM:79488223`. The player keeps the
/// prefix in what it stores - a favorite's `resource.id.objectId` carries it -
/// and the service does not know the prefixed form (Saavn: "Item not found").
///
/// `None` when the id does not start with eight hex digits, the first `0` or
/// `1`. Not proof of a prefix on its own - an all-digit id such as Apple
/// Music's `1440857781` passes - so it is applied to ids the player wrote, or
/// tried after the service refused the id whole, never to every id.
pub fn without_container_prefix(id: &str) -> Option<&str> {
    let (prefix, rest) = id.split_at_checked(8)?;
    let hex = prefix
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    (hex && matches!(prefix.as_bytes()[0], b'0' | b'1') && !rest.is_empty()).then_some(rest)
}

/// The DIDL for a container being enqueued.
///
/// Its `id` carries the same prefix the URI does, and the class says which kind
/// of container it is; the cdudn is what tells the player whose it is.
pub fn container_didl(object_id: &str, title: &str, item_type: &str, cdudn: &str) -> String {
    item_didl(
        &prefixed_id(CONTAINER_PREFIX, object_id),
        "0",
        title,
        None,
        container_class(item_type),
        cdudn,
    )
}

/// The playback URI for a service item, for callers that have no [`Bookmark`].
///
/// `account` is the `sn=` serial. It is **optional because a service with one
/// account does not need it**: the player falls back to its default account
/// when `sn=` is absent or names one it does not hold, which is why Mixcloud
/// played with the real serial, a wrong one and none at all. With two accounts
/// it is what picks between them, and it has to agree with the cdudn's
/// selector - see `content::Naming`, which measured it.
///
/// `flags=65544` is carried into every scheme, [`native_scheme`] included,
/// rather than varied per service - not just assumed to travel, but
/// independently verified for Spotify specifically, whose own officially-built
/// URIs carry `flags=8232` instead (see the scheme's own doc comment): several
/// different `spotify:track:…` ids played correctly this way, across three
/// rooms, in the same session the scheme itself was fixed in. Not proof for
/// every future service this constant might reach, only that it is not a
/// coincidence limited to the two it was first checked against.
pub fn service_uri(object_id: &str, service_id: &str, account: Option<&str>) -> String {
    playback_uri(
        native_scheme(service_id),
        &prefixed_id("", object_id),
        service_id,
        65544,
        account,
    )
}

/// Whether a queued row's URI plays this object id. The player writes the id
/// after its own scheme, percent-encoded or not, and may add an extension:
/// `x-sonos-http:tr-flac%3a63480986.flac?sid=2&…` (Deezer, office, 2026-12-29).
pub fn uri_is_of(uri: &str, object_id: &str) -> bool {
    let path = uri.split('?').next().unwrap_or_default();
    let Some((_, path)) = path.split_once(':') else {
        return false;
    };
    let encoded = http::urlencode(object_id);
    path.strip_prefix(object_id)
        .or_else(|| {
            // The hex's case is the player's choice.
            let head = path.get(..encoded.len())?;
            head.eq_ignore_ascii_case(&encoded)
                .then(|| &path[encoded.len()..])
        })
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
}

/// A service's radio program as the Sonos app plays it: not a queue row but
/// the transport's own source, under `x-sonosapi-radio` with `flags=0`.
///
/// Read off Radio Paradise as the app started it (office, 2026-09-30):
/// `x-sonosapi-radio:channel%3a5%3a4%3aresume?sid=308&flags=0&sn=20`. Its
/// channels are `program`s that `AddURIToQueue` refuses with 800 and that it
/// has no `getMediaURI` to stream, so this is the only way they play.
pub fn radio_uri(object_id: &str, service_id: &str, account: Option<&str>) -> String {
    playback_uri(
        "x-sonosapi-radio",
        &prefixed_id("", object_id),
        service_id,
        0,
        account,
    )
}

/// The DIDL that travels with a [`radio_uri`]: the app's own shape, a
/// broadcast (`audioBroadcast`) under the `000c0000` item prefix, rather than
/// the `musicTrack` a queue row is.
pub fn radio_didl(object_id: &str, title: &str, cdudn: &str) -> String {
    item_didl(
        &prefixed_id(RADIO_PREFIX, object_id),
        "-1",
        title,
        None,
        "object.item.audioItem.audioBroadcast",
        cdudn,
    )
}

/// The DIDL for a service item with no [`Bookmark`] behind it.
///
/// Built from the same pieces [`Bookmark::didl`] uses, because a search hit and
/// a kept item are the same thing to a player.
pub fn service_didl(object_id: &str, title: &str, cdudn: &str) -> String {
    item_didl(
        &prefixed_id(TRACK_PREFIX, object_id),
        "-1",
        title,
        None,
        TRACK_CLASS,
        cdudn,
    )
}

pub fn path() -> Result<PathBuf> {
    store::path("bookmarks.json")
}

impl Bookmarks {
    /// Load, treating a missing file as empty.
    ///
    /// A *corrupt* file is an error here, unlike the service catalogue: that can
    /// be refetched in a second, and this is the only copy of something a person
    /// deliberately saved. Better to say so than to silently start over.
    pub fn load() -> Result<Self> {
        Self::load_from(&path()?)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        store::load_json(path)
    }

    /// Change the file: load it, apply `change`, write back whatever changed.
    /// The one way to write it, so every writer takes the lock.
    ///
    /// The daemon notes each track as it plays and the CLI keeps, forgets and
    /// renames, and they run at the same time. Each used to load, change and
    /// save on its own, so of two changes moments apart only the second
    /// survived - a `keep` landing as the daemon noted the same track was
    /// exactly the one to go missing. The lock spans the read to the rename
    /// and is held for microseconds; the write is skipped when `change`
    /// changed nothing, which for the daemon is most events.
    pub fn update<T>(change: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        Self::update_at(&path()?, change)
    }

    /// Change the file at `path`: load it, apply `change`, write back whatever changed.
    pub fn update_at<T>(path: &Path, change: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let _lock = store::Lock::exclusive(path)?;
        let mut list = Self::load_from(path)?;
        let before = list.serialized()?;
        let outcome = change(&mut list)?;
        let after = list.serialized()?;
        if after != before {
            store::write_atomically(path, &after, store::PLAIN)?;
        }
        Ok(outcome)
    }

    /// The file's text: sorted by id so two saves of the same set are the same
    /// bytes, which is also what lets `update` see that nothing changed.
    fn serialized(&self) -> Result<String> {
        let mut copy = Self {
            schema: SCHEMA,
            items: self.items.clone(),
        };
        copy.items.sort_by(|a, b| a.object_id.cmp(&b.object_id));
        Ok(serde_json::to_string_pretty(&copy)?)
    }

    /// Pin something, adding it if it is not already known.
    ///
    /// Keeping what the daemon already noticed is the common case: it promotes
    /// that entry rather than adding a second one, and takes the new name if a
    /// better one was given. Returns whether it was already there.
    pub fn keep(&mut self, mut bookmark: Bookmark) -> bool {
        bookmark.pinned = true;
        match self
            .items
            .iter()
            .position(|b| b.object_id == bookmark.object_id)
        {
            Some(i) => {
                // Fill in from what is already stored rather than overwriting
                // with blanks. Keeping the container of a track already kept
                // arrives with no artist, and losing the one already recorded
                // would be a silent downgrade of something the person saved.
                let old = &self.items[i];
                bookmark.last_played = bookmark.last_played.or(old.last_played);
                bookmark.artist = bookmark.artist.or_else(|| old.artist.clone());
                bookmark.art_url = bookmark.art_url.or_else(|| old.art_url.clone());
                bookmark.service_name = bookmark.service_name.or_else(|| old.service_name.clone());
                bookmark.kind = bookmark.kind.or_else(|| old.kind.clone());
                self.items[i] = bookmark;
                true
            }
            None => {
                self.items.push(bookmark);
                false
            }
        }
    }

    /// Record that something played, without pinning it.
    ///
    /// What the daemon calls. Returns whether anything changed, so the common
    /// case - the same track still playing - costs no write at all.
    pub fn note(&mut self, mut bookmark: Bookmark, now: u64) -> bool {
        bookmark.last_played = Some(now);
        if let Some(i) = self
            .items
            .iter()
            .position(|b| b.object_id == bookmark.object_id)
        {
            if self.items[i].last_played == Some(now) {
                return false;
            }
            // A pinned entry keeps its name and its pin; only the timestamp
            // moves. Someone named this deliberately and the daemon must not
            // rename it back.
            self.items[i].last_played = Some(now);
            return true;
        }
        bookmark.pinned = false;
        self.items.push(bookmark);

        // Evict the oldest unpinned beyond the cap. Anything with no timestamp
        // predates the history and is treated as oldest. Everything older than
        // the cutoff goes; of those stamped exactly at it, the earliest in the
        // list go first, until the cap is met.
        let played = |b: &Bookmark| b.last_played.unwrap_or(0);
        let mut stamps: Vec<u64> = self
            .items
            .iter()
            .filter(|b| !b.pinned)
            .map(played)
            .collect();
        if stamps.len() > RECENT_CAP {
            let excess = stamps.len() - RECENT_CAP;
            stamps.sort_unstable();
            let cutoff = stamps[excess - 1];
            let mut at_cutoff = excess - stamps.iter().filter(|&&t| t < cutoff).count();
            self.items.retain(|b| {
                let t = played(b);
                if b.pinned || t > cutoff {
                    true
                } else if t < cutoff {
                    false
                } else if at_cutoff > 0 {
                    at_cutoff -= 1;
                    false
                } else {
                    true
                }
            });
        }
        true
    }

    /// Newest first, pinned entries always present.
    pub fn listed(&self, include_recent: bool) -> Vec<&Bookmark> {
        let mut out: Vec<&Bookmark> = self
            .items
            .iter()
            .filter(|b| include_recent || b.pinned)
            .collect();
        out.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then(b.last_played.cmp(&a.last_played))
        });
        out
    }

    /// Where one lives: exact match on the name, then unique substring.
    ///
    /// Substring rather than prefix, unlike services: these are titles, and
    /// remembering the middle of one is as likely as remembering its start.
    ///
    /// An index rather than a reference so that `forget` can reuse exactly the
    /// resolution `find` offers. Two spellings of "which one did you mean" that
    /// could drift apart is precisely the bug this avoids - the answer to
    /// "which will play?" and "which will be removed?" must be the same answer.
    fn position(&self, query: &str) -> Result<usize> {
        let candidates = self.items.iter().enumerate();
        match hint::pick_unique(
            candidates,
            |(_, b)| b.name.as_str(),
            query,
            |n, q| n.contains(q),
        ) {
            Match::One((i, _)) => Ok(i),
            Match::None => bail!("nothing kept matches {query:?}. `x2rock bookmarks` lists them."),
            Match::Several(several) => {
                let names: Vec<_> = several.iter().map(|(_, b)| b.name.as_str()).collect();
                bail!("{query:?} matches {}: {}", several.len(), names.join(", "))
            }
        }
    }

    /// Find one by name.
    pub fn find(&self, query: &str) -> Result<&Bookmark> {
        Ok(&self.items[self.position(query)?])
    }

    /// Drop one by name, returning what was removed so the caller can name it.
    ///
    /// Searches the history as well as what was pinned, because the entry most
    /// likely to want removing is one nobody chose to save: the daemon records
    /// whatever plays, including what someone else played, and until now the
    /// only way to take something back out was to hand-edit the file.
    ///
    /// No confirmation. A bookmark is a pointer, not the content - removing one
    /// costs a `keep` to recreate while it is playing, which is a different
    /// order of loss from `queue clear`, and that one asks.
    pub fn forget(&mut self, query: &str) -> Result<Bookmark> {
        let i = self.position(query)?;
        Ok(self.items.remove(i))
    }

    /// Pin an unpinned bookmark (e.g. from daemon history), keeping it permanently.
    ///
    /// Returns the bookmark and whether it was already pinned.
    pub fn pin(&mut self, query: &str) -> Result<(Bookmark, bool)> {
        let i = self.position(query)?;
        let was_pinned = self.items[i].pinned;
        self.items[i].pinned = true;
        Ok((self.items[i].clone(), was_pinned))
    }

    /// Rename a bookmark by name query.
    ///
    /// The query matches either pinned or history items.
    pub fn rename(&mut self, query: &str, new_name: &str) -> Result<(String, String)> {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            bail!("new bookmark name cannot be empty");
        }
        let i = self.position(query)?;
        let old = self.items[i].name.clone();
        self.items[i].name = trimmed.to_string();
        Ok((old, trimmed.to_string()))
    }

    /// Prune unpinned history entries, keeping all deliberately pinned bookmarks.
    ///
    /// Returns `(pruned_count, remaining_kept_count)`.
    pub fn prune(&mut self) -> (usize, usize) {
        let before = self.items.len();
        self.items.retain(|b| b.pinned);
        let pruned = before - self.items.len();
        let kept = self.items.len();
        (pruned, kept)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_container_prefix_comes_off_what_the_player_wrote() {
        assert_eq!(
            without_container_prefix("1004206cALBUM:79488223"),
            Some("ALBUM:79488223")
        );
        assert_eq!(
            without_container_prefix("1006706cplaylist:109815423"),
            Some("playlist:109815423")
        );
        assert_eq!(without_container_prefix("TRACK_NEW:_Op_JFcG"), None);
        assert_eq!(without_container_prefix("tr-flac:2386586085"), None);
        assert_eq!(
            without_container_prefix("1004206c"),
            None,
            "nothing after it"
        );
    }

    #[test]
    fn only_a_container_of_tracks_can_be_queued() {
        // Verified against Deezer 2026-09-18: an album expanded into 51 rows and
        // a playlist into its own, while an artist was refused with UPnP 804 -
        // an artist holds albums and playlists, so there is nothing to enqueue.
        assert!(container_holds_tracks("album"));
        assert!(
            container_holds_tracks("Playlist"),
            "services disagree on case"
        );
        assert!(container_holds_tracks("trackList"));
        assert!(!container_holds_tracks("artist"));
        assert!(!container_holds_tracks("genre"));
        // The default is no: an unknown kind is not offered, because guessing
        // wrong turns a working row into an error.
        assert!(!container_holds_tracks("somethingNew"));
    }

    #[test]
    fn a_container_is_enqueued_by_a_different_scheme_from_a_track() {
        let track = service_uri("tr-flac:1", "2", Some("10"));
        let album = container_uri("album-69804312", "2", Some("10"));
        assert!(track.starts_with("x-sonosapi-hls-static:"), "{track}");
        assert!(
            album.starts_with("x-rincon-cpcontainer:1004206calbum-69804312?"),
            "{album}"
        );
        assert!(album.contains("sid=2") && album.contains("sn=10"));
        // The serial stays optional, as it is for a track.
        assert!(!container_uri("album-1", "2", None).contains("sn="));
    }

    #[test]
    fn a_container_announces_which_kind_it_is() {
        let didl = container_didl(
            "album-1",
            "ASTROWORLD",
            "album",
            "SA_RINCON519_X_#Svc519-0-Token",
        );
        assert!(didl.contains("object.container.album.musicAlbum"), "{didl}");
        assert!(
            didl.contains(r#"id="1004206calbum-1""#),
            "id carries the prefix"
        );
        assert!(
            didl.contains("SA_RINCON519_X_#Svc519-0-Token"),
            "cdudn names the account"
        );
        let pl = container_didl("p-1", "Mix", "playlist", "cd");
        assert!(pl.contains("object.container.playlistContainer"), "{pl}");
        // An unknown kind still announces itself as *a* container rather than
        // claiming to be an album.
        let other = container_didl("x-1", "Thing", "wat", "cd");
        assert!(
            other.contains("<upnp:class>object.container</upnp:class>"),
            "{other}"
        );
    }

    fn bm(name: &str, object: &str) -> Bookmark {
        Bookmark::from_id(name, &id(object, Some("284"), Some("sn_3"))).unwrap()
    }

    fn id(object: &str, service: Option<&str>, account: Option<&str>) -> MusicObjectId {
        MusicObjectId {
            object_id: object.into(),
            service_id: service.map(str::to_string),
            account_id: account.map(str::to_string),
        }
    }

    #[test]
    fn a_container_with_no_id_of_its_own_is_refused() {
        // What a player reports while a radio stream plays. Keeping it would
        // store something that could never be played back.
        let err = Bookmark::from_id("Coffeehouse", &id("-1", Some("254"), Some("sn_1")))
            .unwrap_err()
            .to_string();
        assert!(err.contains("no id to remember"), "{err}");
    }

    #[test]
    fn an_id_without_a_service_or_account_is_refused_with_the_reason() {
        let err = Bookmark::from_id("X", &id("ALk123", None, Some("sn_3")))
            .unwrap_err()
            .to_string();
        assert!(err.contains("names no service"), "{err}");
        let err = Bookmark::from_id("X", &id("ALk123", Some("284"), None))
            .unwrap_err()
            .to_string();
        assert!(err.contains("names no account"), "{err}");
    }

    #[test]
    fn the_playback_uri_matches_what_the_player_builds_for_itself() {
        // Verbatim from this household's own queue, for a YouTube Music track.
        let b =
            Bookmark::from_id("Bodies", &id("ALkSOiGTPQu2", Some("284"), Some("sn_3"))).unwrap();
        assert_eq!(
            b.uri(),
            "x-sonosapi-hls-static:ALkSOiGTPQu2?sid=284&flags=65544&sn=3"
        );
    }

    /// Built from its pieces, a Radio Paradise channel comes out exactly as
    /// the Sonos app wrote it (office, 2026-09-30), and its DIDL is a broadcast.
    #[test]
    fn a_radio_program_is_addressed_the_way_the_app_addresses_it() {
        assert_eq!(
            radio_uri("channel:5:4:resume", "308", Some("20")),
            "x-sonosapi-radio:channel%3a5%3a4%3aresume?sid=308&flags=0&sn=20"
        );
        assert_eq!(
            radio_uri("channel:0:3:resume", "308", None),
            "x-sonosapi-radio:channel%3a0%3a3%3aresume?sid=308&flags=0"
        );
        let didl = radio_didl(
            "channel:0:3:resume",
            "The Main Mix",
            "SA_RINCON78855_X_#Svc78855-26a4e09d-Token",
        );
        assert!(
            didl.contains(r#"<item id="000c0000channel%3a0%3a3%3aresume""#),
            "{didl}"
        );
        assert!(
            didl.contains("object.item.audioItem.audioBroadcast"),
            "{didl}"
        );
        assert!(didl.contains("SA_RINCON78855_X_#Svc78855-26a4e09d-Token</desc>"));
    }

    #[test]
    fn spotify_gets_its_own_scheme_not_the_generic_hls_one() {
        // Read directly off a queue item the official Sonos app built
        // (2026-09-10): `x-sonos-spotify:spotify:track:<id>?sid=12&flags=8232
        // &sn=22`, not `x-sonosapi-hls-static`. Enqueuing under the generic
        // scheme was accepted by AddURIToQueue but never actually playable -
        // UPnP 711 on Seek against a queue that visibly held the item. See
        // "Enqueue URIs follow the player's own scheme" in docs/architecture.md.
        let b = Bookmark::from_id(
            "So What",
            &id(
                "spotify:track:7q3kkfAVpmcZ8g6JUThi3o",
                Some("12"),
                Some("sn_22"),
            ),
        )
        .unwrap();
        assert_eq!(
            b.uri(),
            "x-sonos-spotify:spotify%3atrack%3a7q3kkfAVpmcZ8g6JUThi3o?sid=12&flags=65544&sn=22"
        );

        // The no-bookmark path (a fresh search/browse hit) must agree.
        assert_eq!(
            service_uri("spotify:track:abc", "12", None),
            "x-sonos-spotify:spotify%3atrack%3aabc?sid=12&flags=65544"
        );

        // Every other service keeps the scheme that has always worked.
        assert_eq!(
            service_uri("cloudcast:1", "181", None),
            "x-sonosapi-hls-static:cloudcast%3a1?sid=181&flags=65544"
        );
    }

    #[test]
    fn an_object_id_is_percent_encoded_into_the_uri_and_the_didl() {
        // What UPnP 800 was. Mixcloud names its shows `cloudcast:<n>`, and the
        // colon sits between the scheme and the `?`, where a URI parser reads
        // it as structure. Verified against a real player: encoded is accepted
        // and plays, raw is refused.
        let mix = Bookmark::from_id(
            "Medicine Cabinet",
            &id("cloudcast:2191051074", Some("181"), Some("sn_4")),
        )
        .unwrap();
        assert_eq!(
            mix.uri(),
            "x-sonosapi-hls-static:cloudcast%3a2191051074?sid=181&flags=65544&sn=4"
        );
        assert!(
            mix.didl("SA_RINCON46343_X_#Svc46343-0-Token")
                .contains(r#"<item id="00032020cloudcast%3a2191051074""#),
            "{}",
            mix.didl("SA_RINCON46343_X_#Svc46343-0-Token")
        );
    }

    /// The whole envelope, byte for byte: what a player was verified to
    /// accept, pinned so that rearranging the builders cannot move a byte.
    #[test]
    fn a_kept_track_didl_is_exactly_the_envelope_the_player_accepts() {
        let mut b =
            Bookmark::from_id("Rock & <Roll>", &id("a:b", Some("284"), Some("sn_3"))).unwrap();
        b.artist = Some("A & B".into());
        assert_eq!(
            b.didl("SA_X_#1"),
            concat!(
                r#"<DIDL-Lite xmlns:dc="http://purl.org/dc/elements/1.1/" "#,
                r#"xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" "#,
                r#"xmlns:r="urn:schemas-rinconnetworks-com:metadata-1-0/" "#,
                r#"xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/">"#,
                r#"<item id="00032020a%3ab" parentID="-1" restricted="true">"#,
                "<dc:title>Rock &amp; &lt;Roll&gt;</dc:title>",
                "<dc:creator>A &amp; B</dc:creator>",
                "<upnp:class>object.item.audioItem.musicTrack</upnp:class>",
                r#"<desc id="cdudn" nameSpace="urn:schemas-rinconnetworks-com:metadata-1-0/">"#,
                "SA_X_#1</desc></item></DIDL-Lite>"
            )
        );
        // With no artist, a kept track and a search hit are the same item.
        b.artist = None;
        assert_eq!(b.didl("cd"), service_didl("a:b", "Rock & <Roll>", "cd"));
        assert_eq!(
            container_uri("a:b", "2", Some("10")),
            "x-rincon-cpcontainer:1004206ca%3ab?sid=2&flags=8300&sn=10"
        );
    }

    #[test]
    fn an_id_needing_no_escaping_is_left_exactly_as_it_was() {
        // The regression that matters: every YouTube Music id is alphanumeric
        // with `_` and `-`, which is why the missing encoding went unnoticed,
        // and encoding must remain a no-op for them.
        assert_eq!(
            http::urlencode("ALkSOiGTPQu20Hqb6iEmeMhGFI_jhhXgHyx7WTjmO6bs1i3H"),
            "ALkSOiGTPQu20Hqb6iEmeMhGFI_jhhXgHyx7WTjmO6bs1i3H"
        );
        assert_eq!(http::urlencode("a-b.c~d"), "a-b.c~d");
        // Lowercase hex, as the player writes it.
        assert_eq!(http::urlencode("a:b/c?d&e"), "a%3ab%2fc%3fd%26e");
    }

    #[test]
    fn the_didl_carries_the_cdudn_and_escapes_the_title() {
        let mut b =
            Bookmark::from_id("Rock & <Roll>", &id("ALk1", Some("284"), Some("sn_3"))).unwrap();
        b.artist = Some("A & B".into());
        let didl = b.didl("SA_RINCON72711_X_#Svc72711-0-Token");
        assert!(didl.contains("<dc:title>Rock &amp; &lt;Roll&gt;</dc:title>"));
        assert!(didl.contains("<dc:creator>A &amp; B</dc:creator>"));
        assert!(didl.contains(r#"<desc id="cdudn""#));
        assert!(didl.contains("SA_RINCON72711_X_#Svc72711-0-Token"));
    }

    #[test]
    fn keeping_again_fills_in_rather_than_blanking_what_is_known() {
        // Real case: keep the track, then keep the container of the same
        // object. The container carries no artist, and the artist already
        // recorded must survive it.
        let mut list = Bookmarks::default();
        let mut track = bm("Bodies", "a");
        track.artist = Some("Offset, JID".into());
        track.art_url = Some("http://art".into());
        track.kind = Some("track".into());
        list.keep(track);

        let bare = bm("Bodies", "a");
        assert!(bare.artist.is_none(), "the container has none to give");
        list.keep(bare);

        assert_eq!(list.items.len(), 1);
        assert_eq!(list.items[0].artist.as_deref(), Some("Offset, JID"));
        assert_eq!(list.items[0].art_url.as_deref(), Some("http://art"));
        assert_eq!(list.items[0].kind.as_deref(), Some("track"));
    }

    #[test]
    fn a_new_value_still_wins_over_the_stored_one() {
        let mut list = Bookmarks::default();
        let mut first = bm("Bodies", "a");
        first.artist = Some("wrong".into());
        list.keep(first);
        let mut second = bm("Bodies", "a");
        second.artist = Some("right".into());
        list.keep(second);
        assert_eq!(list.items[0].artist.as_deref(), Some("right"));
    }

    #[test]
    fn the_daemon_noticing_something_does_not_pin_it() {
        let mut list = Bookmarks::default();
        assert!(list.note(bm("Bodies", "a"), 100));
        assert!(!list.items[0].pinned, "seen is not the same as saved");
        assert_eq!(list.items[0].last_played, Some(100));
        // The same track still playing costs no write.
        assert!(!list.note(bm("Bodies", "a"), 100));
        assert!(list.note(bm("Bodies", "a"), 200), "a later play does");
        assert_eq!(list.items.len(), 1);
    }

    #[test]
    fn the_daemon_never_renames_or_unpins_what_someone_kept() {
        let mut list = Bookmarks::default();
        let mut named = bm("Friday mix", "a");
        named.artist = Some("mine".into());
        list.keep(named);
        // The player calls the same object something else; the deliberate name
        // must survive it.
        list.note(bm("ALk-whatever", "a"), 500);
        assert_eq!(list.items.len(), 1);
        assert_eq!(list.items[0].name, "Friday mix");
        assert!(list.items[0].pinned);
        assert_eq!(list.items[0].last_played, Some(500), "but the time moves");
    }

    #[test]
    fn history_evicts_the_oldest_unpinned_and_never_a_pinned_one() {
        let mut list = Bookmarks::default();
        list.keep(bm("pinned", "keepme"));
        for i in 0..(RECENT_CAP + 5) {
            list.note(bm(&format!("t{i}"), &format!("o{i}")), 1000 + i as u64);
        }
        let unpinned = list.items.iter().filter(|b| !b.pinned).count();
        assert_eq!(unpinned, RECENT_CAP, "capped");
        assert!(
            list.items.iter().any(|b| b.object_id == "keepme"),
            "pin survives"
        );
        // The five oldest went, the newest stayed.
        assert!(!list.items.iter().any(|b| b.object_id == "o0"));
        assert!(list.items.iter().any(|b| b.object_id == "o54"));
    }

    #[test]
    fn history_evicts_untimed_entries_earliest_in_the_list_first() {
        // Entries from before the history have no timestamp and tie as oldest;
        // the tie goes to list order.
        let mut list = Bookmarks::default();
        for i in 0..RECENT_CAP {
            list.items.push(bm(&format!("t{i}"), &format!("o{i}")));
        }
        list.note(bm("new", "fresh"), 7);
        assert_eq!(list.items.len(), RECENT_CAP);
        assert!(!list.items.iter().any(|b| b.object_id == "o0"));
        assert!(list.items.iter().any(|b| b.object_id == "o1"));
        assert!(list.items.iter().any(|b| b.object_id == "fresh"));
    }

    #[test]
    fn listing_puts_pinned_first_then_the_most_recent() {
        let mut list = Bookmarks::default();
        list.note(bm("old", "a"), 100);
        list.note(bm("new", "b"), 300);
        list.keep(bm("saved", "c"));
        assert_eq!(
            list.listed(true)
                .iter()
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>(),
            ["saved", "new", "old"]
        );
        assert_eq!(
            list.listed(false)
                .iter()
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>(),
            ["saved"],
            "unpinned history is hidden unless asked for"
        );
    }

    #[test]
    fn a_file_written_before_pinning_existed_stays_pinned() {
        // User data is migrated, not discarded like the service cache: anything
        // already in this file got there because someone ran `keep`.
        let old = r#"{"items":[{"name":"Bodies","object_id":"a","service_id":"284",
                     "account":"3"}]}"#;
        let list: Bookmarks = serde_json::from_str(old).unwrap();
        assert!(list.items[0].pinned, "absent pinned means kept on purpose");
        assert_eq!(list.schema, 0);
    }

    #[test]
    fn keeping_the_same_object_twice_replaces_rather_than_duplicates() {
        let mut list = Bookmarks::default();
        let first = Bookmark::from_id("Bodies", &id("ALk1", Some("284"), Some("sn_3"))).unwrap();
        let renamed =
            Bookmark::from_id("Bodies (single)", &id("ALk1", Some("284"), Some("sn_3"))).unwrap();
        assert!(!list.keep(first));
        assert!(list.keep(renamed), "same object id");
        assert_eq!(list.items.len(), 1);
        assert_eq!(list.items[0].name, "Bodies (single)");
    }

    #[test]
    fn names_resolve_by_substring_but_never_ambiguously() {
        let mut list = Bookmarks::default();
        for (n, o) in [
            ("Bodies", "a"),
            ("Body Language", "b"),
            ("Bodies Live", "c"),
        ] {
            list.keep(Bookmark::from_id(n, &id(o, Some("284"), Some("sn_3"))).unwrap());
        }
        // Exact wins even though it is a substring of another.
        assert_eq!(list.find("bodies").unwrap().object_id, "a");
        assert_eq!(list.find("language").unwrap().object_id, "b");
        assert!(
            list.find("bod")
                .unwrap_err()
                .to_string()
                .contains("matches 3")
        );
        assert!(list.find("nothing").is_err());
    }

    #[test]
    fn forget_resolves_exactly_as_find_does() {
        let names = [
            ("Bodies", "a"),
            ("Body Language", "b"),
            ("Bodies Live", "c"),
        ];
        let build = || {
            let mut list = Bookmarks::default();
            for (n, o) in names {
                list.keep(Bookmark::from_id(n, &id(o, Some("284"), Some("sn_3"))).unwrap());
            }
            list
        };

        // The one that plays is the one that goes. Anything else is a trap.
        let mut list = build();
        assert_eq!(list.find("language").unwrap().object_id, "b");
        assert_eq!(list.forget("language").unwrap().object_id, "b");
        assert_eq!(list.items.len(), 2);
        assert!(list.items.iter().all(|b| b.object_id != "b"));

        // Exact still beats the substring it is contained in.
        let mut list = build();
        assert_eq!(list.forget("bodies").unwrap().object_id, "a");

        // Ambiguous and absent both refuse, and refuse without removing.
        let mut list = build();
        assert!(
            list.forget("bod")
                .unwrap_err()
                .to_string()
                .contains("matches 3")
        );
        assert!(list.forget("nothing").is_err());
        assert_eq!(list.items.len(), 3);
    }

    #[test]
    fn forget_reaches_what_the_daemon_noticed() {
        // The entry most worth removing is the one nobody chose to save.
        let mut list = Bookmarks::default();
        list.note(bm("In the Clouds", "a"), 1);
        assert!(
            list.listed(false).is_empty(),
            "not pinned, so not listed plainly"
        );
        assert_eq!(list.forget("clouds").unwrap().object_id, "a");
        assert!(list.items.is_empty());
    }

    #[test]
    fn pin_promotes_history_and_reports_status() {
        let mut list = Bookmarks::default();
        list.note(bm("Song", "1"), 100);
        assert!(!list.find("Song").unwrap().pinned);

        // Pinning promotes it
        let (pinned, was_pinned) = list.pin("Song").unwrap();
        assert_eq!(pinned.name, "Song");
        assert!(!was_pinned);
        assert!(list.find("Song").unwrap().pinned);

        // Re-pinning reports already pinned
        let (_, was_pinned) = list.pin("Song").unwrap();
        assert!(was_pinned);
    }

    #[test]
    fn rename_changes_name_and_refuses_empty() {
        let mut list = Bookmarks::default();
        list.keep(bm("Long Album Name (Remastered 2024)", "1"));

        assert!(list.rename("Album", "   ").is_err());

        let (old, new) = list.rename("Album", "Album").unwrap();
        assert_eq!(old, "Long Album Name (Remastered 2024)");
        assert_eq!(new, "Album");
        assert_eq!(list.find("Album").unwrap().name, "Album");
    }

    #[test]
    fn prune_removes_only_unpinned_history() {
        let mut list = Bookmarks::default();
        list.keep(bm("Pinned One", "1"));
        list.keep(bm("Pinned Two", "2"));
        list.note(bm("History One", "3"), 10);
        list.note(bm("History Two", "4"), 20);

        assert_eq!(list.items.len(), 4);
        let (pruned, kept) = list.prune();
        assert_eq!(pruned, 2);
        assert_eq!(kept, 2);
        assert_eq!(list.items.len(), 2);
        assert!(list.items.iter().all(|b| b.pinned));
    }
}
