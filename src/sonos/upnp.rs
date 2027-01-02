//! UPnP/SOAP on port 1400, used only for what the Control API cannot do: the queue.
//!
//! The Control API - cloud or local - has no view of the queue the official apps
//! populate; UPnP has all of it. These are plain outbound HTTP calls, so they work
//! behind a default-deny firewall. UPnP *eventing* (GENA) is never used: it needs
//! the player to connect back to us, which that same firewall silently blocks.
//!
//! The HTTP client is [`super::http`], shared with the SMAPI, Plex and artwork
//! fetches; what is particular to the players' server is recorded there.

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use roxmltree::Document;
use serde::Serialize;

use super::child_text;
use super::element_text as text_of;
use super::http;
use super::xml_escape;
use super::{clip, clip_opt, clip_url};

pub const PORT: u16 = 1400;
const TIMEOUT: Duration = Duration::from_secs(8);
/// How long to let a soundbar's group handoff swallow the reply to the request
/// that caused it before going to look instead, how long to allow each look, how
/// long to wait between looks, and how long to keep looking. The switch completes
/// at about 13.5s, so the budget is 25s: long enough that the answer is always
/// waited for, short enough that a room which never switches says so. A budget
/// in time rather than in looks, because a look that answers at once - a
/// soundbar not yet stalled, or a firmware with a shorter stall - would use up a
/// fixed number of looks in a few seconds and report "still following" for a
/// switch that completes at 13.5s.
const TV_HANDOFF: Duration = Duration::from_millis(1500);
const TV_ASK: Duration = Duration::from_secs(3);
const TV_POLL: Duration = Duration::from_millis(500);
const TV_BUDGET: Duration = Duration::from_secs(25);
/// Queues can hold tens of thousands of tracks; listing stops here and says so.
const MAX_QUEUE_ITEMS: u32 = 1000;
const PAGE: u32 = 100;

#[derive(Clone, Copy)]
enum Service {
    AvTransport,
    ContentDirectory,
    MusicServices,
    /// Alarms. Household-wide: any player answers for all of them, and each
    /// alarm names the room it belongs to.
    AlarmClock,
    /// Topology, and the software-update check that lives oddly beside it.
    ZoneGroupTopology,
    /// The physical speaker rather than what it is playing: status light,
    /// touch-control lock, room name. Per player, and reachable nowhere else -
    /// the Control API has no equivalent namespace.
    DeviceProperties,
    /// A soundbar's TV-remote settings: the acknowledgement flash and the IR
    /// pass-through. Answered only by a player with a TV input.
    HtControl,
    /// Tone controls. Per speaker, and reachable nowhere else: the Control API
    /// has no EQ namespace at all, so this is the only door to bass, treble and
    /// loudness - the Sonos app's own "EQ Settings for <room>" panel.
    RenderingControl,
}

impl Service {
    /// The row in [`SERVICES`] this variant names.
    ///
    /// The typed variants and the raw table are the same strings, so they are
    /// written once, and a lookup *by name* survives the table being reordered
    /// or extended. Positions into it would not, and would fail by quietly
    /// addressing the wrong service - a worse failure than the panic below. A
    /// variant whose name is missing from the table is a programming error
    /// rather than a runtime condition, hence the `expect`: the unit test below
    /// walks every variant, so it cannot reach a build.
    fn entry(self) -> &'static ServiceEntry {
        let name = match self {
            Self::AvTransport => "AVTransport",
            Self::ContentDirectory => "ContentDirectory",
            Self::MusicServices => "MusicServices",
            Self::AlarmClock => "AlarmClock",
            Self::ZoneGroupTopology => "ZoneGroupTopology",
            Self::RenderingControl => "RenderingControl",
            Self::DeviceProperties => "DeviceProperties",
            Self::HtControl => "HTControl",
        };
        service_entry(name).expect("every Service variant is in SERVICES")
    }
}

/// A refusal from the player: the action was delivered and declined.
///
/// Typed rather than a formatted string so that callers can tell "the speaker
/// said no" from "the speaker could not be reached". Both used to arrive as the
/// same `anyhow::Error`, which meant `raw upnp` reported an unreachable
/// speaker as a refusal and exited 0, and `running_alarm` decided whether an
/// alarm was sounding by searching the message text for `UPnP error 800`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub action: String,
    pub kind: FaultKind,
    /// Whatever gloss could be put on it; often empty.
    pub detail: String,
}

/// What kind of no the player said.
///
/// Two things arrive on the same path and used to share one string field,
/// with `"403"` standing in for the second: a *UPnP* error code for one
/// action, and HTTP 403 for the whole transport being switched off in the
/// Sonos app. They are the same thing to the enqueue fallbacks - either way
/// the item will not go in the queue, and `loadStreamUrl` still works - and
/// different things to `raw upnp`, where a per-action refusal is a finding
/// worth exit 0 and "UPnP is off" is a failure a probing loop must not read
/// as sixteen unsupported services. An enum says which without a sentinel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaultKind {
    /// One action declined, with the UPnP error code as the player gave it:
    /// `701`, `800`, `402`, ...
    Action(String),
    /// Every action declined: UPnP is turned off for the household.
    UpnpDisabled,
}

impl Fault {
    /// The fault behind an error, if that is what it is.
    ///
    /// The one place the downcast is written, so callers ask about the fault
    /// rather than about `anyhow`.
    pub fn of(e: &anyhow::Error) -> Option<&Fault> {
        e.downcast_ref()
    }

    /// Whether one action was declined, as opposed to the transport.
    pub fn is_per_action(&self) -> bool {
        matches!(self.kind, FaultKind::Action(_))
    }

    /// The UPnP error code, for the actions that give one a meaning - `800`
    /// from `GetRunningAlarmProperties` is "no alarm running", not a failure.
    pub fn upnp_code(&self) -> Option<&str> {
        match &self.kind {
            FaultKind::Action(code) => Some(code),
            FaultKind::UpnpDisabled => None,
        }
    }
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.kind {
            FaultKind::Action(code) => {
                write!(f, "{} failed: UPnP error {code}", self.action)?;
                if !self.detail.is_empty() {
                    write!(f, " ({})", self.detail)?;
                }
                Ok(())
            }
            // Not "UPnP error 403": that is an HTTP status, and printing it as
            // a UPnP code sent readers looking up a code that does not exist.
            FaultKind::UpnpDisabled => write!(f, "{} refused: {}", self.action, self.detail),
        }
    }
}

impl std::error::Error for Fault {}

/// A soundbar's TV-remote settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSettings {
    /// Whether the bar flashes its light to acknowledge a remote command.
    pub feedback: bool,
    /// `On`, `Off`, or the `Disabled` the service documents and a Beam refuses
    /// to be set to. Kept as the word rather than a bool so a third state is
    /// reported rather than flattened.
    pub repeater: String,
    /// Whether a TV remote has been taught to this bar at all. Read-only here:
    /// learning one is an interactive, press-the-button flow that belongs in
    /// the app, not in a one-shot CLI.
    pub configured: bool,
}

/// A speaker's name and the settings the player stores alongside it.
///
/// Kept together because the wire keeps them together: `SetZoneAttributes`
/// takes all four and overwrites all four, so they have to travel as a unit or
/// a rename quietly blanks the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneAttributes {
    /// The room name, which is the only one anybody wants to change.
    pub name: String,
    /// `x-rincon-roomicon:kitchen` and friends - what the Sonos app draws
    /// beside the room. Not derivable from the name: a household's Dining Room
    /// was found carrying the `living` icon, so guessing one from the new name
    /// would have silently changed it.
    pub icon: String,
    /// Opaque, and passed back untouched.
    pub configuration: String,
    /// Empty on every speaker seen here; carried through rather than assumed.
    pub target_room_name: String,
}

/// The alarm a room is sounding right now.
///
/// Deliberately thin: the fields that identify *which* alarm is going off, so
/// it can be named, disarmed or snoozed. Everything else about it is already in
/// `alarms`, keyed by the same id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningAlarm {
    /// Matches an `id` from `alarms`, so the two can be joined.
    ///
    /// The only field, deliberately. `GetRunningAlarmProperties` also returns a
    /// group id and a logged start time; they were carried for a while with no
    /// consumer, and the id is what names the alarm everywhere else.
    pub id: u32,
}

/// One UPnP service a player exposes: where to POST, and what to call it.
pub struct ServiceEntry {
    /// The name as the Sonos documentation spells it, which is also what
    /// `raw upnp` accepts (case-insensitively).
    pub name: &'static str,
    pub path: &'static str,
    pub urn: &'static str,
}

/// Every UPnP service a Sonos player publishes.
///
/// Six of these are reached by typed methods on [`Upnp`]; the rest are here for
/// `raw upnp`, which exists so that settling what an undocumented-to-us action
/// actually answers does not need a rebuild - the same argument `raw` already
/// makes for the Control API, applied to the older surface that carries
/// everything the Control API never got: line-in, the physical speaker
/// (DeviceProperties), soundbar IR, and the local music library.
///
/// Paths and URNs are transcribed from svrooij/sonos-api-docs, which generates
/// them from the players' own service descriptions. Those that overlap with
/// the typed variants were checked against what this file already sent and
/// agree exactly. Note the two that are not `schemas-upnp-org`: `Queue` is
/// Sonos's own, and `QPlay` is Tencent's.
pub const SERVICES: &[ServiceEntry] = &[
    ServiceEntry {
        name: "AlarmClock",
        path: "/AlarmClock/Control",
        urn: "urn:schemas-upnp-org:service:AlarmClock:1",
    },
    ServiceEntry {
        name: "AudioIn",
        path: "/AudioIn/Control",
        urn: "urn:schemas-upnp-org:service:AudioIn:1",
    },
    ServiceEntry {
        name: "AVTransport",
        path: "/MediaRenderer/AVTransport/Control",
        urn: "urn:schemas-upnp-org:service:AVTransport:1",
    },
    ServiceEntry {
        name: "ConnectionManager",
        path: "/MediaRenderer/ConnectionManager/Control",
        urn: "urn:schemas-upnp-org:service:ConnectionManager:1",
    },
    ServiceEntry {
        name: "ContentDirectory",
        path: "/MediaServer/ContentDirectory/Control",
        urn: "urn:schemas-upnp-org:service:ContentDirectory:1",
    },
    ServiceEntry {
        name: "DeviceProperties",
        path: "/DeviceProperties/Control",
        urn: "urn:schemas-upnp-org:service:DeviceProperties:1",
    },
    ServiceEntry {
        name: "GroupManagement",
        path: "/GroupManagement/Control",
        urn: "urn:schemas-upnp-org:service:GroupManagement:1",
    },
    ServiceEntry {
        name: "GroupRenderingControl",
        path: "/MediaRenderer/GroupRenderingControl/Control",
        urn: "urn:schemas-upnp-org:service:GroupRenderingControl:1",
    },
    ServiceEntry {
        name: "HTControl",
        path: "/HTControl/Control",
        urn: "urn:schemas-upnp-org:service:HTControl:1",
    },
    ServiceEntry {
        name: "MusicServices",
        path: "/MusicServices/Control",
        urn: "urn:schemas-upnp-org:service:MusicServices:1",
    },
    ServiceEntry {
        name: "QPlay",
        path: "/QPlay/Control",
        urn: "urn:schemas-tencent-com:service:QPlay:1",
    },
    ServiceEntry {
        name: "Queue",
        path: "/MediaRenderer/Queue/Control",
        urn: "urn:schemas-sonos-com:service:Queue:1",
    },
    ServiceEntry {
        name: "RenderingControl",
        path: "/MediaRenderer/RenderingControl/Control",
        urn: "urn:schemas-upnp-org:service:RenderingControl:1",
    },
    ServiceEntry {
        name: "SystemProperties",
        path: "/SystemProperties/Control",
        urn: "urn:schemas-upnp-org:service:SystemProperties:1",
    },
    ServiceEntry {
        name: "VirtualLineIn",
        path: "/MediaRenderer/VirtualLineIn/Control",
        urn: "urn:schemas-upnp-org:service:VirtualLineIn:1",
    },
    ServiceEntry {
        name: "ZoneGroupTopology",
        path: "/ZoneGroupTopology/Control",
        urn: "urn:schemas-upnp-org:service:ZoneGroupTopology:1",
    },
];

/// Look a service up by name, case-insensitively.
///
/// Case-insensitive because the capitalization is not guessable - `AVTransport`
/// and `HTControl` shout where `AudioIn` does not - and a probe that has to get
/// that right before it can ask a question is a worse probe.
pub fn service_entry(name: &str) -> Option<&'static ServiceEntry> {
    SERVICES.iter().find(|s| s.name.eq_ignore_ascii_case(name))
}

/// The bounds `RenderingControl`'s own service description gives for bass and
/// treble: `i2`, `-10..10`, step 1. Read off the player rather than guessed -
/// `http://<ip>:1400/xml/RenderingControl1.xml` publishes them.
pub const TONE_RANGE: std::ops::RangeInclusive<i8> = -10..=10;

/// One speaker's tone controls.
///
/// Per player, never per group: the app calls this panel "EQ Settings for
/// <room>", and two speakers playing together keep their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tone {
    pub bass: i8,
    pub treble: i8,
    /// A low-frequency lift that does its work at low listening levels. **On
    /// from the factory on every Sonos speaker**, so a household that has never
    /// touched it is not neutral.
    pub loudness: bool,
    /// TruePlay: whether the stored room correction is being applied.
    ///
    /// A different mechanism from the three above, applied underneath them: the
    /// iPhone app measures a room and stores a per-speaker curve. So a speaker
    /// can report flat bass and treble while this is reshaping it, and turning
    /// loudness off does not touch it.
    pub trueplay: bool,
    /// Whether there is a calibration to apply at all. `trueplay` is only a
    /// toggle: it reads on with nothing measured behind it, which is why both
    /// are reported rather than one.
    pub trueplay_available: bool,
}

/// What a player says about its own firmware.
///
/// Read-only by construction: this is `CheckForUpdate` and the device
/// description, never `BeginSoftwareUpdate`. Applying an update reboots
/// speakers, and the Sonos app gates it behind a dialog whose purpose is to
/// make someone read a sentence about not unplugging anything - a CLI flag
/// would not be the same warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftwareUpdate {
    /// `softwareVersion` from the device description, e.g. `96.1-79270`.
    pub installed: String,
    /// The version the player is being offered, which equals `installed` when
    /// there is nothing to do.
    pub offered: Option<String>,
    /// `0` when up to date. This, rather than comparing versions, is the check.
    pub download_bytes: u64,
    /// Software generation, and the newest one. A generation jump shows here
    /// rather than in the version - an S1 household would read `1` against a
    /// latest of `2`.
    pub swgen: Option<String>,
    pub latest_swgen: Option<String>,
}

impl SoftwareUpdate {
    pub fn up_to_date(&self) -> bool {
        self.download_bytes == 0
    }
}

/// One player as the household's own topology describes it.
///
/// This is the *player* view, deliberately: everything else in x2rock speaks in
/// rooms, and a room can be four speakers. Only here do the Sub, the surrounds
/// and the hidden half of a stereo pair get to exist on their own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemPlayer {
    pub uuid: String,
    pub room: String,
    pub ip: Option<IpAddr>,
    /// The channels this player carries inside its bond - `LF,RF` for a
    /// soundbar or a pair half, `SW` for a Sub, `LR`/`RR` for surrounds. Empty
    /// when the player is bonded to nothing.
    pub channels: Vec<String>,
    /// The household hides this one: the second speaker of a stereo pair.
    pub invisible: bool,
    /// A Sub or surround behind a home-theatre primary.
    pub satellite: bool,
    /// Carried by the topology for every player, satellites included - which is
    /// the one place a satellite's firmware is visible at all.
    pub software_version: String,
    /// Whether this player has an ethernet cable in it (`EthLink="1"`).
    pub eth_link: bool,
    /// How this player reaches the household, as the topology's
    /// `ConnectionType`. See [`SystemPlayer::connection`] for the values that
    /// have actually been observed; `None` when the attribute is absent.
    pub connection_type: Option<u8>,
}

impl SystemPlayer {
    /// How this player reaches the household: `wired`, `sonosnet`,
    /// `satellite`, or `unknown`.
    ///
    /// **Observed values only** (one household, 2026-09-12, S2 firmware
    /// 83.1-58210) - this is a small enumeration read off real hardware, not a
    /// documented one, so anything unseen stays `unknown` rather than being
    /// guessed at, and `connection_type` keeps the raw number for whoever hits
    /// one:
    ///
    /// | `ConnectionType` | `EthLink` | what it was |
    /// |---|---|---|
    /// | 1 | 1 | the one Beam with a cable in it |
    /// | 2 | 0 | four rooms on SonosNet, bridged through that Beam |
    /// | 6 | 0 | home-theatre satellites: two Play:1 surrounds, a Sub, two One SL surrounds |
    ///
    /// **A speaker joined to the home WiFi was not seen**, because this
    /// household has none - every wireless player is on SonosNet, which is what
    /// Sonos does as soon as one player is wired. So there is no fourth row
    /// here and no guess at one.
    ///
    /// **`satellite` is a link, not a bond.** The SYMFONISK stereo-pair half in
    /// this household is bonded and reports `2`, the same as any ordinary
    /// SonosNet speaker; only the home-theatre satellites report `6`, which is
    /// the private link they hold to their soundbar. [`SystemPlayer::role`] and
    /// `channels` are the fields that answer "is this bonded".
    ///
    /// **`WirelessMode` is not this, and is dead on S2.** It reads `0` on every
    /// player in this household including the four on SonosNet, so the legacy
    /// "0 wired / 1 SonosNet / 2 WiFi" reading of it is simply wrong here.
    pub fn connection(&self) -> &'static str {
        match self.connection_type {
            Some(1) => "wired",
            Some(2) => "sonosnet",
            Some(6) => "satellite",
            _ => "unknown",
        }
    }

    /// How the Sonos apps label a bonded player: `(LS)`, `(RS)`, `(L)`, `(R)`.
    ///
    /// Derived from the channel map rather than from the model, because the same
    /// One SL is a left surround in one room and a whole speaker in another.
    pub fn role(&self) -> Option<&'static str> {
        match self.channels.as_slice() {
            [c] if c == "LR" => Some("LS"),
            [c] if c == "RR" => Some("RS"),
            // No suffix for a Sub, the way the apps print it: the model name is
            // already the word "Sub", so `Sonos Sub (Sub)` would say it twice.
            [c] if c == "SW" => None,
            // A pair half carries its own side twice (`LF,LF`); a soundbar or a
            // lone speaker carries both sides and is not a half of anything.
            [a, b] if a == b && a == "LF" => Some("L"),
            [a, b] if a == b && a == "RF" => Some("R"),
            _ => None,
        }
    }

    /// Whether this player is bonded into a room with others at all.
    pub fn bonded(&self) -> bool {
        !self.channels.is_empty()
    }
}

/// What a portable reports about its battery.
///
/// Every field is optional and kept as the player's own word rather than an
/// enum: this is a diagnostic readout, and the case that matters most - a
/// battery misbehaving - is exactly the case where a value nobody has seen
/// before may turn up. An unknown `Health` must reach the person, not be
/// flattened into "other".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Battery {
    /// Percentage, 0-100.
    pub level: Option<u8>,
    /// `GREEN` on a healthy pack; anything else is the interesting case.
    pub health: Option<String>,
    /// `NORMAL`, or a word about being too hot or too cold to charge - which is
    /// one of the ordinary reasons a Roam stops charging.
    pub temperature: Option<String>,
    /// `BATTERY` when running off the pack, or what it is charging from:
    /// `USB_POWER`, `SONOS_CHARGING_RING`, `QI_WIRELESS`.
    pub power_source: Option<String>,
}

impl Battery {
    /// Whether the player says it is drawing power from something other than
    /// its own pack. `None` when it did not say.
    pub fn charging(&self) -> Option<bool> {
        let source = self.power_source.as_deref()?;
        Some(!source.eq_ignore_ascii_case("BATTERY"))
    }
}

/// `<Data name="Level">95</Data>` rows out of a `LocalBatteryStatus` block.
///
/// Free of the network so the shapes can be pinned in tests, including the
/// empty document a mains speaker returns.
fn parse_battery(body: &str) -> Option<Battery> {
    let doc = Document::parse(body).ok()?;
    let block = doc
        .descendants()
        .find(|n| n.has_tag_name("LocalBatteryStatus"))?;
    let mut battery = Battery::default();
    for data in block.children().filter(|n| n.has_tag_name("Data")) {
        let Some(name) = data.attribute("name") else {
            continue;
        };
        let Some(value) = data.text().map(str::trim).filter(|v| !v.is_empty()) else {
            continue;
        };
        match name {
            "Level" => battery.level = value.parse().ok(),
            "Health" => battery.health = Some(value.to_string()),
            "Temperature" => battery.temperature = Some(value.to_string()),
            "PowerSource" => battery.power_source = Some(value.to_string()),
            _ => {}
        }
    }
    Some(battery)
}

/// `ZPInfo` fields that never leave this parser. `HouseholdControlID` is the
/// household id - the secret the stored-token decryption turns on - and
/// `LocationId` is a stable per-player identifier; a diagnostics dump exists to
/// be pasted, so neither is worth keeping. `Copyright` is dropped as noise.
const DROP_INFO: &[&str] = &["HouseholdControlID", "LocationId", "Copyright"];

/// A player's network view from each `ZPSupportInfo` block of `/support/review`.
///
/// Tolerant by design: a block with no `ZPInfo` is skipped (the page opens with
/// an empty one on some firmware), a missing section is an empty map, and every
/// field is passed through as its text so a firmware that renames or adds one
/// does not silently drop it. Only the three network sections are read; the LED
/// log and the raw command dumps are left on the page.
fn parse_review(body: &str) -> Result<Vec<PlayerNetwork>> {
    let doc = Document::parse(body).context("parsing the network review")?;
    // Direct children of an element, by tag, as a map of trimmed text. Empty
    // values are kept out so an absent field reads as absent rather than "".
    let children_map = |node: roxmltree::Node| {
        let mut map = std::collections::BTreeMap::new();
        for child in node.children().filter(roxmltree::Node::is_element) {
            if let Some(text) = child.text().map(str::trim).filter(|t| !t.is_empty()) {
                map.insert(child.tag_name().name().to_string(), text.to_string());
            }
        }
        map
    };

    let mut players = Vec::new();
    for block in doc
        .descendants()
        .filter(|n| n.has_tag_name("ZPSupportInfo"))
    {
        let Some(zpinfo) = block.descendants().find(|n| n.has_tag_name("ZPInfo")) else {
            continue;
        };
        let mut info = children_map(zpinfo);
        for key in DROP_INFO {
            info.remove(*key);
        }
        let zone = info.get("ZoneName").cloned().unwrap_or_default();

        let wireless = block
            .descendants()
            .find(|n| n.has_tag_name("WirelessInfo"))
            .map(children_map)
            .unwrap_or_default();

        let ports = block
            .descendants()
            .filter(|n| n.has_tag_name("Port"))
            .map(|port| EnetPort {
                port: port.attribute("port").unwrap_or_default().to_string(),
                up: child_text(port, "Link").map(str::trim) == Some("1"),
                speed: child_text(port, "Speed")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            })
            .collect();

        players.push(PlayerNetwork {
            zone,
            ports,
            wireless,
            info,
        });
    }
    Ok(players)
}

/// A player's own description of itself, read from `device_description.xml`.
///
/// This one document carries every field the Sonos apps' "About My System"
/// prints for a player, `displayVersion` included - so the readout needs no
/// diagnostic page and no second call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// `Sonos One SL`, `Sonos Beam`, `SYMFONISK Bookshelf`. The document also
    /// carries a short `displayName` (`One SL`, `Beam`) and a `roomName`, and
    /// neither is kept: the apps themselves mix the two model spellings
    /// per-model, so one consistent full name beats copying that, and the room
    /// is already on [`SystemPlayer`], where the topology - not the player's
    /// cached self-description - is the authority.
    pub model_name: String,
    /// `S22`, `S14`, `S21`.
    pub model_number: String,
    /// MAC-derived, with the app's trailing check character: `48-A6-…-38:E`.
    pub serial: String,
    /// `2` for an S2 household.
    pub sw_gen: String,
    /// The human-facing version the apps show, e.g. `18.7`.
    pub display_version: String,
    /// The build the wire uses, e.g. `96.1-79270`.
    pub software_version: String,
    pub hardware_version: String,
    pub series_id: String,
}

impl DeviceInfo {
    /// The build number the apps print beside the version.
    ///
    /// It is `software_version` with the punctuation taken out - `96.1-79270`
    /// is build `96179270` - rather than a separate field to read.
    pub fn build(&self) -> String {
        self.software_version
            .chars()
            .filter(char::is_ascii_digit)
            .collect()
    }
}

/// One alarm, exactly as `ListAlarms` reports it.
///
/// Every field is carried even where the CLI does nothing with it, because
/// **`UpdateAlarm` demands all of them**: omitting `Volume` is a UPnP 402, not a
/// "leave it alone". So changing one thing means reading the alarm, editing the
/// field and writing the whole record back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alarm {
    pub id: u32,
    /// `HH:MM:SS` local. Reported as `StartTime` and written back as
    /// `StartLocalTime` - the two names are the same field.
    pub start: String,
    pub duration: String,
    /// `ONCE`, `WEEKDAYS`, `WEEKENDS`, `DAILY` - or `ON_<digits>` for named
    /// days, which the service accepts but its own description does not list.
    pub recurrence: String,
    pub enabled: bool,
    pub room_uuid: String,
    pub program_uri: String,
    pub program_metadata: String,
    pub play_mode: String,
    pub volume: u8,
    pub include_linked_zones: bool,
}

impl Alarm {
    /// How long it plays for, in milliseconds. `None` if the player reported
    /// something that is not a duration.
    pub fn duration_ms(&self) -> Option<u128> {
        parse_hms(&self.duration).map(|d| d.as_millis())
    }

    /// The program in a word where there is one. `x-rincon-buzzer:0` is the
    /// built-in chime and every controller shows it as a name rather than a
    /// URI; anything else is a stream or a queue and is shown as it is.
    pub fn program(&self) -> &str {
        if self.program_uri.starts_with("x-rincon-buzzer") {
            "chime"
        } else {
            &self.program_uri
        }
    }
}

/// What [`Upnp::create_favorite`] saves: what a queue would be given for the
/// item - the URI and DIDL a bookmark enqueues with - under a favorite's
/// wrapper. Saved that way, `getFavorites` types and names it like the Sonos
/// app's own (x2rocktv T-32: a Saavn track as `TRACK`, an album as `ALBUM`).
pub struct NewFavorite<'a> {
    pub title: &'a str,
    pub uri: &'a str,
    /// The item's own DIDL, carried as the favorite's `r:resMD`.
    pub metadata: &'a str,
    pub art_url: Option<&'a str>,
    /// The service's name, which the Sonos app shows under the favorite.
    pub service_name: Option<&'a str>,
}

/// A favorite's DIDL for `CreateObject`: an `object.item.sonos-favorite` with
/// `r:type instantPlay`, the URI as its resource under the URI's own scheme
/// (`x-sonosapi-hls-static:*:*:*`), and the item's DIDL escaped inside
/// `r:resMD`. The shape the player answered a save with.
fn favorite_didl(favorite: &NewFavorite<'_>) -> String {
    let scheme = favorite.uri.split(':').next().unwrap_or_default();
    let art = favorite
        .art_url
        .filter(|a| !a.is_empty())
        .map(|a| format!("<upnp:albumArtURI>{}</upnp:albumArtURI>", xml_escape(a)))
        .unwrap_or_default();
    let description = favorite
        .service_name
        .map(|d| format!("<r:description>{}</r:description>", xml_escape(d)))
        .unwrap_or_default();
    format!(
        concat!(
            r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" "#,
            r#"xmlns:dc="http://purl.org/dc/elements/1.1/" "#,
            r#"xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" "#,
            r#"xmlns:r="urn:schemas-rinconnetworks-com:metadata-1-0/">"#,
            r#"<item id="-1" parentID="FV:2" restricted="true">"#,
            "<dc:title>{title}</dc:title><upnp:class>object.item.sonos-favorite</upnp:class>",
            r#"<res protocolInfo="{scheme}:*:*:*">{uri}</res>{art}"#,
            "<r:type>instantPlay</r:type>{description}<r:resMD>{metadata}</r:resMD></item></DIDL-Lite>"
        ),
        title = xml_escape(favorite.title),
        scheme = xml_escape(scheme),
        uri = xml_escape(favorite.uri),
        art = art,
        description = description,
        metadata = xml_escape(favorite.metadata),
    )
}

pub struct Upnp {
    ip: IpAddr,
}

/// One wired port of a player, from `/support/review`.
#[derive(Debug, Clone, Serialize)]
pub struct EnetPort {
    /// The port number the player gives it (`0` on most, a second on devices
    /// with two jacks).
    pub port: String,
    /// `Link` is `1`: a cable is in and the link is up.
    pub up: bool,
    /// `Speed`, verbatim - `100FD` is 100 Mbps full duplex, `1000FD` gigabit;
    /// `None` when the port is down and reports none.
    pub speed: Option<String>,
}

/// One player's network view, parsed from the household-wide `/support/review`
/// diagnostics page. A deliberately plain shape - recognised fields pulled out,
/// the rest of `ZPInfo` and `WirelessInfo` passed through as string maps - so an
/// agent can reason over it and a firmware that adds a field does not drop it.
///
/// **It never carries the household id.** `ZPInfo` includes
/// `HouseholdControlID` (the household id itself, the secret the stored-token
/// decryption turns on) and `LocationId`; both are dropped at parse so a dump
/// pasted into a chat cannot leak them. The remaining identifiers - address,
/// MAC, serial, uuid - are real but masked by `network --redact`.
#[derive(Debug, Clone, Serialize)]
pub struct PlayerNetwork {
    /// `ZoneName`, e.g. `Living Room (LF,RF)` - the channel suffix is the
    /// player's, kept as the page gives it.
    pub zone: String,
    /// Every wired port the player reports.
    pub ports: Vec<EnetPort>,
    /// `WirelessInfo`: `WifiModeString` (`SONOSNET_MODE`/`STATION_MODE`),
    /// `ConnectionTypeString`, `SonosNetDisabled`, `BusyClients` and the rest.
    pub wireless: std::collections::BTreeMap<String, String>,
    /// `ZPInfo` less the dropped secrets: firmware, hardware, series, address,
    /// MAC, serial, uuid.
    pub info: std::collections::BTreeMap<String, String>,
}

/// What `ListAvailableServices` answers with, unparsed.
pub struct Services {
    pub descriptors: String,
    /// `AvailableServiceTypeList`: comma-separated `serviceId * 256 + type`.
    pub types: String,
    /// `AvailableServiceListVersion`, for deciding whether a cache is stale.
    pub version: String,
}

#[derive(Debug, Clone)]
pub struct QueueItem {
    /// 1-based, as Sonos numbers them.
    pub index: u32,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration: Option<Duration>,
    pub art_url: Option<String>,
}

/// Something that can be put in the queue: a saved playlist, a favorite.
#[derive(Debug, Clone)]
pub struct BrowseItem {
    /// The player's own id, e.g. `SQ:3` or `FV:2/19`.
    pub id: String,
    pub title: String,
    /// What `AddURIToQueue` enqueues.
    pub uri: Option<String>,
    /// The item's `r:resMD`, carried through untouched.
    ///
    /// For anything from a music service this holds a `<desc id="cdudn">`
    /// bearing that service's account token. Rebuilding metadata from the
    /// title and URI would drop it and the service would refuse the track, so
    /// this is passed on exactly as it arrived rather than parsed and remade.
    pub metadata: String,
    pub art_url: Option<String>,
    /// Marked `<r:type>shortcut</r:type>` in `FV:2`, with an empty `<res>`.
    /// Sonos Radio's navigation entries ("Trending Now", "Discover Sonos
    /// Radio") are shortcuts with nothing to play. But today's Sonos app also
    /// saves an album, artist or song favorite this way, with the item only in
    /// `r:resMD`, so a shortcut is not always something to throw away.
    pub shortcut: bool,
}

impl BrowseItem {
    /// What the item actually is, taken from the metadata it carries rather
    /// than its own class - a favorite always wears `sonos-favorite` on the
    /// outside, whatever it points at.
    pub fn kind(&self) -> Option<String> {
        let inner = Document::parse(&self.metadata).ok()?;
        Some(text_of(&inner, "class")?.to_owned())
    }

    /// Whether this can be appended to a queue.
    ///
    /// The rule is the *kind*, not the URI scheme: an individual track from a
    /// music service enqueues perfectly well on a scheme whose container form
    /// is refused. Verified on both - a `musicTrack` favorite and a queued
    /// service track both add, while the playlist container behind the same
    /// `x-sonosapi-hls-static` answers 800.
    pub fn can_enqueue(&self) -> bool {
        match self.kind() {
            // Anything a player can hold a position in.
            Some(kind) => kind.contains("musicTrack"),
            // No metadata to judge by: saved queues and plain streams, which
            // are known to enqueue, carry none.
            None => self.uri.as_deref().is_some_and(|uri| {
                matches!(
                    uri.split(':').next().unwrap_or_default(),
                    "file" | "x-rincon-mp3radio" | "http" | "https"
                )
            }),
        }
    }

    /// The service and that service's own id for what a favorite points at,
    /// read from the item inside its `r:resMD`. The same whether the favorite
    /// is an `instantPlay` with a URI or a shortcut with none, which is what
    /// lets `favorite remove` find the playing track among either.
    ///
    /// The inner id is the player's 8-hex prefix (`00032020` a track,
    /// `1004206c` a container) before the id percent-encoded, or, in a shortcut
    /// the Sonos app wrote, with `/` spelled `__UNENCODED_SLASH__`. The service
    /// is the cdudn's type over 256: TIDAL's 44551 is service 174.
    pub fn service_object(&self) -> Option<(String, String)> {
        let inner = Document::parse(&self.metadata).ok()?;
        let item = inner
            .descendants()
            .find(|n| n.has_tag_name("item") || n.has_tag_name("container"))?;
        let id = item.attribute("id")?;
        let cdudn = item
            .children()
            .find(|n| n.has_tag_name("desc") && n.attribute("id") == Some("cdudn"))?
            .text()?;
        let service_type: u32 = cdudn
            .strip_prefix("SA_RINCON")?
            .split('_')
            .next()?
            .parse()
            .ok()?;
        let bare = match id.get(..8) {
            Some(prefix) if prefix.bytes().all(|b| b.is_ascii_hexdigit()) => &id[8..],
            _ => id,
        };
        let object = http::urldecode(&bare.replace("__UNENCODED_SLASH__", "/"));
        (!object.is_empty()).then(|| ((service_type / 256).to_string(), object))
    }
}

#[derive(Debug, Clone)]
pub struct Queue {
    /// The queue's version, as `Browse` reports it. Mutating actions send it
    /// back so the player can reject a change aimed at a queue that has since
    /// moved under us - someone else with the Sonos app open, typically.
    pub update_id: String,
    pub items: Vec<QueueItem>,
    /// Total tracks in the queue, which may exceed `items.len()` if truncated.
    pub total: u32,
}

impl Upnp {
    /// The address this handle talks to, for callers that also need to reach
    /// the same speaker over the Control API.
    pub fn ip(&self) -> IpAddr {
        self.ip
    }

    pub fn new(ip: IpAddr) -> Self {
        Self { ip }
    }

    /// Every alarm in the household.
    ///
    /// `CurrentAlarmList` is an escaped XML document inside the reply, so this
    /// parses twice: the envelope, then the `<Alarms>` it carries as text.
    pub async fn alarms(&self) -> Result<Vec<Alarm>> {
        let text = self.soap(Service::AlarmClock, "ListAlarms", &[]).await?;
        let outer = Document::parse(&text)?;
        let inner = text_of(&outer, "CurrentAlarmList").unwrap_or("");
        if inner.trim().is_empty() {
            return Ok(Vec::new());
        }
        alarms_in(inner)
    }

    /// Ask the player what firmware it has and what it is being offered.
    ///
    /// `CheckForUpdate` wants `UpdateType` = `Software` - `All` and `Firmware`
    /// are UPnP 402 with `CachedOnly` set - and **ignores its `Version`
    /// argument** entirely: three different values, including an empty one, all
    /// answer with the same offered version. So nothing has to be known before
    /// asking. `CachedOnly=1` keeps it local rather than reaching Sonos.
    pub async fn software_update(&self) -> Result<SoftwareUpdate> {
        // The offer and the installed version come from different documents
        // and neither needs the other, so they are fetched together.
        let (text, installed) = tokio::try_join!(
            self.soap(
                Service::ZoneGroupTopology,
                "CheckForUpdate",
                &[
                    ("UpdateType", "Software"),
                    ("CachedOnly", "1"),
                    ("Version", ""),
                ],
            ),
            self.firmware_version(),
        )?;
        let outer = Document::parse(&text)?;
        // The UpdateItem arrives as escaped XML inside the reply, like the
        // alarm list does.
        let inner = text_of(&outer, "UpdateItem").unwrap_or("");
        let mut update = update_item_in(inner)?;
        update.installed = installed;
        Ok(update)
    }

    /// `softwareVersion` off the device description.
    ///
    /// The same string the HTTP `SERVER` header carries, read from the
    /// description because `soap` hands back a body and not the headers.
    async fn firmware_version(&self) -> Result<String> {
        Ok(self.device_info().await?.software_version)
    }

    /// Everything the player says about itself, from one document.
    ///
    /// `device_description.xml` is fetched already for the firmware alone; it
    /// also carries the model, the serial, the hardware revision, the series and
    /// the human-facing `displayVersion`, which together are exactly what the
    /// Sonos apps' "About My System" prints. Reading them all costs the same one
    /// request that reading the version alone did.
    pub async fn device_info(&self) -> Result<DeviceInfo> {
        let url = format!("http://{}:{PORT}/xml/device_description.xml", self.ip);
        let (status, body) = http::get(&url, TIMEOUT).await?;
        if status != 200 {
            bail!("the player answered {status} for its own description");
        }
        let doc = Document::parse(&body)?;
        let field = |tag: &str| text_of(&doc, tag).unwrap_or("").trim().to_owned();
        Ok(DeviceInfo {
            model_name: field("modelName"),
            model_number: field("modelNumber"),
            serial: field("serialNum"),
            sw_gen: field("swGen"),
            display_version: field("displayVersion"),
            software_version: match text_of(&doc, "softwareVersion") {
                Some(v) => v.trim().to_owned(),
                None => "unknown".to_owned(),
            },
            hardware_version: field("hardwareVersion"),
            series_id: field("seriesid"),
        })
    }

    /// What a portable says about its battery, or `None` from a speaker that
    /// runs on mains.
    ///
    /// **Not SOAP.** `/status/batterystatus` is one of the player's own support
    /// pages, fetched like `device_description.xml`, and the Control API has no
    /// equivalent at all - battery is one of the handful of things the cloud API
    /// never got (see "What the cloud Control API cannot reach").
    ///
    /// A mains-powered speaker does not refuse the request: it answers 200 with
    /// an empty `<ZPSupportInfo></ZPSupportInfo>`, verified against a Beam. So
    /// "has no battery" is the absent element rather than an error, and a real
    /// error stays a real error.
    pub async fn battery(&self) -> Result<Option<Battery>> {
        let url = format!("http://{}:{PORT}/status/batterystatus", self.ip);
        let (status, body) = http::get(&url, TIMEOUT).await?;
        if status != 200 {
            bail!("the player answered {status} for its battery status");
        }
        Ok(parse_battery(&body))
    }

    /// Every player's network view, from `/support/review`.
    ///
    /// **Not SOAP**, like [`battery`](Self::battery): one of the player's own
    /// support pages, the XML behind the Sonos app's and web UI's network
    /// diagnostics. One GET to any player answers for the whole household - each
    /// `ZPSupportInfo` block is one player - so this reads from a single speaker
    /// rather than fanning out. The page also carries LED logs and raw command
    /// dumps; those are left unread, and only `EnetPorts`, `WirelessInfo` and
    /// `ZPInfo` are parsed.
    pub async fn network(&self) -> Result<Vec<PlayerNetwork>> {
        let url = format!("http://{}:{PORT}/support/review", self.ip);
        let (status, body) = http::get(&url, TIMEOUT).await?;
        if status != 200 {
            bail!("the player answered {status} for its network review");
        }
        parse_review(&body)
    }

    /// Every player in the household, satellites and hidden pair halves too.
    ///
    /// One call to any player answers for all of them - the topology is
    /// household-wide - and it is the only view that admits a Sub or a surround
    /// exists. `getGroups`, which everything else here is built on, speaks in
    /// rooms and cannot.
    pub async fn system_players(&self) -> Result<Vec<SystemPlayer>> {
        let text = self
            .soap(Service::ZoneGroupTopology, "GetZoneGroupState", &[])
            .await?;
        let outer = Document::parse(&text)?;
        // Escaped XML nested in the reply, the same shape the alarm list and
        // `UpdateItem` arrive in; roxmltree hands back the decoded text.
        let inner = text_of(&outer, "ZoneGroupState")
            .ok_or_else(|| anyhow!("no ZoneGroupState in the reply"))?;
        players_in(inner)
    }

    /// The household's own clock, and whether it knows what timezone it is in.
    ///
    /// Returns the local time it reports and its timezone index, where **-1
    /// means unset**. This matters because an alarm's `StartLocalTime` is local
    /// *to the household*: with no timezone configured the clock runs UTC, so
    /// "07:00" is 07:00 UTC and not 07:00 wherever the person typing it is.
    pub async fn household_time(&self) -> Result<(String, i32)> {
        // Two independent reads, so they go out together.
        let (local, index) = tokio::try_join!(
            self.one_value(Service::AlarmClock, "GetTimeNow", &[], "CurrentLocalTime"),
            self.one_value(Service::AlarmClock, "GetTimeZone", &[], "Index"),
        )?;
        let index = index.trim().parse().unwrap_or(-1);
        Ok((local, index))
    }

    /// Create an alarm, returning the id the household assigns it.
    ///
    /// Takes an [`Alarm`] with its `id` ignored, so the ten fields are named
    /// once rather than twice - the create and update argument lists are
    /// identical but for `ID` being an output here and an input there.
    pub async fn create_alarm(&self, alarm: &Alarm) -> Result<u32> {
        let volume = alarm.volume.to_string();
        let text = self
            .soap(
                Service::AlarmClock,
                "CreateAlarm",
                &alarm_args(alarm, &volume),
            )
            .await?;
        let doc = Document::parse(&text)?;
        text_of(&doc, "AssignedID")
            .and_then(|id| id.trim().parse().ok())
            .ok_or_else(|| anyhow!("CreateAlarm answered without an AssignedID: {text}"))
    }

    /// Write an alarm back whole.
    ///
    /// Every field goes, because the action requires it - see [`Alarm`]. Read
    /// one, change what you meant to change, hand it back.
    pub async fn update_alarm(&self, alarm: &Alarm) -> Result<()> {
        let id = alarm.id.to_string();
        let volume = alarm.volume.to_string();
        let mut args = vec![("ID", id.as_str())];
        args.extend(alarm_args(alarm, &volume));
        self.soap(Service::AlarmClock, "UpdateAlarm", &args).await?;
        Ok(())
    }

    pub async fn destroy_alarm(&self, id: u32) -> Result<()> {
        self.soap(
            Service::AlarmClock,
            "DestroyAlarm",
            &[("ID", &id.to_string())],
        )
        .await?;
        Ok(())
    }

    /// One element's text from an action's reply, empty when it is absent.
    ///
    /// The shape every On/Off getter here had written out longhand: send, parse,
    /// pull one tag - and the transport getters too, which differ only in
    /// carrying `InstanceID`. Sibling of `tone_number`, which is the same helper
    /// for the `i8` controls.
    async fn one_value(
        &self,
        service: Service,
        action: &str,
        args: &[(&str, &str)],
        tag: &str,
    ) -> Result<String> {
        let text = self.soap(service, action, args).await?;
        let doc = Document::parse(&text).with_context(|| format!("parsing {action} response"))?;
        Ok(text_of(&doc, tag).unwrap_or("").to_owned())
    }

    /// Set one of the On/Off toggles.
    ///
    /// Four actions across two services differ only in which service, which
    /// action and which argument name - so the difference lives in the callers'
    /// arguments and the envelope is built once. `set_trueplay` is deliberately
    /// not folded in: it writes `1`/`0`, which is a real difference.
    async fn set_on_off(&self, service: Service, action: &str, arg: &str, on: bool) -> Result<()> {
        self.soap(service, action, &[(arg, if on { "On" } else { "Off" })])
            .await?;
        Ok(())
    }

    /// A soundbar's TV-remote settings.
    ///
    /// Soundbar-only: a speaker with no TV input answers these with a UPnP
    /// fault, so callers gate on `HT_PLAYBACK` first, the way `eq` does for
    /// night mode and dialog.
    pub async fn remote_settings(&self) -> Result<RemoteSettings> {
        // Three independent reads, so three sequential round trips would be two
        // wasted waits. `tone()` below does the same for its four.
        let (feedback, repeater, configured) = tokio::try_join!(
            self.one_value(
                Service::HtControl,
                "GetLEDFeedbackState",
                &[],
                "LEDFeedbackState"
            ),
            self.one_value(
                Service::HtControl,
                "GetIRRepeaterState",
                &[],
                "CurrentIRRepeaterState"
            ),
            self.one_value(
                Service::HtControl,
                "IsRemoteConfigured",
                &[],
                "RemoteConfigured"
            ),
        )?;
        Ok(RemoteSettings {
            feedback: feedback.eq_ignore_ascii_case("On"),
            // Reported as the word rather than a bool: the service documents a
            // third value, `Disabled`, beside On and Off. A Beam refuses to be
            // *set* to it (UPnP 402), but nothing promises no player ever
            // reports it, and flattening an unknown third state to "off" would
            // be a lie about hardware nobody here has.
            repeater,
            configured: configured == "1",
        })
    }

    /// Whether the soundbar flashes its light to acknowledge the TV remote.
    ///
    /// **Note the argument is `LEDFeedbackState`, with no `Desired` prefix**,
    /// unlike [`Self::set_ir_repeater`] right below it and unlike every other
    /// setter here. That is Sonos's inconsistency, not a typo; sending
    /// `DesiredLEDFeedbackState` earns UPnP 402.
    ///
    /// Unlike the `DeviceProperties` toggles, this one *does* validate: a value
    /// that is not `On` or `Off` is refused rather than coerced.
    pub async fn set_led_feedback(&self, on: bool) -> Result<()> {
        self.set_on_off(
            Service::HtControl,
            "SetLEDFeedbackState",
            "LEDFeedbackState",
            on,
        )
        .await
    }

    /// Whether the soundbar passes TV-remote IR through to the TV behind it.
    ///
    /// The setting that matters when a soundbar sits in front of the TV's own
    /// IR receiver and swallows the signal.
    pub async fn set_ir_repeater(&self, on: bool) -> Result<()> {
        self.set_on_off(
            Service::HtControl,
            "SetIRRepeaterState",
            "DesiredIRRepeaterState",
            on,
        )
        .await
    }

    /// What a speaker calls itself, and the settings stored beside the name.
    ///
    /// Read before any rename, because [`Self::set_zone_attributes`] writes all
    /// of them at once and there is no way to change one alone.
    pub async fn zone_attributes(&self) -> Result<ZoneAttributes> {
        let text = self
            .soap(Service::DeviceProperties, "GetZoneAttributes", &[])
            .await?;
        let doc = Document::parse(&text).context("parsing GetZoneAttributes response")?;
        let field = |name: &str| text_of(&doc, name).unwrap_or("").to_owned();
        Ok(ZoneAttributes {
            name: field("CurrentZoneName"),
            icon: field("CurrentIcon"),
            configuration: field("CurrentConfiguration"),
            target_room_name: field("CurrentTargetRoomName"),
        })
    }

    /// Write a speaker's name and the settings stored with it.
    ///
    /// **Every field is written every time.** There is no
    /// change-just-the-name action, so anything not carried over from
    /// [`Self::zone_attributes`] is *erased* rather than left alone - passing a
    /// guessed icon silently replaces the room's real one, which is easy to do
    /// and invisible afterwards. That is why this takes the whole struct: it
    /// cannot be called without having read first.
    pub async fn set_zone_attributes(&self, attrs: &ZoneAttributes) -> Result<()> {
        self.soap(
            Service::DeviceProperties,
            "SetZoneAttributes",
            &[
                ("DesiredZoneName", &attrs.name),
                ("DesiredIcon", &attrs.icon),
                ("DesiredConfiguration", &attrs.configuration),
                ("DesiredTargetRoomName", &attrs.target_room_name),
            ],
        )
        .await?;
        Ok(())
    }

    /// Whether this speaker's status light is lit.
    ///
    /// Per speaker, like tone: `DeviceProperties` is a player service, and a
    /// room that is really four bonded speakers has four lights, of which this
    /// answers for the one addressed.
    pub async fn led(&self) -> Result<bool> {
        Ok(self
            .one_value(
                Service::DeviceProperties,
                "GetLEDState",
                &[],
                "CurrentLEDState",
            )
            .await?
            .eq_ignore_ascii_case("On"))
    }

    /// Turn this speaker's status light on or off.
    ///
    /// **The player does not validate this and the caller must.** Anything that
    /// is not exactly `Off` is taken as on - `DesiredLEDState=Maybe` was
    /// accepted with a success reply and lit the light - so a typo would
    /// silently mean "on" rather than failing. Hence a `bool` here and a parsed
    /// on/off at the CLI edge, never a passed-through string.
    pub async fn set_led(&self, on: bool) -> Result<()> {
        self.set_on_off(
            Service::DeviceProperties,
            "SetLEDState",
            "DesiredLEDState",
            on,
        )
        .await
    }

    /// Whether this speaker's touch controls are locked.
    ///
    /// `true` means locked - the buttons do nothing - which is the Sonos app's
    /// "Button Control" switch inverted, and worth naming carefully at every
    /// layer above this.
    pub async fn buttons_locked(&self) -> Result<bool> {
        Ok(self
            .one_value(
                Service::DeviceProperties,
                "GetButtonLockState",
                &[],
                "CurrentButtonLockState",
            )
            .await?
            .eq_ignore_ascii_case("On"))
    }

    /// Lock or unlock this speaker's touch controls.
    ///
    /// Unvalidated by the player in the same way [`Self::set_led`] is, and
    /// guarded the same way.
    pub async fn set_buttons_locked(&self, locked: bool) -> Result<()> {
        self.set_on_off(
            Service::DeviceProperties,
            "SetButtonLockState",
            "DesiredButtonLockState",
            locked,
        )
        .await
    }

    /// Slide this speaker's volume to `level` instead of jumping to it, and
    /// return how long the player says it will take.
    ///
    /// **Per speaker, and unavoidably so.** `GroupRenderingControl` publishes
    /// no ramp action at all - only `SetGroupVolume` and
    /// `SetRelativeGroupVolume` - so there is no such thing as ramping a group,
    /// and a caller must not pretend otherwise by ramping the coordinator and
    /// calling it the group.
    ///
    /// `SLEEP_TIMER_RAMP_TYPE` is the gentle one, and is the only one worth
    /// offering: measured on real hardware, 0 → 20 took about twelve seconds,
    /// climbing steadily. `ALARM_RAMP_TYPE` covers the same distance in roughly
    /// a third of that (it is built to wake someone, not to be pleasant), and
    /// `AUTOPLAY_RAMP_TYPE` answers `RampTime: 0` - it does not ramp at all.
    ///
    /// `ResetVolumeAfter`/`ProgramURI` are the ducking mechanism behind
    /// notifications and are deliberately left at "no": x2rock already ducks
    /// through `audioClip:1` (`chime`/`notify`), which does it better and does
    /// not leave a speaker stuck at the clip's level if the caller dies
    /// mid-ramp.
    ///
    /// The returned time is the player's own estimate and runs a little long -
    /// it predicted 16 seconds for a ramp that finished in about 12 - so it is
    /// reported as what the player said rather than as a promise.
    pub async fn ramp_to_volume(&self, level: u8) -> Result<Option<Duration>> {
        let text = self
            .soap(
                Service::RenderingControl,
                "RampToVolume",
                &[
                    ("InstanceID", "0"),
                    ("Channel", "Master"),
                    ("RampType", "SLEEP_TIMER_RAMP_TYPE"),
                    ("DesiredVolume", &level.to_string()),
                    ("ResetVolumeAfter", "0"),
                    ("ProgramURI", ""),
                ],
            )
            .await?;
        let doc = Document::parse(&text).context("parsing RampToVolume response")?;
        // `None` for absent or unparseable, never zero: zero is a *meaningful*
        // answer here - `AUTOPLAY_RAMP_TYPE` really does return 0, meaning "no
        // ramp" - so defaulting a missing value to it would report a ramp that
        // is still climbing as already finished.
        Ok(text_of(&doc, "RampTime")
            .and_then(|t| t.parse().ok())
            .map(Duration::from_secs))
    }

    /// The alarm currently sounding in this group, or `None` when none is.
    ///
    /// The only way to ask the question. `alarms` lists what is *scheduled*
    /// and says nothing about what is going off right now, and a firing alarm
    /// is otherwise indistinguishable from the room having been started by
    /// hand - which is exactly the confusion behind "why is this playing and
    /// why won't turning the alarm off stop it".
    ///
    /// **A player with no alarm running answers UPnP 800**, not an empty
    /// result, so the error is the answer rather than a failure. 800 is UPnP's
    /// undefined code and means whatever the action decided, which here is
    /// "nothing is running"; every other fault is still an error.
    ///
    /// **"Running" means the alarm's window is open, not that sound is coming
    /// out.** A snoozed alarm still answers here, with the same id - verified
    /// by snoozing a live one and asking again. That is what makes re-snoozing
    /// work, and it is why this must not be used to decide whether a room is
    /// audible; read the transport state for that.
    pub async fn running_alarm(&self) -> Result<Option<RunningAlarm>> {
        let text = match self
            .soap(
                Service::AvTransport,
                "GetRunningAlarmProperties",
                &[("InstanceID", "0")],
            )
            .await
        {
            Ok(text) => text,
            // 800 from this action means "no alarm is running" rather than a
            // failure. Matched on the typed code, so a transport error carrying
            // the digits 800 in an address cannot be read as "none running".
            Err(e) if Fault::of(&e).is_some_and(|f| f.upnp_code() == Some("800")) => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let doc = Document::parse(&text).context("parsing GetRunningAlarmProperties response")?;
        // An id of 0 is the player saying "no alarm" in the other shape it has
        // been seen to use, so it is folded into the same None.
        let id: u32 = text_of(&doc, "AlarmID")
            .and_then(|t| t.parse().ok())
            .unwrap_or(0);
        if id == 0 {
            return Ok(None);
        }
        Ok(Some(RunningAlarm { id }))
    }

    /// Silence the alarm that is sounding, for a while.
    ///
    /// The answer to the thing `alarm <id> off` cannot do: disarming an alarm
    /// stops it *scheduling* again, and removing it deletes it, but neither
    /// touches the one already playing - only this and `pause` do, and this is
    /// the one that brings it back.
    ///
    /// **A player with nothing running answers UPnP 701**, which its own
    /// message already glosses as "not available in this state" - the honest
    /// reading, so it is passed through rather than reworded.
    pub async fn snooze_alarm(&self, duration: Duration) -> Result<()> {
        self.soap(
            Service::AvTransport,
            "SnoozeAlarm",
            &[("InstanceID", "0"), ("Duration", &format_hms(duration))],
        )
        .await?;
        Ok(())
    }

    /// What is left on the group's sleep timer, or `None` when none is set.
    ///
    /// An unset timer answers with an **empty** duration rather than a zero,
    /// and the generation counter reads 0 - either is the signal, and the empty
    /// element is the one that cannot be confused with a timer about to fire.
    pub async fn sleep_timer(&self) -> Result<Option<Duration>> {
        let raw = self
            .one_value(
                Service::AvTransport,
                "GetRemainingSleepTimerDuration",
                &[("InstanceID", "0")],
                "RemainingSleepTimerDuration",
            )
            .await?;
        // An empty or blank duration does not parse, which is the `None`.
        Ok(parse_hms(&raw))
    }

    /// Arm the sleep timer, or cancel it with `None`.
    ///
    /// The duration goes on the wire as `HH:MM:SS` and nothing else: a bare
    /// count of seconds comes back UPnP 402. Cancelling is an **empty string**
    /// to the same action - there is no separate cancel, which is why this
    /// takes an `Option` rather than having a sibling.
    pub async fn set_sleep_timer(&self, after: Option<Duration>) -> Result<()> {
        let value = match after {
            Some(d) => format_hms(d),
            None => String::new(),
        };
        self.soap(
            Service::AvTransport,
            "ConfigureSleepTimer",
            &[("InstanceID", "0"), ("NewSleepTimerDuration", &value)],
        )
        .await?;
        Ok(())
    }

    /// Read the tone controls and the TruePlay state together.
    ///
    /// Four round trips because the service offers no combined read; they go
    /// out together rather than in sequence, since none depends on the others.
    pub async fn tone(&self) -> Result<Tone> {
        let (bass, treble, loudness, calibration) = tokio::try_join!(
            self.tone_number("GetBass", "CurrentBass"),
            self.tone_number("GetTreble", "CurrentTreble"),
            self.loudness(),
            self.calibration(),
        )?;
        let (trueplay, trueplay_available) = calibration;
        Ok(Tone {
            bass,
            treble,
            loudness,
            trueplay,
            trueplay_available,
        })
    }

    /// TruePlay's two booleans: applied, and available to apply.
    ///
    /// One call answers both, and the pair is the whole of what the speaker
    /// will say - there is no read for the curve itself, or for when or where
    /// it was measured.
    async fn calibration(&self) -> Result<(bool, bool)> {
        let text = self
            .soap(
                Service::RenderingControl,
                "GetRoomCalibrationStatus",
                &[("InstanceID", "0")],
            )
            .await?;
        let doc = Document::parse(&text)?;
        let flag = |tag: &str| text_of(&doc, tag).map(|v| v.trim() == "1");
        Ok((
            flag("RoomCalibrationEnabled").unwrap_or(false),
            flag("RoomCalibrationAvailable").unwrap_or(false),
        ))
    }

    pub async fn set_trueplay(&self, on: bool) -> Result<()> {
        self.soap(
            Service::RenderingControl,
            "SetRoomCalibrationStatus",
            &[("InstanceID", "0"), ("RoomCalibrationEnabled", bit(on))],
        )
        .await?;
        Ok(())
    }

    async fn tone_number(&self, action: &str, field: &str) -> Result<i8> {
        let text = self
            .soap(Service::RenderingControl, action, &[("InstanceID", "0")])
            .await?;
        level_in(&text, field)
    }

    /// Loudness alone takes a `Channel`, which the other two do not. The
    /// service description says so and the player enforces it: without it the
    /// call comes back a UPnP 402 (invalid args), which reads like a bad level
    /// rather than a missing field.
    async fn loudness(&self) -> Result<bool> {
        let text = self
            .soap(
                Service::RenderingControl,
                "GetLoudness",
                &[("InstanceID", "0"), ("Channel", "Master")],
            )
            .await?;
        loudness_in(&text)
    }

    pub async fn set_bass(&self, level: i8) -> Result<()> {
        self.set_tone("SetBass", "DesiredBass", level).await
    }

    pub async fn set_treble(&self, level: i8) -> Result<()> {
        self.set_tone("SetTreble", "DesiredTreble", level).await
    }

    async fn set_tone(&self, action: &str, field: &str, level: i8) -> Result<()> {
        if !TONE_RANGE.contains(&level) {
            bail!(
                "{level} is outside the {}..{} the player accepts",
                TONE_RANGE.start(),
                TONE_RANGE.end()
            );
        }
        self.soap(
            Service::RenderingControl,
            action,
            &[("InstanceID", "0"), (field, &level.to_string())],
        )
        .await?;
        Ok(())
    }

    pub async fn set_loudness(&self, on: bool) -> Result<()> {
        self.soap(
            Service::RenderingControl,
            "SetLoudness",
            &[
                ("InstanceID", "0"),
                ("Channel", "Master"),
                ("DesiredLoudness", bit(on)),
            ],
        )
        .await?;
        Ok(())
    }

    /// A numeric EQ setting: `SubGain`, `SurroundLevel`, `MusicSurroundLevel`
    /// (each -15..15), or a switch read as 0 or 1 (`SubEnable`,
    /// `SurroundEnable`). A soundbar's own, asked of the soundbar: the Sub and
    /// surrounds it is bonded to have none of their own to read.
    pub async fn eq_value(&self, eq_type: &str) -> Result<i32> {
        let text = self
            .soap(
                Service::RenderingControl,
                "GetEQ",
                &[("InstanceID", "0"), ("EQType", eq_type)],
            )
            .await?;
        eq_value_in(&text, eq_type)
    }

    /// Set a numeric EQ setting, as [`Self::eq_value`] reads it.
    pub async fn set_eq_value(&self, eq_type: &str, value: i32) -> Result<()> {
        let value = value.to_string();
        self.soap(
            Service::RenderingControl,
            "SetEQ",
            &[
                ("InstanceID", "0"),
                ("EQType", eq_type),
                ("DesiredValue", &value),
            ],
        )
        .await?;
        Ok(())
    }

    /// One of the extended-EQ toggles, over `SetEQ` - `NightMode` and
    /// `DialogLevel`, the soundbar settings the Control API reads but refuses to
    /// write (see docs/architecture.md).
    ///
    /// Boolean on the hardware here (0/1), and that is a statement about the
    /// hardware rather than about the field. `NightMode` really is a boolean;
    /// `DialogLevel` is documented as 1-4 on the devices that grade it, and on
    /// newer ones (Arc Ultra) the on/off half moves to a separate
    /// `SpeechEnhanceEnabled` type. A Beam does neither - it reads
    /// `DialogLevel: 1` with `SpeechEnhanceEnabled: 0` while dialog is on, and
    /// the Sonos app draws it as a plain toggle - so 0/1 is the right write
    /// here and an `on: bool` is the honest signature for it. Supporting a
    /// level means hardware nobody here has; see the `DialogLevel` section of
    /// docs/architecture.md before widening this. A
    /// soundbar accepts it; a non-soundbar answers UPnP 402, so callers gate on
    /// the TV-input capability first and this is the write once that holds.
    pub async fn set_eq(&self, eq_type: &str, on: bool) -> Result<()> {
        self.set_eq_value(eq_type, on.into()).await
    }

    /// One HTTP/1.1 POST, returning `(status, body)`.
    async fn post(&self, path: &str, soap_action: &str, body: &str) -> Result<(u16, String)> {
        // `SocketAddr` brackets an IPv6 address, which a URL needs.
        let url = format!("http://{}{path}", std::net::SocketAddr::new(self.ip, PORT));
        let action = format!("\"{soap_action}\"");
        http::post(
            &url,
            &[
                ("Content-Type", "text/xml; charset=\"utf-8\""),
                ("SOAPACTION", &action),
            ],
            body,
            TIMEOUT,
        )
        .await
    }

    /// Invoke one action and return the response envelope, with UPnP faults as errors.
    async fn soap(&self, service: Service, action: &str, args: &[(&str, &str)]) -> Result<String> {
        self.soap_at(service.entry(), action, args).await
    }

    /// [`Self::soap`] against a service named at runtime rather than by variant.
    ///
    /// The whole body of `soap` lives here so that `raw upnp` gets the same
    /// envelope, the same SOAPACTION header, the same escaping and - the part
    /// that matters - the same fault decoding, rather than a second
    /// nearly-identical path that drifts.
    async fn soap_at(
        &self,
        service: &ServiceEntry,
        action: &str,
        args: &[(&str, &str)],
    ) -> Result<String> {
        let mut params = String::new();
        for (name, value) in args {
            params.push_str(&format!("<{name}>{}</{name}>", xml_escape(value)));
        }
        let envelope = format!(
            r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:{action} xmlns:u="{urn}">{params}</u:{action}></s:Body></s:Envelope>"#,
            urn = service.urn
        );
        let soap_action = format!("{}#{action}", service.urn);
        let (status, text) = self.post(service.path, &soap_action, &envelope).await?;

        if status == 200 {
            return Ok(text);
        }
        if status == 403 {
            // A `Fault` and not a bare error: this *is* the player declining,
            // which is what `is_refusal` asks and what lets `play_item` and
            // `bookmark` degrade to the stream session - a pure Control API
            // path that keeps working on a household with UPnP switched off.
            // As a plain `bail!` it read as "could not reach the speaker" and
            // took both of those down with it.
            return Err(Fault {
                action: action.to_owned(),
                kind: FaultKind::UpnpDisabled,
                // Path verified against Sonos's own support article, which
                // puts it under the *Account* menu rather than Settings - the
                // wording this inherited sent people to the wrong menu. It is
                // on by default, so reaching this at all means someone turned
                // it off deliberately; note what else that switched off.
                detail: "UPnP is turned off for this household - turn it back \
                         on in the Sonos mobile app under Account > Privacy \
                         and Security > Connection Security > UPnP. It also \
                         switches off the macOS and Windows Sonos apps, which \
                         use the same protocol"
                    .to_owned(),
            }
            .into());
        }
        let doc = Document::parse(&text).ok();
        let code = doc
            .as_ref()
            .and_then(|d| text_of(d, "errorCode"))
            .unwrap_or("?");
        let detail = match code {
            "701" => "no media loaded or action not available in this state",
            "711" => "no such track in the queue",
            // 800 is UPnP's *undefined* error, so it means whatever the action
            // decided it means. It was glossed as "no such position in the
            // queue", which is only true of `Seek` and `ReorderTracks` - and
            // that gloss then narrated an `AddURIToQueue` refusal for a
            // percent-encoding bug and, later, for a live stream that simply
            // cannot be queued. A wrong explanation is worse than none, so this
            // says what the code actually is and lets the action name itself.
            "800" => "the player refused it, with no reason given",
            // 1028 is a queue that moved since the version we were given -
            // someone else editing it.
            "1028" => "the queue changed while this was in flight; try again",
            "402" => "invalid arguments",
            _ => doc
                .as_ref()
                .and_then(|d| text_of(d, "errorDescription"))
                .unwrap_or(""),
        };
        Err(Fault {
            action: action.to_owned(),
            kind: FaultKind::Action(code.to_owned()),
            detail: detail.to_owned(),
        }
        .into())
    }

    /// Invoke any action on any service, for `raw upnp`.
    ///
    /// Returns the response's out-arguments in the order the player listed
    /// them. Order rather than a map because some replies carry repeated names
    /// and because the order is itself information when the argument names are
    /// the thing being discovered.
    ///
    /// A UPnP fault comes back as an `Err` carrying the same decoded message
    /// every typed call would produce - the caller decides whether a refusal is
    /// a failure. For a probe it is a result, and `raw` prints it and exits 0.
    pub async fn raw_action(
        &self,
        service: &ServiceEntry,
        action: &str,
        args: &[(String, String)],
    ) -> Result<Vec<(String, String)>> {
        let borrowed: Vec<(&str, &str)> =
            args.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let text = self.soap_at(service, action, &borrowed).await?;
        let doc =
            Document::parse(&text).with_context(|| format!("parsing the {action} response"))?;
        // The envelope is Envelope > Body > <action>Response > out-args. Finding
        // the response element by suffix rather than by walking the namespaced
        // Body keeps this working whatever prefix the player chose.
        let response = doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name().ends_with("Response"));
        let Some(response) = response else {
            // An action with no out-arguments answers with an empty response
            // element, and some answer with none at all. Both are successes.
            return Ok(Vec::new());
        };
        Ok(response
            .children()
            .filter(|c| c.is_element())
            .map(|c| {
                (
                    c.tag_name().name().to_owned(),
                    c.text().unwrap_or("").to_owned(),
                )
            })
            .collect())
    }

    /// One page of a `Browse`: the total the container claims, its `UpdateID`,
    /// and the DIDL-Lite document, still to be parsed.
    ///
    /// The envelope is the same whatever is browsed; only the DIDL differs, so
    /// [`Self::queue`] and [`Self::browse_content`] share this and keep
    /// their own item parsers.
    async fn browse_page(
        &self,
        object_id: &str,
        start: u32,
        count: u32,
    ) -> Result<(u32, String, String)> {
        let text = self
            .soap(
                Service::ContentDirectory,
                "Browse",
                &[
                    ("ObjectID", object_id),
                    ("BrowseFlag", "BrowseDirectChildren"),
                    ("Filter", "*"),
                    ("StartingIndex", &start.to_string()),
                    ("RequestedCount", &count.to_string()),
                    ("SortCriteria", ""),
                ],
            )
            .await?;
        let envelope =
            Document::parse(&text).with_context(|| format!("parsing Browse of {object_id}"))?;
        let total = text_of(&envelope, "TotalMatches")
            .and_then(|t| t.parse().ok())
            .unwrap_or(0);
        let update_id = text_of(&envelope, "UpdateID").unwrap_or("0").to_owned();
        // The DIDL-Lite document is carried as escaped text; the parser has
        // already unescaped one layer, leaving XML to parse again. Nothing
        // there comes back as an empty <Result/>, which roxmltree reads as no
        // text at all - a list of none, not a parse error.
        let didl = text_of(&envelope, "Result").unwrap_or("").to_owned();
        Ok((total, update_id, didl))
    }

    /// One page of queue DIDL-Lite into items, with their queue positions and
    /// durations.
    fn queue_items_from_didl(&self, didl_text: &str) -> Result<Vec<QueueItem>> {
        let didl = Document::parse(didl_text).context("parsing queue DIDL-Lite")?;
        Ok(didl
            .descendants()
            .filter(|n| n.has_tag_name("item"))
            .map(|item| {
                let child = |name: &str| child_text(item, name).map(str::to_owned);
                let index = queue_row(item).unwrap_or(0);
                let duration = item
                    .children()
                    .find(|c| c.has_tag_name("res"))
                    .and_then(|r| r.attribute("duration"))
                    .and_then(parse_hms);
                QueueItem {
                    index,
                    title: clip(child("title").unwrap_or_default()),
                    artist: clip_opt(child("creator")),
                    album: clip_opt(child("album")),
                    duration,
                    art_url: clip_url(child("albumArtURI").map(|uri| self.absolute(&uri))),
                }
            })
            .collect())
    }

    /// Every row of a container, a page at a time, up to [`MAX_QUEUE_ITEMS`]:
    /// `parse` turns one page of DIDL-Lite into rows. Returns the rows with the
    /// total and `UpdateID` the first page reported.
    ///
    /// Pages are fetched one after another, not together: each asks from where
    /// the last one actually ended, which a player may put short of `PAGE`.
    async fn browse_all<T>(
        &self,
        object_id: &str,
        parse: impl Fn(&str) -> Result<Vec<T>>,
    ) -> Result<(Vec<T>, u32, String)> {
        let (total, update_id, mut didl_text) = self.browse_page(object_id, 0, PAGE).await?;
        let mut items = Vec::with_capacity(total.min(MAX_QUEUE_ITEMS) as usize);
        let mut start = 0;
        while total > 0 && !didl_text.trim().is_empty() {
            let page = parse(&didl_text)?;
            let got = page.len() as u32;
            items.extend(page);
            start += got;
            if got == 0 || start >= total || start >= MAX_QUEUE_ITEMS {
                break;
            }
            didl_text = self.browse_page(object_id, start, PAGE).await?.2;
        }
        Ok((items, total, update_id))
    }

    /// One slot of the queue, 1-based, without reading the rest: what plays
    /// before the current track, say. `None` past either end.
    pub async fn queue_item(&self, index: u32) -> Result<Option<QueueItem>> {
        if index == 0 {
            return Ok(None);
        }
        let (_, _, didl) = self.browse_page("Q:0", index - 1, 1).await?;
        Ok(self.queue_items_from_didl(&didl)?.into_iter().next())
    }

    /// The queue position, among the rows just `queued`, of the track with this
    /// id: the one nearest `near`, since a playlist can hold a song twice.
    /// `None` when no row within a page of it is that track.
    pub async fn row_of(&self, id: &str, near: u32, queued: &Enqueued) -> Result<Option<u32>> {
        // Nearly always right as it stands, and one row is quick to read; the
        // music waits for this.
        let (_, _, didl) = self.browse_page("Q:0", near - 1, 1).await?;
        if let Some(row) = nearest_row(&didl, id, near)? {
            return Ok(Some(row));
        }
        let from = near.saturating_sub(PAGE / 2).max(queued.first);
        let count = PAGE.min(queued.first + queued.added - from);
        let (_, _, didl) = self.browse_page("Q:0", from - 1, count).await?;
        nearest_row(&didl, id, near)
    }

    /// The whole queue, up to [`MAX_QUEUE_ITEMS`].
    pub async fn queue(&self) -> Result<Queue> {
        let (items, total, update_id) = self
            .browse_all("Q:0", |didl| self.queue_items_from_didl(didl))
            .await?;
        Ok(Queue {
            items,
            total,
            update_id,
        })
    }

    /// Every music service Sonos knows about, as the raw descriptor list.
    ///
    /// This is the whole catalogue, not the household's - there is no command
    /// for the second, and `musicServiceAccounts:1` only reports that the set
    /// has changed. Parsing belongs to `smapi`, which is what uses it.
    ///
    /// No credential: a player answers this to anyone on the LAN.
    ///
    /// Returns the descriptors and the list's version, which rides along in the
    /// same reply. The version is what makes caching honest: it is the same
    /// number `musicServiceAccounts:1` reports as `availableServicesVersion`
    /// when the set changes, so a cache can be checked against it rather than
    /// against a guessed expiry.
    pub async fn list_services(&self) -> Result<Services> {
        let text = self
            .soap(Service::MusicServices, "ListAvailableServices", &[])
            .await?;
        let envelope = Document::parse(&text).context("parsing ListAvailableServices")?;
        let descriptors = text_of(&envelope, "AvailableServiceDescriptorList")
            .map(str::to_string)
            .ok_or_else(|| anyhow!("no service descriptors in the reply"))?;
        let version = text_of(&envelope, "AvailableServiceListVersion")
            .unwrap_or_default()
            .to_string();
        // The type list is the other half of a service's identity: each entry is
        // `serviceId * 256 + type`, and the type is what a cdudn is built from.
        let types = text_of(&envelope, "AvailableServiceTypeList")
            .unwrap_or_default()
            .to_string();
        Ok(Services {
            descriptors,
            types,
            version,
        })
    }

    /// One page of DIDL-Lite into items. Split out from `browse_content` so the
    /// shape of what a player actually sends can be tested without one.
    fn items_from_didl(&self, didl_text: &str) -> Result<Vec<BrowseItem>> {
        let didl = Document::parse(didl_text)?;
        // Playlists come back as containers and favorites as items; both are
        // enqueued the same way.
        Ok(didl
            .descendants()
            .filter(|n| n.has_tag_name("item") || n.has_tag_name("container"))
            .map(|node| {
                let child = |name: &str| child_text(node, name);
                BrowseItem {
                    id: node.attribute("id").unwrap_or_default().to_owned(),
                    title: clip(child("title").unwrap_or_default().to_owned()),
                    uri: child("res").map(str::to_owned),
                    metadata: child("resMD").unwrap_or_default().to_owned(),
                    art_url: clip_url(child("albumArtURI").map(|uri| self.absolute(uri))),
                    // The marker, not the missing `res`: a real favorite whose
                    // content the service resolves can also arrive without one,
                    // and dropping those would lose things that do play.
                    shortcut: child("type").is_some_and(|t| t.eq_ignore_ascii_case("shortcut")),
                }
            })
            .collect())
    }

    /// Browse a container - `SQ:` for saved playlists, `FV:2` for favorites.
    ///
    /// Kept apart from [`Self::queue`] because the two want different
    /// things from the same DIDL: the queue needs positions and durations,
    /// this needs what it would take to enqueue the thing.
    pub async fn browse_content(&self, object_id: &str) -> Result<Vec<BrowseItem>> {
        let (items, _, _) = self
            .browse_all(object_id, |didl| {
                self.items_from_didl(didl)
                    .with_context(|| format!("parsing DIDL-Lite of {object_id}"))
            })
            .await?;
        Ok(items)
    }

    /// Put something in the queue, returning the queue's new length.
    ///
    /// `metadata` is the source item's `r:resMD` verbatim; empty is fine for a
    /// saved queue, which needs no service credential.
    pub async fn add_to_queue(&self, uri: &str, metadata: &str, next: bool) -> Result<Enqueued> {
        // "Next" is a position, not a flag: EnqueueAsNext on its own still
        // appends (verified), so the position has to be named outright. With
        // nothing playing the current track reads 0, which puts it at the
        // front - the only sensible reading of "next" from a standing start.
        // Only meaningful when the queue is the source: with a radio stream or a
        // service station playing, the AVTransport track number reads 1 and has
        // nothing to do with where the queue currently sits, so "next" would
        // land at position 2 of a queue nobody is playing. Append instead.
        let position = if next && self.playing_from_queue().await? {
            self.current_track().await? + 1
        } else {
            0
        };
        let text = self
            .soap(
                Service::AvTransport,
                "AddURIToQueue",
                &[
                    ("InstanceID", "0"),
                    ("EnqueuedURI", uri),
                    ("EnqueuedURIMetaData", metadata),
                    // 0 appends.
                    ("DesiredFirstTrackNumberEnqueued", &position.to_string()),
                    ("EnqueueAsNext", bit(next)),
                ],
            )
            .await?;
        Enqueued::parse(&text)
    }

    /// How many tracks the queue holds, without fetching them.
    pub async fn queue_len(&self) -> Result<u32> {
        Ok(self.browse_page("Q:0", 0, 1).await?.0)
    }

    /// The queue's current version, read cheaply.
    ///
    /// What a mutation quotes when its caller has no version of its own. A
    /// version read a moment ago always matches, so the player's stale-queue
    /// refusal can never fire on it; a caller acting on a list it showed
    /// someone passes the version that list was read at instead.
    pub async fn update_id(&self) -> Result<String> {
        Ok(self.browse_page("Q:0", 0, 1).await?.1)
    }

    /// The version a mutation quotes: `at`, the one the caller's list was read
    /// at, when it has one - so a queue someone else has changed since is
    /// refused with 1028 rather than edited by position - else a fresh read,
    /// which can only ever match.
    async fn quoted(&self, at: Option<&str>) -> Result<String> {
        match at {
            Some(at) => Ok(at.to_owned()),
            None => self.update_id().await,
        }
    }

    /// Drop one track, by its 1-based queue position. `at`: see [`Self::quoted`].
    pub async fn remove_track(&self, index: u32, at: Option<&str>) -> Result<()> {
        let update_id = self.quoted(at).await?;
        self.soap(
            Service::AvTransport,
            "RemoveTrackFromQueue",
            &[
                ("InstanceID", "0"),
                ("ObjectID", &format!("Q:0/{index}")),
                ("UpdateID", &update_id),
            ],
        )
        .await?;
        Ok(())
    }

    /// Drop `count` tracks from `start`. The player does the whole range itself,
    /// so a half-removed range is not a state this can leave behind.
    pub async fn remove_range(&self, start: u32, count: u32, at: Option<&str>) -> Result<()> {
        let update_id = self.quoted(at).await?;
        self.soap(
            Service::AvTransport,
            "RemoveTrackRangeFromQueue",
            &[
                ("InstanceID", "0"),
                ("UpdateID", &update_id),
                ("StartingIndex", &start.to_string()),
                ("NumberOfTracks", &count.to_string()),
            ],
        )
        .await?;
        Ok(())
    }

    /// Empty the queue. Sonos keeps no undo for this.
    pub async fn clear_queue(&self) -> Result<()> {
        self.soap(
            Service::AvTransport,
            "RemoveAllTracksFromQueue",
            &[("InstanceID", "0")],
        )
        .await?;
        Ok(())
    }

    /// Move the track at `from` so that it sits at `to`, both 1-based.
    pub async fn move_track(&self, from: u32, to: u32, at: Option<&str>) -> Result<()> {
        let update_id = self.quoted(at).await?;
        self.soap(
            Service::AvTransport,
            "ReorderTracksInQueue",
            &[
                ("InstanceID", "0"),
                ("StartingIndex", &from.to_string()),
                ("NumberOfTracks", "1"),
                ("InsertBefore", &insert_before(from, to).to_string()),
                ("UpdateID", &update_id),
            ],
        )
        .await?;
        Ok(())
    }

    /// Save the queue as a Sonos playlist, returning the id it was given.
    pub async fn save_queue(&self, title: &str) -> Result<String> {
        let text = self
            .soap(
                Service::AvTransport,
                "SaveQueue",
                &[
                    ("InstanceID", "0"),
                    ("Title", title),
                    // Empty means "a new playlist" rather than overwriting one.
                    ("ObjectID", ""),
                ],
            )
            .await?;
        let doc = Document::parse(&text).context("parsing SaveQueue response")?;
        Ok(text_of(&doc, "AssignedObjectID")
            .unwrap_or_default()
            .to_owned())
    }

    /// Save a Sonos favorite, answering its `FV:2/<n>` id, or `None` when the
    /// item already is one.
    ///
    /// **803 is "already a favorite"**, not a refusal (x2rocktv, office One SL,
    /// 2026-10-16): it answers for anything already in `FV:2`, under any title
    /// and any spelling of its URI, and the same request succeeds once that
    /// copy is gone. Every 803 that once read as "favorites cannot be created"
    /// was a copy of one already there.
    pub async fn create_favorite(&self, favorite: &NewFavorite<'_>) -> Result<Option<String>> {
        let elements = favorite_didl(favorite);
        let text = match self
            .soap(
                Service::ContentDirectory,
                "CreateObject",
                &[("ContainerID", "FV:2"), ("Elements", &elements)],
            )
            .await
        {
            Ok(text) => text,
            Err(e) if Fault::of(&e).and_then(Fault::upnp_code) == Some("803") => return Ok(None),
            Err(e) => return Err(e),
        };
        let doc = Document::parse(&text).context("parsing CreateObject response")?;
        match text_of(&doc, "ObjectID") {
            Some(id) if id.starts_with("FV:2/") => Ok(Some(id.to_owned())),
            _ => bail!(
                "the speaker did not confirm the save; check `x2rock favorites` before trying again"
            ),
        }
    }

    /// Delete a Sonos favorite by its `FV:2/<n>` id. `false` when it was
    /// already gone: `DestroyObject` answers 701 for one that no longer exists,
    /// and a favorite that is not there is as removed as one taken out.
    pub async fn destroy_favorite(&self, id: &str) -> Result<bool> {
        match self
            .soap(
                Service::ContentDirectory,
                "DestroyObject",
                &[("ObjectID", id)],
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(e) if Fault::of(&e).and_then(Fault::upnp_code) == Some("701") => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// How long the current track runs, when the player knows and the Control
    /// API does not.
    ///
    /// **This exists for one gap.** `now --json` takes its `duration_ms` from
    /// the Control API's track metadata, which carries none for a URI set
    /// straight on the transport - the path `stream_url` uses for a finite file
    /// (see [`Self::play_url_as_track`]). The player knows perfectly well:
    /// measured 2026-09-22 against a Deezer FLAC playing that way, the metadata
    /// reported no duration for the whole track while `GetPositionInfo` said
    /// `0:09:22` throughout. Waiting does not help; it is never filled in.
    ///
    /// `None` rather than zero for a live broadcast, which reports `0:00:00`
    /// and has no duration to report - and for `NOT_IMPLEMENTED`, which some
    /// players answer with instead.
    pub async fn track_duration(&self) -> Result<Option<Duration>> {
        let raw = self
            .one_value(
                Service::AvTransport,
                "GetPositionInfo",
                &[("InstanceID", "0")],
                "TrackDuration",
            )
            .await?;
        Ok(parse_hms(&raw).filter(|d| !d.is_zero()))
    }

    /// 1-based queue index of the current track; 0 when nothing is loaded.
    pub async fn current_track(&self) -> Result<u32> {
        let raw = self
            .one_value(
                Service::AvTransport,
                "GetPositionInfo",
                &[("InstanceID", "0")],
                "Track",
            )
            .await?;
        Ok(raw.parse().unwrap_or(0))
    }

    /// Whether the group is currently playing from its queue rather than, say, a
    /// radio stream or line-in.
    pub async fn playing_from_queue(&self) -> Result<bool> {
        Ok(self.current_uri().await?.starts_with("x-rincon-queue:"))
    }

    /// Make the coordinator's queue the current source.
    pub async fn use_queue(&self, coordinator_id: &str) -> Result<()> {
        self.set_transport_uri(&format!("x-rincon-queue:{coordinator_id}#0"), "")
            .await
    }

    /// Play one URL as a track: a finite file, with a duration and a seek
    /// table, rather than a broadcast that happens to be audio.
    ///
    /// **This exists because `loadStreamUrl` cannot do it.** The Control API's
    /// `playbackSession:1 loadStreamUrl` means *stream* in the strict sense,
    /// and a file handed to it is accepted, reported `PLAYING`, and sits at
    /// 0:00 forever with `TrackDuration` reading `0:00:00`. Measured against
    /// Deezer and TIDAL on 2026-09-19: the same signed FLAC URL, in the same
    /// room seconds apart, stalls through `loadStreamUrl` and plays through
    /// here - 0:00 → 0:05 → 0:11 against a known 9:22. Its `stationMetadata`
    /// `type` is not the lever either; `"track"` and the field omitted
    /// altogether both stall exactly as `"station"` does.
    ///
    /// The metadata is what the room displays. Without it a Sonos shows the
    /// URL's hostname, which is how `f-cdnt-stream.dzcdn.net` ended up as a
    /// now-playing title during the test that found this.
    ///
    /// `mime` is the file's type where its server said, declared in a `<res>`.
    /// **Without it the player guesses from the URL's extension**, which a
    /// signed CDN URL need not have: Bandcamp's ends `/mp3-v0/<id>?…`, and the
    /// player refused it with UPnP 714, illegal MIME type (2026-10-11), where
    /// Deezer's `.flac` and TIDAL's `/0.flac?…` had always been read correctly.
    pub async fn play_url_as_track(
        &self,
        url: &str,
        title: &str,
        mime: Option<&str>,
    ) -> Result<()> {
        let res = mime
            .map(|m| {
                format!(
                    r#"<res protocolInfo="http-get:*:{}:*">{}</res>"#,
                    xml_escape(m),
                    xml_escape(url)
                )
            })
            .unwrap_or_default();
        let didl = format!(
            concat!(
                r#"<DIDL-Lite xmlns:dc="http://purl.org/dc/elements/1.1/" "#,
                r#"xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" "#,
                r#"xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/">"#,
                r#"<item id="-1" parentID="-1" restricted="true">"#,
                "<dc:title>{title}</dc:title>",
                "<upnp:class>object.item.audioItem.musicTrack</upnp:class>",
                "{res}</item></DIDL-Lite>"
            ),
            title = xml_escape(title),
            res = res
        );
        self.set_transport_uri(url, &didl).await
    }

    /// Make a service's radio program the room's source, the way the Sonos app
    /// does - see `bookmarks::radio_uri`. Loads only; the caller plays it.
    pub async fn set_radio(&self, uri: &str, didl: &str) -> Result<()> {
        self.set_transport_uri(uri, didl).await
    }

    /// `SetAVTransportURI`: make `uri` the room's source, with its metadata.
    async fn set_transport_uri(&self, uri: &str, didl: &str) -> Result<()> {
        self.soap(
            Service::AvTransport,
            "SetAVTransportURI",
            &[
                ("InstanceID", "0"),
                ("CurrentURI", uri),
                ("CurrentURIMetaData", didl),
            ],
        )
        .await?;
        Ok(())
    }

    /// Point a soundbar at its TV input.
    ///
    /// The Control API cannot do this: its `loadLineIn` is for analog line-in
    /// and answers `ERROR_NOT_CAPABLE`, "player does not have line-in", on a
    /// Beam. The URI is the one the device itself reports as `CurrentURI` while
    /// on TV, and `spdif` covers HDMI-ARC as well as optical.
    ///
    /// `player_id` is the soundbar's own and `bar` its address; the call itself
    /// goes to whichever player coordinates its group, as all AVTransport calls
    /// do, so the two differ whenever a soundbar is a member rather than the
    /// coordinator.
    ///
    /// That case needs care. Switching the group to the soundbar's HDMI hands
    /// coordination to the soundbar, and the old coordinator stops coordinating
    /// before it answers this very request: the read waits out its timeout and
    /// reports a failure for something that plainly worked (verified - the group
    /// followed the TV while the CLI printed "timed out reading from ...").
    /// Addressing the soundbar instead would answer in milliseconds, but it
    /// means something else entirely - the soundbar leaves the group and takes
    /// the TV alone, rather than bringing the room with it (also verified). So
    /// the request stands as it is, and a lost answer is checked rather than
    /// believed.
    ///
    /// How long that check takes is set by the hardware, and it is not quick.
    /// Bringing up HDMI stalls AVTransport across the whole handoff: measured,
    /// both the soundbar and the old coordinator answer in ~10ms until 1.1s in,
    /// then answer nothing at all for twelve seconds, then come back at ~13.5s
    /// with the soundbar on `x-sonos-htastream:` and the old coordinator
    /// following it. There is no faster witness - an uninvolved player answers
    /// its topology in 30ms throughout but reports the old grouping for just as
    /// long. So this waits, because roughly fourteen seconds is what the switch
    /// costs, and reporting it sooner would only be guessing.
    ///
    /// Nothing is checked when the soundbar already coordinates: there is then
    /// no group to hand over, no stall, and no answer to lose.
    pub async fn use_tv_input(&self, player_id: &str, bar: IpAddr) -> Result<()> {
        // Bound rather than inlined: the future holds the URI by reference and
        // outlives the statement that builds it.
        let uri = format!("x-sonos-htastream:{player_id}:spdif");
        let call = self.set_transport_uri(&uri, "");

        // A soundbar that already coordinates hands nothing over, so its answer
        // is the answer and an error from it is a real one.
        if bar == self.ip {
            call.await?;
            return Ok(());
        }

        // Otherwise the handoff is certain, and so is losing the answer to it.
        // Waiting out the full read timeout only to ask the soundbar anyway
        // costs the caller twenty seconds for a switch that took four, so give
        // the reply a brief chance and then go and look.
        let refusal = match tokio::time::timeout(TV_HANDOFF, call).await {
            Ok(Ok(_)) => return Ok(()),
            // A refusal does arrive, and quickly. Hold it: it is the honest
            // thing to report if the soundbar turns out not to have switched.
            Ok(Err(e)) => Some(e),
            Err(_) => None,
        };

        let soundbar = Upnp::new(bar);
        let mut last = String::new();
        let deadline = tokio::time::Instant::now() + TV_BUDGET;
        while tokio::time::Instant::now() < deadline {
            // Bounded per ask, because the stall opens partway through and an
            // unbounded one would sit inside it rather than asking again.
            if let Ok(Ok(uri)) = tokio::time::timeout(TV_ASK, soundbar.current_uri()).await {
                if is_tv_stream(&uri) {
                    return Ok(());
                }
                last = uri;
            }
            tokio::time::sleep(TV_POLL).await;
        }
        Err(refusal.unwrap_or_else(|| {
            // Still following means the request was never acted on; anything
            // else means it was, and stopped somewhere short of the TV.
            if is_following(&last) {
                anyhow!("{bar} is still following its group; it did not take the TV input")
            } else {
                anyhow!("{bar} did not reach its TV input; it is on {last:?}")
            }
        }))
    }

    /// What this player is currently playing from: its own queue, a stream, its
    /// TV input, or the room it is following.
    async fn current_uri(&self) -> Result<String> {
        self.one_value(
            Service::AvTransport,
            "GetMediaInfo",
            &[("InstanceID", "0")],
            "CurrentURI",
        )
        .await
    }

    /// Jump to a 1-based queue position. Does not change the transport state.
    pub async fn seek_track(&self, index: u32) -> Result<()> {
        self.soap(
            Service::AvTransport,
            "Seek",
            &[
                ("InstanceID", "0"),
                ("Unit", "TRACK_NR"),
                ("Target", &index.to_string()),
            ],
        )
        .await?;
        Ok(())
    }

    /// Album art comes back as a path on the player; make it a URL.
    fn absolute(&self, uri: &str) -> String {
        if uri.starts_with("http://") || uri.starts_with("https://") {
            uri.to_owned()
        } else {
            format!("http://{}:{PORT}{uri}", self.ip)
        }
    }
}

/// The channels one player carries inside a bond, out of a channel map.
///
/// Both maps are the same shape - `UUID:CH[,CH];UUID:CH[,CH]` - though they are
/// spelled by different attributes: `ChannelMapSet` on a stereo pair,
/// `HTSatChanMapSet` on a home theatre. A player that is not named in the map
/// carries nothing, which is how an unbonded speaker reads.
fn channels_for(uuid: &str, map: &str) -> Vec<String> {
    map.split(';')
        .filter_map(|entry| entry.split_once(':'))
        .find(|(who, _)| *who == uuid)
        .map(|(_, chans)| {
            chans
                .split(',')
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Every player in a `<ZoneGroupState>` document, satellites included.
///
/// The satellites are the point. `getGroups` speaks in rooms and never mentions
/// the Sub or the surrounds behind one, nor the hidden half of a stereo pair, so
/// a household of eleven players looks like five. Here they all appear: a
/// `<Satellite>` is a home-theatre member, and a `ZoneGroupMember` carrying
/// `Invisible="1"` is the other half of a pair.
fn players_in(xml: &str) -> Result<Vec<SystemPlayer>> {
    let doc = Document::parse(xml)?;
    let mut out = Vec::new();
    for node in doc.descendants() {
        let tag = node.tag_name().name();
        let satellite = tag == "Satellite";
        if tag != "ZoneGroupMember" && !satellite {
            continue;
        }
        let attr = |name: &str| node.attribute(name).unwrap_or("");
        let uuid = attr("UUID");
        if uuid.is_empty() {
            continue;
        }
        // Either map may be present; a player is named in at most one.
        let map = match attr("HTSatChanMapSet") {
            "" => attr("ChannelMapSet"),
            ht => ht,
        };
        out.push(SystemPlayer {
            uuid: uuid.to_owned(),
            room: attr("ZoneName").to_owned(),
            // `Location` is where a player's own IP is published -
            // `http://192.168.86.26:1400/xml/device_description.xml`.
            ip: super::host_ip(attr("Location")),
            channels: channels_for(uuid, map),
            invisible: attr("Invisible") == "1",
            satellite,
            software_version: attr("SoftwareVersion").to_owned(),
            eth_link: attr("EthLink") == "1",
            connection_type: attr("ConnectionType").parse().ok(),
        });
    }
    // A satellite is also listed under the group it belongs to, so the same
    // UUID can arrive more than once - and nothing documents which mention
    // comes first, so "first wins" would be a bet on ordering rather than a
    // rule. The mention that knows the most wins instead: the `<Satellite>`
    // row carries the channel map, the satellite tag and the firmware where a
    // bare member row may carry none of them, and losing the map turns a Sub
    // into what prints as a room of its own.
    let knows = |p: &SystemPlayer| {
        u8::from(!p.channels.is_empty()) * 4
            + u8::from(p.satellite) * 2
            + u8::from(!p.software_version.is_empty())
    };
    let mut merged: Vec<SystemPlayer> = Vec::new();
    for candidate in out {
        match merged.iter_mut().find(|p| p.uuid == candidate.uuid) {
            None => merged.push(candidate),
            Some(kept) if knows(&candidate) > knows(kept) => *kept = candidate,
            Some(_) => {}
        }
    }
    Ok(merged)
}

/// An `<UpdateItem>` document, leaving `installed` for the caller to fill.
///
/// Empty is not an error: a player with nothing cached answers with an empty
/// element, which reads as up to date rather than as a failure.
fn update_item_in(xml: &str) -> Result<SoftwareUpdate> {
    let mut update = SoftwareUpdate {
        installed: String::new(),
        offered: None,
        download_bytes: 0,
        swgen: None,
        latest_swgen: None,
    };
    if xml.trim().is_empty() {
        return Ok(update);
    }
    let doc = Document::parse(xml)?;
    let Some(item) = doc
        .descendants()
        .find(|n| n.tag_name().name() == "UpdateItem")
    else {
        return Ok(update);
    };
    let attr = |name: &str| item.attribute(name).map(str::to_owned);
    update.offered = attr("Version");
    update.download_bytes = attr("DownloadSize")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    update.swgen = attr("Swgen");
    update.latest_swgen = attr("LatestSwgen");
    Ok(update)
}

/// The alarms in an `<Alarms>` document.
///
/// Split from the call because the document arrives escaped inside the reply
/// and is worth reading on its own - it is the one place every field of an
/// alarm appears at once.
fn alarms_in(xml: &str) -> Result<Vec<Alarm>> {
    let doc = Document::parse(xml)?;
    Ok(doc
        .descendants()
        .filter(|n| n.tag_name().name() == "Alarm")
        .filter_map(|n| {
            let attr = |name: &str| n.attribute(name).unwrap_or("").to_string();
            Some(Alarm {
                // An alarm with no usable id could not be addressed afterwards,
                // so it is dropped rather than listed as one nothing can act on.
                id: n.attribute("ID")?.parse().ok()?,
                start: attr("StartTime"),
                duration: attr("Duration"),
                recurrence: attr("Recurrence"),
                enabled: attr("Enabled") == "1",
                room_uuid: attr("RoomUUID"),
                program_uri: attr("ProgramURI"),
                program_metadata: attr("ProgramMetaData"),
                play_mode: attr("PlayMode"),
                volume: attr("Volume").parse().unwrap_or(0),
                include_linked_zones: attr("IncludeLinkedZones") == "1",
            })
        })
        .collect())
}

/// A tone level out of a `RenderingControl` reply.
fn level_in(text: &str, field: &str) -> Result<i8> {
    let doc = Document::parse(text)?;
    let raw = text_of(&doc, field).ok_or_else(|| anyhow!("no {field} in the reply: {text}"))?;
    raw.trim()
        .parse()
        .with_context(|| format!("{field} was {raw:?}, which is not a level"))
}

/// Loudness out of a `GetLoudness` reply.
///
/// The wire carries `1` and `0`, which `parse::<bool>()` rejects - it wants
/// "true"/"false" - so the comparison is written out rather than parsed.
fn loudness_in(text: &str) -> Result<bool> {
    let doc = Document::parse(text)?;
    let raw = text_of(&doc, "CurrentLoudness")
        .ok_or_else(|| anyhow!("no CurrentLoudness in the reply: {text}"))?;
    Ok(raw.trim() == "1")
}

/// Where an `AddURIToQueue` put what it was given.
///
/// **`first` is where to seek, not `length`.** One track lands at the end, so
/// the two agree and the length served for years. A container does not: an
/// album of ten appended to an empty queue answers `FirstTrackNumberEnqueued` 1
/// and `NewQueueLength` 10, and seeking to the length started the album on its
/// last track (found 2026-09-26, queueing an Apple Music album).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Enqueued {
    /// The queue position of the first track added, counting from 1.
    pub first: u32,
    pub added: u32,
    pub length: u32,
}

/// A queue row's position, which its id ends in: `Q:0/5`.
fn queue_row(item: roxmltree::Node) -> Option<u32> {
    item.attribute("id")?.rsplit('/').next()?.parse().ok()
}

/// See [`Upnp::row_of`].
fn nearest_row(didl: &str, id: &str, near: u32) -> Result<Option<u32>> {
    let didl = Document::parse(didl).context("parsing queue DIDL-Lite")?;
    Ok(didl
        .descendants()
        .filter(|n| n.has_tag_name("item"))
        .filter(|item| {
            child_text(*item, "res").is_some_and(|uri| crate::bookmarks::uri_is_of(uri, id))
        })
        .filter_map(queue_row)
        .min_by_key(|row| row.abs_diff(near)))
}

impl Enqueued {
    /// The queue position of the `n`th track added, 1-based, kept within what
    /// was added: a number past the end starts the last track added, never one
    /// that was queued before or after (issue #26).
    pub fn nth(&self, n: u32) -> u32 {
        self.first + n.clamp(1, self.added.max(1)) - 1
    }

    fn parse(text: &str) -> Result<Self> {
        let doc = Document::parse(text).context("parsing AddURIToQueue response")?;
        let number = |tag| text_of(&doc, tag).and_then(|n| n.parse::<u32>().ok());
        let length = number("NewQueueLength").unwrap_or(0);
        let added = number("NumTracksAdded").unwrap_or(1);
        // Derived only when the player leaves the field out, which none here
        // has been seen to do: whatever was added was appended, so it ends at
        // the length.
        let first = number("FirstTrackNumberEnqueued")
            .filter(|&n| n > 0)
            .unwrap_or_else(|| length.saturating_sub(added).saturating_add(1));
        Ok(Self {
            first,
            added,
            length,
        })
    }
}

/// A SOAP boolean argument.
fn bit(on: bool) -> &'static str {
    if on { "1" } else { "0" }
}

/// The ten fields `CreateAlarm` and `UpdateAlarm` share, in wire order.
fn alarm_args<'a>(alarm: &'a Alarm, volume: &'a str) -> [(&'static str, &'a str); 10] {
    [
        // Reported as StartTime, written as StartLocalTime.
        ("StartLocalTime", &alarm.start),
        ("Duration", &alarm.duration),
        ("Recurrence", &alarm.recurrence),
        ("Enabled", bit(alarm.enabled)),
        ("RoomUUID", &alarm.room_uuid),
        ("ProgramURI", &alarm.program_uri),
        ("ProgramMetaData", &alarm.program_metadata),
        ("PlayMode", &alarm.play_mode),
        ("Volume", volume),
        ("IncludeLinkedZones", bit(alarm.include_linked_zones)),
    ]
}

/// The URI a player reports while on its TV input. The player id in the middle
/// is the soundbar's own, so this recognises the input without naming a room.
fn is_tv_stream(uri: &str) -> bool {
    uri.starts_with("x-sonos-htastream:")
}

/// Whether a player is following another room rather than driving its own
/// transport. `x-rincon-queue:` is its own queue and is not following, which is
/// why the two prefixes have to be told apart rather than matched on `x-rincon`.
fn is_following(uri: &str) -> bool {
    uri.starts_with("x-rincon:")
}

fn insert_before(from: u32, to: u32) -> u32 {
    if to > from { to + 1 } else { to }
}

/// Every `(service id, account serial)` a list of items names in its URIs.
///
/// The household will not enumerate its accounts - `musicServiceAccounts:1` has
/// no read command and neither UPnP service offers one - so the serials have to
/// be read off content that happens to mention them. `FV:2` and `Q:0` are where
/// they turn up.
///
/// **This is not the household's account list, and must never be presented as
/// one.** A serial stays visible after its account is deleted, because deleting
/// an account does not rewrite a queue that names it; and an account that has
/// only ever played a station is absent, because a station never enters a
/// queue. Both were observed on one household within an hour. See "Household
/// registration is what playback needs" in docs/architecture.md.
pub fn serials_in(items: &[BrowseItem]) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    for item in items {
        for text in [item.uri.as_deref(), item.art_url.as_deref()]
            .into_iter()
            .flatten()
        {
            // Art URLs carry the same query percent-encoded, as the `u=`
            // parameter of `/getaa`, so one decode serves both shapes.
            let flat = http::urldecode(text);
            if let (Some(sid), Some(sn)) = (digits_after(&flat, "sid="), digits_after(&flat, "sn="))
            {
                out.insert((sid.to_string(), sn.to_string()));
            }
        }
    }
    out
}

/// The run of digits immediately after `key`, if there is one.
fn digits_after<'a>(hay: &'a str, key: &str) -> Option<&'a str> {
    let start = hay.find(key)? + key.len();
    let rest = &hay[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

/// A duration as the wire wants it: `HH:MM:SS`, zero-padded.
///
/// The inverse of [`parse_hms`], and the one place that formatting lives. It
/// was written out longhand three times - the sleep timer, `SnoozeAlarm` and
/// alarm creation - with two different spellings of the minutes field.
pub fn format_hms(d: Duration) -> String {
    let secs = d.as_secs();
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// `H:MM:SS` or `H:MM:SS.mmm`, as UPnP reports durations.
fn parse_hms(text: &str) -> Option<Duration> {
    let mut parts = text.split(':');
    let h: u64 = parts.next()?.parse().ok()?;
    let m: u64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    // Player-supplied text, and `f64::from_str` takes "NaN", "inf" and negatives
    // in its stride - each of which `Duration::from_secs_f64` panics on. Every
    // caller reads a `None` as "no duration", which is what those are.
    let whole = h.checked_mul(3600)?.checked_add(m.checked_mul(60)?)?;
    Duration::try_from_secs_f64(whole as f64 + s).ok()
}

/// `GetEQ`'s `CurrentValue`, as a number.
fn eq_value_in(text: &str, eq_type: &str) -> Result<i32> {
    let doc = Document::parse(text)?;
    text_of(&doc, "CurrentValue")
        .and_then(|v| v.trim().parse().ok())
        .ok_or_else(|| anyhow!("no {eq_type} value in the reply"))
}

#[cfg(test)]
mod tests {
    /// Synthetic: rows as a Deezer playlist's look, the player having left out
    /// the listing's second song, and with the first one in it twice.
    #[test]
    fn a_song_is_found_by_its_id_where_the_player_counts_differently() {
        let row = |n: u32, id: &str| {
            format!(
                "<item id=\"Q:0/{n}\"><res>x-sonos-http:tr-flac%3a{id}.flac?sid=2&amp;sn=10</res></item>"
            )
        };
        let didl = format!(
            "<DIDL-Lite>{}{}{}{}</DIDL-Lite>",
            row(5, "11"),
            row(6, "33"),
            row(7, "44"),
            row(8, "11")
        );
        let find = |id: &str, near| nearest_row(&didl, id, near).unwrap();
        // Third in the listing, so row 7 by its number; it is on row 6.
        assert_eq!(find("tr-flac:33", 7), Some(6));
        assert_eq!(find("tr-flac:11", 5), Some(5));
        assert_eq!(find("tr-flac:11", 8), Some(8));
        // The one left out, and an id that only begins another.
        assert_eq!(find("tr-flac:22", 6), None);
        assert_eq!(find("tr-flac:3", 6), None);
    }

    /// Captured off a Beam by x2rock for Android TV (its fixture `GetEQ.SubGain.xml`).
    #[test]
    fn a_numeric_eq_setting_reads_its_current_value() {
        let reply = include_str!("testdata/GetEQ.SubGain.xml");
        assert_eq!(eq_value_in(reply, "SubGain").unwrap(), 0);
        assert!(eq_value_in("<a/>", "SubGain").is_err());
    }

    use super::*;

    #[test]
    fn parse_review_reads_each_players_link_and_never_the_household_id() {
        // Synthetic `/support/review`: two players and a leading empty block.
        let players = parse_review(include_str!("testdata/review.xml")).unwrap();
        assert_eq!(players.len(), 2, "the ZPInfo-less opening block is skipped");

        let kitchen = &players[0];
        assert_eq!(kitchen.zone, "Test Kitchen");
        assert_eq!(kitchen.ports.len(), 1);
        assert!(kitchen.ports[0].up);
        assert_eq!(kitchen.ports[0].speed.as_deref(), Some("1000FD"));
        assert_eq!(
            kitchen
                .wireless
                .get("ConnectionTypeString")
                .map(String::as_str),
            Some("SonosNet (Ethernet)")
        );
        // Ordinary fields pass through; firmware and hardware are kept.
        assert_eq!(
            kitchen.info.get("SoftwareVersion").map(String::as_str),
            Some("97.1-80312")
        );
        assert_eq!(
            kitchen.info.get("IPAddress").map(String::as_str),
            Some("192.0.2.11")
        );

        // The second player is on WiFi with its wired port down.
        let den = &players[1];
        assert_eq!(den.zone, "Test Den");
        assert!(!den.ports[0].up);
        assert_eq!(
            den.wireless.get("WifiModeString").map(String::as_str),
            Some("STATION_MODE")
        );

        // The secrets and the noise never reach the parsed view.
        for player in &players {
            assert!(!player.info.contains_key("HouseholdControlID"));
            assert!(!player.info.contains_key("LocationId"));
            assert!(!player.info.contains_key("Copyright"));
        }
        // And nothing anywhere in the output carries the household id string.
        let dump = serde_json::to_string(&players).unwrap();
        assert!(
            !dump.contains("SYNTHETICsecret"),
            "household id leaked: {dump}"
        );
    }

    #[test]
    fn an_album_is_sought_from_its_first_track_not_the_queues_end() {
        let reply = |body: &str| {
            format!(
                "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body>\
                 <u:AddURIToQueueResponse xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\">{body}\
                 </u:AddURIToQueueResponse></s:Body></s:Envelope>"
            )
        };
        let album = Enqueued::parse(&reply(
            "<FirstTrackNumberEnqueued>2</FirstTrackNumberEnqueued>\
             <NumTracksAdded>10</NumTracksAdded><NewQueueLength>11</NewQueueLength>",
        ))
        .unwrap();
        assert_eq!(
            album,
            Enqueued {
                first: 2,
                added: 10,
                length: 11
            }
        );
        // With the position left out, what was added ends at the length.
        let bare = Enqueued::parse(&reply(
            "<NumTracksAdded>10</NumTracksAdded><NewQueueLength>11</NewQueueLength>",
        ))
        .unwrap();
        assert_eq!(bare.first, 2);
    }

    /// `play-item --track N` starts at the Nth row a playlist added, not at
    /// queue position N, and never outside what it added (issue #26): a
    /// two-track playlist behind three queued rows, the shape of the album
    /// reply above.
    #[test]
    fn a_chosen_track_is_counted_within_what_was_added() {
        let playlist = Enqueued {
            first: 4,
            added: 2,
            length: 5,
        };
        assert_eq!(playlist.nth(1), 4);
        assert_eq!(playlist.nth(2), 5);
        // Past the end: the last track added, not the row after it.
        assert_eq!(playlist.nth(9), 5);
        // Never before the first: 0 is not a track.
        assert_eq!(playlist.nth(0), 4);
    }

    #[test]
    fn a_mains_speaker_reports_no_battery_rather_than_an_error() {
        // Verbatim from a Beam on 97.1: HTTP 200, and an empty document. The
        // absent element is the whole signal, so this is the shape that must
        // not be read as a failure.
        let body = r#"<?xml version="1.0" ?>
            <?xml-stylesheet type="text/xsl" href="/xml/review.xsl"?><ZPSupportInfo></ZPSupportInfo>"#;
        assert_eq!(parse_battery(body), None);
    }

    #[test]
    fn a_portable_reports_its_pack() {
        let body = r#"<?xml version="1.0" ?><ZPSupportInfo><LocalBatteryStatus>
            <Data name="Health">GREEN</Data>
            <Data name="Level">83</Data>
            <Data name="Temperature">NORMAL</Data>
            <Data name="PowerSource">SONOS_CHARGING_RING</Data>
            </LocalBatteryStatus></ZPSupportInfo>"#;
        let battery = parse_battery(body).expect("a LocalBatteryStatus block is a battery");
        assert_eq!(battery.level, Some(83));
        assert_eq!(battery.health.as_deref(), Some("GREEN"));
        assert_eq!(battery.temperature.as_deref(), Some("NORMAL"));
        assert_eq!(battery.charging(), Some(true));

        // Running off the pack is the one power source that is not charging.
        let on_battery = r#"<ZPSupportInfo><LocalBatteryStatus>
            <Data name="Level">12</Data><Data name="PowerSource">BATTERY</Data>
            </LocalBatteryStatus></ZPSupportInfo>"#;
        assert_eq!(parse_battery(on_battery).unwrap().charging(), Some(false));
    }

    #[test]
    fn an_unhealthy_pack_is_passed_through_whatever_it_says() {
        // The case this command exists for. A word nobody has seen before must
        // reach the person rather than being flattened, and a missing Level
        // must not take the rest of the readout down with it.
        let body = r#"<ZPSupportInfo><LocalBatteryStatus>
            <Data name="Health">RED_NEEDS_SERVICE</Data>
            <Data name="Level"></Data>
            <Data name="Temperature">TOO_HOT_TO_CHARGE</Data>
            </LocalBatteryStatus></ZPSupportInfo>"#;
        let battery = parse_battery(body).expect("still a battery");
        assert_eq!(battery.level, None);
        assert_eq!(battery.health.as_deref(), Some("RED_NEEDS_SERVICE"));
        assert_eq!(battery.temperature.as_deref(), Some("TOO_HOT_TO_CHARGE"));
        assert_eq!(battery.charging(), None);
    }

    /// `Service::entry` panics for a variant the table does not name, so the
    /// panic is kept out of a release by walking every variant here. This is
    /// the test that makes the "written once" arrangement safe.
    #[test]
    fn every_typed_service_is_in_the_raw_table() {
        for (service, expected_name) in [
            (Service::AvTransport, "AVTransport"),
            (Service::ContentDirectory, "ContentDirectory"),
            (Service::MusicServices, "MusicServices"),
            (Service::AlarmClock, "AlarmClock"),
            (Service::ZoneGroupTopology, "ZoneGroupTopology"),
            (Service::RenderingControl, "RenderingControl"),
            (Service::DeviceProperties, "DeviceProperties"),
            (Service::HtControl, "HTControl"),
        ] {
            let entry = service.entry();
            assert_eq!(entry.name, expected_name);
            assert!(entry.path.starts_with('/'), "{}", entry.name);
            assert!(entry.urn.contains(":service:"), "{}", entry.name);
        }
    }

    /// The names are what a user types, so they are matched without regard to
    /// the capitalization the documentation happens to use.
    #[test]
    fn services_resolve_case_insensitively() {
        assert_eq!(service_entry("avtransport").unwrap().name, "AVTransport");
        assert_eq!(service_entry("HTCONTROL").unwrap().name, "HTControl");
        assert_eq!(
            service_entry("DeviceProperties").unwrap().path,
            "/DeviceProperties/Control"
        );
        assert!(service_entry("NotAService").is_none());
    }

    /// Two services are not `schemas-upnp-org`, and sending them under that URN
    /// gets a 401 that looks like a permissions problem rather than a typo.
    #[test]
    fn the_two_non_upnp_urns_are_preserved() {
        assert_eq!(
            service_entry("Queue").unwrap().urn,
            "urn:schemas-sonos-com:service:Queue:1"
        );
        assert_eq!(
            service_entry("QPlay").unwrap().urn,
            "urn:schemas-tencent-com:service:QPlay:1"
        );
    }

    /// A `ZoneGroupState` trimmed from the one an eleven-player household
    /// produced, 2026-09-05, keeping the attributes that decide anything: a
    /// home theatre with a Sub and two surrounds, a stereo pair whose right
    /// half is hidden, and a speaker bonded to nothing.
    ///
    /// `EthLink`/`ConnectionType` were added 2026-09-12 from the same
    /// household read live, and its shape is why they are worth having here:
    /// one Beam holds the only cable, so everything wireless is on SonosNet
    /// bridged through it. Note the stereo-pair halves report `2` like any
    /// ordinary speaker while the home-theatre satellites report `6` - bonding
    /// and link type are different questions.
    const TOPOLOGY: &str = r#"<ZoneGroups>
<ZoneGroup Coordinator="RINCON_BEAM" ID="RINCON_BEAM:1">
  <ZoneGroupMember UUID="RINCON_BEAM" EthLink="1" ConnectionType="1" Location="http://192.168.86.25:1400/xml/device_description.xml" ZoneName="Living Room" SoftwareVersion="96.1-79270" HTSatChanMapSet="RINCON_BEAM:LF,RF;RINCON_SUB:SW;RINCON_LS:LR;RINCON_RS:RR">
    <Satellite UUID="RINCON_SUB" EthLink="0" ConnectionType="6" Location="http://192.168.86.34:1400/xml/device_description.xml" ZoneName="Living Room" Invisible="1" SoftwareVersion="86.8-78270" HTSatChanMapSet="RINCON_BEAM:LF,RF;RINCON_SUB:SW"/>
    <Satellite UUID="RINCON_LS" EthLink="0" ConnectionType="6" Location="http://192.168.86.44:1400/xml/device_description.xml" ZoneName="Living Room" Invisible="1" SoftwareVersion="86.8-78270" HTSatChanMapSet="RINCON_BEAM:LF,RF;RINCON_LS:LR"/>
    <Satellite UUID="RINCON_RS" EthLink="0" ConnectionType="6" Location="http://192.168.86.39:1400/xml/device_description.xml" ZoneName="Living Room" Invisible="1" SoftwareVersion="86.8-78270" HTSatChanMapSet="RINCON_BEAM:LF,RF;RINCON_RS:RR"/>
  </ZoneGroupMember>
</ZoneGroup>
<ZoneGroup Coordinator="RINCON_PAIRL" ID="RINCON_PAIRL:2">
  <ZoneGroupMember UUID="RINCON_PAIRR" EthLink="0" ConnectionType="2" Location="http://192.168.86.28:1400/xml/device_description.xml" ZoneName="Dining Room" Invisible="1" SoftwareVersion="86.8-78270" ChannelMapSet="RINCON_PAIRL:LF,LF;RINCON_PAIRR:RF,RF"/>
  <ZoneGroupMember UUID="RINCON_PAIRL" EthLink="0" ConnectionType="2" Location="http://192.168.86.32:1400/xml/device_description.xml" ZoneName="Dining Room" SoftwareVersion="86.8-78270" ChannelMapSet="RINCON_PAIRL:LF,LF;RINCON_PAIRR:RF,RF"/>
</ZoneGroup>
<ZoneGroup Coordinator="RINCON_ONE" ID="RINCON_ONE:3">
  <ZoneGroupMember UUID="RINCON_ONE" EthLink="0" ConnectionType="2" Location="http://192.168.86.26:1400/xml/device_description.xml" ZoneName="Kitchen" SoftwareVersion="96.1-79270"/>
</ZoneGroup>
</ZoneGroups>"#;

    /// The whole point of reading the topology rather than `getGroups`: three
    /// rooms are seven speakers, and four of them are reachable no other way.
    #[test]
    fn the_topology_finds_the_players_that_rooms_hide() {
        let players = players_in(TOPOLOGY).unwrap();
        assert_eq!(players.len(), 7);
        let living: Vec<_> = players.iter().filter(|p| p.room == "Living Room").collect();
        assert_eq!(living.len(), 4);
        assert_eq!(
            players.iter().filter(|p| p.room == "Dining Room").count(),
            2
        );
        assert_eq!(players.iter().filter(|p| p.room == "Kitchen").count(), 1);

        // A satellite's own firmware is here and nowhere else, which is why
        // `update` - which walks rooms - cannot see one left behind.
        let sub = players.iter().find(|p| p.uuid == "RINCON_SUB").unwrap();
        assert_eq!(sub.software_version, "86.8-78270");
        assert!(sub.satellite);
        let beam = players.iter().find(|p| p.uuid == "RINCON_BEAM").unwrap();
        assert_eq!(beam.software_version, "96.1-79270");
        // The primary is not a satellite of itself, and the room can therefore
        // sit on two firmwares at once.
        assert!(!beam.satellite);
    }

    /// Which speaker holds the cable, and how everything else gets home - the
    /// question `system` could not answer before, and the one to ask first when
    /// a whole set of rooms drops out at once.
    #[test]
    fn the_topology_says_how_each_player_is_connected() {
        let players = players_in(TOPOLOGY).unwrap();
        let of = |uuid: &str| {
            let p = players.iter().find(|p| p.uuid == uuid).unwrap();
            (p.connection(), p.eth_link, p.connection_type)
        };

        // One cable in the household, and it is the Beam every wireless room
        // is bridged through.
        assert_eq!(of("RINCON_BEAM"), ("wired", true, Some(1)));
        assert_eq!(of("RINCON_ONE"), ("sonosnet", false, Some(2)));

        // Home-theatre satellites hold a private link to their primary.
        assert_eq!(of("RINCON_SUB"), ("satellite", false, Some(6)));
        assert_eq!(of("RINCON_LS"), ("satellite", false, Some(6)));

        // But a stereo-pair half is bonded and still on SonosNet: `satellite`
        // is a link, not a bond, and `bonded()` answers the other question.
        assert_eq!(of("RINCON_PAIRL"), ("sonosnet", false, Some(2)));
        assert_eq!(of("RINCON_PAIRR"), ("sonosnet", false, Some(2)));
        let pair = players.iter().find(|p| p.uuid == "RINCON_PAIRL").unwrap();
        assert!(
            pair.bonded(),
            "a pair half is bonded despite reading sonosnet"
        );

        // An unseen value stays unknown rather than being guessed at - a
        // speaker joined to home WiFi has never been observed here, so nothing
        // claims to know what it would report - and an absent attribute is not
        // zero.
        let odd = |attrs: &str| {
            players_in(&format!(
                r#"<ZoneGroups><ZoneGroup Coordinator="RINCON_X" ID="RINCON_X:1">
                <ZoneGroupMember UUID="RINCON_X" {attrs} ZoneName="Den"
                  Location="http://192.168.86.60:1400/xml/device_description.xml"/>
                </ZoneGroup></ZoneGroups>"#
            ))
            .unwrap()
        };
        let unseen = odd(r#"ConnectionType="9""#);
        assert_eq!(unseen[0].connection(), "unknown");
        assert_eq!(unseen[0].connection_type, Some(9));

        let absent = odd("");
        assert_eq!(absent[0].connection_type, None);
        assert_eq!(absent[0].connection(), "unknown");
        assert!(!absent[0].eth_link);
    }

    /// The labels the Sonos apps print, derived from the channel map because the
    /// same One SL is a left surround in one room and a whole speaker in another.
    #[test]
    fn a_bonded_player_is_labelled_the_way_the_apps_label_it() {
        let players = players_in(TOPOLOGY).unwrap();
        let role = |uuid: &str| {
            players
                .iter()
                .find(|p| p.uuid == uuid)
                .unwrap()
                .role()
                .unwrap_or("")
        };
        assert_eq!(role("RINCON_LS"), "LS");
        assert_eq!(role("RINCON_RS"), "RS");
        assert_eq!(role("RINCON_PAIRL"), "L");
        assert_eq!(role("RINCON_PAIRR"), "R");
        // No suffix for the Sub - its model name is already the word - nor for a
        // primary carrying both front channels, nor for a speaker bonded to
        // nothing at all.
        assert_eq!(role("RINCON_SUB"), "");
        assert_eq!(role("RINCON_BEAM"), "");
        assert_eq!(role("RINCON_ONE"), "");

        let one = players.iter().find(|p| p.uuid == "RINCON_ONE").unwrap();
        assert!(!one.bonded());
        assert!(
            players
                .iter()
                .find(|p| p.uuid == "RINCON_LS")
                .unwrap()
                .bonded()
        );
    }

    /// A pair half carries its own side twice (`LF,LF`) while a soundbar carries
    /// both sides (`LF,RF`) - the distinction the `L`/`R` labels rest on.
    #[test]
    fn a_channel_map_is_read_per_player() {
        let map = "RINCON_BEAM:LF,RF;RINCON_SUB:SW";
        assert_eq!(channels_for("RINCON_BEAM", map), ["LF", "RF"]);
        assert_eq!(channels_for("RINCON_SUB", map), ["SW"]);
        // A player the map does not name carries nothing, which is how an
        // unbonded speaker reads rather than an error.
        assert!(channels_for("RINCON_ELSEWHERE", map).is_empty());
        assert!(channels_for("RINCON_BEAM", "").is_empty());
    }

    /// Satellites are listed under their group as well as in their own right, so
    /// the same speaker arrives twice and must not be counted twice - and
    /// nothing documents which mention comes first, so the merge must not care.
    /// The bare mention carries no channel map, no satellite tag and no
    /// firmware; keeping it would print the Sub as a lone room primary and lose
    /// the one place a satellite's firmware is visible.
    #[test]
    fn a_player_named_twice_is_still_one_player_whichever_mention_comes_first() {
        let bare = r#"<ZoneGroup Coordinator="RINCON_SUB" ID="RINCON_SUB:9"><ZoneGroupMember UUID="RINCON_SUB" Location="http://192.168.86.34:1400/xml/device_description.xml" ZoneName="Living Room"/></ZoneGroup>"#;
        let poor_last = TOPOLOGY.replace("</ZoneGroups>", &format!("{bare}</ZoneGroups>"));
        let poor_first = TOPOLOGY.replace("<ZoneGroups>", &format!("<ZoneGroups>{bare}"));
        for doc in [poor_last, poor_first] {
            let players = players_in(&doc).unwrap();
            assert_eq!(players.len(), 7);
            let sub: Vec<_> = players.iter().filter(|p| p.uuid == "RINCON_SUB").collect();
            assert_eq!(sub.len(), 1);
            // The informative mention won, in both orders.
            assert!(sub[0].satellite);
            assert_eq!(sub[0].channels, ["SW"]);
            assert_eq!(sub[0].software_version, "86.8-78270");
        }
    }

    #[test]
    fn an_address_comes_off_the_location_url() {
        assert_eq!(
            crate::sonos::host_ip("http://192.168.86.26:1400/xml/device_description.xml")
                .map(|ip| ip.to_string()),
            Some("192.168.86.26".to_owned())
        );
        assert_eq!(crate::sonos::host_ip(""), None);
        assert_eq!(crate::sonos::host_ip("not a url"), None);
    }

    /// The apps print `18.7 (build 96179270)`; the build is the wire version
    /// with its punctuation removed rather than a field of its own.
    #[test]
    fn the_build_number_is_the_wire_version_without_punctuation() {
        let info = DeviceInfo {
            model_name: "Sonos One SL".into(),
            model_number: "S22".into(),
            serial: "48-A6-B8-18-D1-38:E".into(),
            sw_gen: "2".into(),
            display_version: "18.7".into(),
            software_version: "96.1-79270".into(),
            hardware_version: "1.28.1.6-1.1".into(),
            series_id: "A100".into(),
        };
        assert_eq!(info.build(), "96179270");
        assert_eq!(
            DeviceInfo {
                software_version: "86.8-78270".into(),
                ..info
            }
            .build(),
            "86878270"
        );
    }

    /// Replies captured off the Media Room speaker, 2026-09-04.
    const GET_BASS: &str = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:GetBassResponse xmlns:u="urn:schemas-upnp-org:service:RenderingControl:1"><CurrentBass>0</CurrentBass></u:GetBassResponse></s:Body></s:Envelope>"#;
    const GET_LOUDNESS: &str = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:GetLoudnessResponse xmlns:u="urn:schemas-upnp-org:service:RenderingControl:1"><CurrentLoudness>1</CurrentLoudness></u:GetLoudnessResponse></s:Body></s:Envelope>"#;

    /// The `UpdateItem` a One SL on 96.1-79270 produced, 2026-09-04.
    #[test]
    fn an_up_to_date_player_is_told_by_its_download_size() {
        let item = r#"<UpdateItem xmlns="urn:schemas-rinconnetworks-com:update-1-0" Type="Software" Version="96.1-79270" UpdateURL="http://update-firmware.sonos.com/firmware/Prod/96.1-79270-v18.7-4b07MiHfnw-RC-2/^96.1-79270" DownloadSize="0" ManifestURL="http://update.sonos.com/firmware/Prod/2026-Sonos-17-aiVIZ66IGK-GA-1/update.upm" Swgen="2" LatestSwgen="2" ManifestRevision="440de5db-d97a-4ee3-888e-4b98d5ab07a7"/>"#;
        let u = update_item_in(item).unwrap();
        assert_eq!(u.offered.as_deref(), Some("96.1-79270"));
        assert_eq!(u.swgen.as_deref(), Some("2"));
        assert_eq!(u.latest_swgen.as_deref(), Some("2"));
        // `DownloadSize` is the check rather than a version comparison: a
        // current player is offered *its own* version back, so comparing
        // strings would answer correctly by accident and wrongly the moment
        // Sonos offers the same version twice.
        assert_eq!(u.download_bytes, 0);
        assert!(u.up_to_date());

        // A pending update is the same shape with a size on it.
        let pending = item
            .replace(r#"DownloadSize="0""#, r#"DownloadSize="52428800""#)
            .replace(r#"Version="96.1-79270""#, r#"Version="97.0-80000""#);
        let u = update_item_in(&pending).unwrap();
        assert!(!u.up_to_date());
        assert_eq!(u.download_bytes, 52_428_800);
        assert_eq!(u.offered.as_deref(), Some("97.0-80000"));

        // Nothing cached reads as up to date, not as an error.
        let empty = update_item_in("").unwrap();
        assert!(empty.up_to_date());
        assert_eq!(empty.offered, None);
    }

    /// The `<Alarms>` document as the player produced it, 2026-09-04.
    #[test]
    fn an_alarm_is_read_out_of_the_escaped_list() {
        let list = r#"<Alarms><Alarm ID="1" StartTime="07:00:00" Duration="00:15:00" Recurrence="ON_13" Enabled="0" RoomUUID="RINCON_48A6B81853E001400" ProgramURI="x-rincon-buzzer:0" ProgramMetaData="" PlayMode="NORMAL" Volume="10" IncludeLinkedZones="0"/></Alarms>"#;
        let alarms = alarms_in(list).unwrap();
        assert_eq!(alarms.len(), 1);
        let a = &alarms[0];
        assert_eq!(a.id, 1);
        // Reported as StartTime; written back as StartLocalTime. Same field,
        // two names, and only the write side uses the longer one.
        assert_eq!(a.start, "07:00:00");
        assert_eq!(a.duration_ms(), Some(900_000));
        // `ON_13` is a day bitmap the service accepts although its own
        // description lists only ONCE/WEEKDAYS/WEEKENDS/DAILY, so it is carried
        // through rather than validated against that list.
        assert_eq!(a.recurrence, "ON_13");
        assert!(!a.enabled);
        assert_eq!(a.volume, 10);
        assert_eq!(a.program(), "chime");

        // An empty list is empty, not an error.
        assert!(alarms_in("<Alarms></Alarms>").unwrap().is_empty());
        // An entry with no id cannot be addressed later, so it is dropped.
        assert!(
            alarms_in(r#"<Alarms><Alarm StartTime="07:00:00"/></Alarms>"#)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_tone_level_is_read_out_of_the_reply_signed() {
        assert_eq!(level_in(GET_BASS, "CurrentBass").unwrap(), 0);
        // The signed half is the one worth pinning: the state variable is `i2`
        // over -10..10, so a cut at zero would silently lose everything below
        // flat - and "less bass" is the whole reason to reach for this.
        assert_eq!(
            level_in(&GET_BASS.replace(">0<", ">-7<"), "CurrentBass").unwrap(),
            -7
        );
        // A field that is not there is an error naming it, not a quiet 0: a
        // flat EQ and an unanswered question must not read the same.
        assert!(level_in(GET_BASS, "CurrentTreble").is_err());
    }

    #[test]
    fn loudness_reads_the_wires_one_rather_than_the_word_true() {
        assert!(loudness_in(GET_LOUDNESS).unwrap());
        assert!(!loudness_in(&GET_LOUDNESS.replace(">1<", ">0<")).unwrap());
        assert!(loudness_in(GET_BASS).is_err(), "wrong reply, not a false");
    }

    #[test]
    fn hms_parses_upnp_durations() {
        assert_eq!(parse_hms("0:02:56"), Some(Duration::from_secs(176)));
        assert_eq!(parse_hms("1:00:00"), Some(Duration::from_secs(3600)));
        assert_eq!(parse_hms("0:00:01.500"), Some(Duration::from_millis(1500)));
        assert_eq!(parse_hms("NOT_IMPLEMENTED"), None);
        assert_eq!(parse_hms("1:2:3:4"), None);
        // Accepted by the float parser, refused here rather than panicking.
        for text in ["0:00:NaN", "0:00:inf", "0:00:-1", "0:00:1e300"] {
            assert_eq!(parse_hms(text), None, "{text}");
        }
    }

    #[test]
    fn the_tv_input_is_told_apart_from_every_other_source() {
        assert!(is_tv_stream(
            "x-sonos-htastream:RINCON_48A6B830668701400:spdif"
        ));
        // A room following a group's queue, and a radio stream: neither is TV,
        // and both are what a soundbar reports the rest of the time.
        assert!(!is_tv_stream("x-rincon-queue:RINCON_48A6B818D13801400#0"));
        assert!(!is_tv_stream("x-sonosapi-stream:s24940?sid=254&flags=8"));
        assert!(!is_tv_stream(""));
    }

    #[test]
    fn following_a_room_is_told_apart_from_driving_a_queue() {
        // The prefixes differ by one character before the colon, and the
        // difference is the whole confirmation that a soundbar took the handoff.
        assert!(is_following("x-rincon:RINCON_48A6B818D13801400"));
        assert!(!is_following("x-rincon-queue:RINCON_48A6B830668701400#0"));
        assert!(!is_following(
            "x-sonos-htastream:RINCON_48A6B830668701400:spdif"
        ));
        assert!(!is_following(""));
    }

    #[test]
    fn moving_down_accounts_for_the_gap_left_behind() {
        // 2 -> 5: by the time it is inserted, tracks 3-5 have shifted up one,
        // so landing after the old 5 means inserting before 6.
        assert_eq!(insert_before(2, 5), 6);
        // 5 -> 2: nothing before 2 has moved, so it inserts where it says.
        assert_eq!(insert_before(5, 2), 2);
        // Staying put is not a move, and must not drift.
        assert_eq!(insert_before(3, 3), 3);
    }

    #[test]
    fn a_service_shortcut_is_told_apart_from_a_favorite() {
        // Straight from this household: FV:2 carries Sonos Radio's navigation
        // entries beside real favorites. They have an empty <res>, so they can
        // be neither enqueued nor played, and the Sonos app does not show them
        // as favorites either.
        let didl = r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/"
              xmlns:dc="http://purl.org/dc/elements/1.1/"
              xmlns:r="urn:schemas-rinconnetworks-com:metadata-1-0/">
            <item id="FV:2/0"><dc:title>Trending Now</dc:title><res></res>
              <r:type>shortcut</r:type></item>
            <item id="FV:2/9"><dc:title>Real Favorite</dc:title>
              <res>x-sonosapi-stream:s24940</res><r:type>instantPlay</r:type></item>
            <item id="FV:2/8"><dc:title>No Type At All</dc:title>
              <res>x-sonosapi-stream:s111</res></item>
          </DIDL-Lite>"#;
        let items = Upnp::new("127.0.0.1".parse().unwrap())
            .items_from_didl(didl)
            .unwrap();
        assert_eq!(
            items.len(),
            3,
            "parsing keeps everything; filtering is the caller's"
        );
        assert!(items[0].shortcut, "marked shortcut");
        assert!(!items[1].shortcut, "a real favorite with a type of its own");
        assert!(!items[2].shortcut, "no r:type is not a shortcut");
        // An empty <res> parses as no text at all, so `uri` is None rather than
        // Some(""). Worth pinning: it means `uri.is_none()` cannot distinguish a
        // shortcut from a favorite the service resolves, which is exactly why
        // the r:type marker is what decides.
        assert!(items[0].uri.is_none());
    }

    #[test]
    fn a_favorite_names_its_service_object_with_or_without_a_uri() {
        // The two shapes x2rocktv recorded on 2026-10-16: an instantPlay
        // favorite saved over UPnP (from its captured CreateObject reply), and
        // a shortcut the Sonos app wrote for a TIDAL album (rebuilt from the
        // ids in its notes; synthetic otherwise).
        let didl = r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/"
              xmlns:dc="http://purl.org/dc/elements/1.1/"
              xmlns:r="urn:schemas-rinconnetworks-com:metadata-1-0/">
            <item id="FV:2/18"><dc:title>Sammakka</dc:title>
              <res protocolInfo="x-sonosapi-hls-static:*:*:*">x-sonosapi-hls-static:TRACK_NEW%3A-sJuFNFc?sid=164&amp;flags=65544&amp;sn=13</res>
              <r:type>instantPlay</r:type>
              <r:resMD>&lt;DIDL-Lite xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/"&gt;&lt;item id="00032020TRACK_NEW%3A-sJuFNFc" parentID="-1" restricted="true"&gt;&lt;dc:title&gt;Sammakka&lt;/dc:title&gt;&lt;upnp:class&gt;object.item.audioItem.musicTrack&lt;/upnp:class&gt;&lt;desc id="cdudn" nameSpace="urn:schemas-rinconnetworks-com:metadata-1-0/"&gt;SA_RINCON41991_X_#Svc41991-acdaed4d-Token&lt;/desc&gt;&lt;/item&gt;&lt;/DIDL-Lite&gt;</r:resMD></item>
            <item id="FV:2/19"><dc:title>Kind Of Blue (Legacy Edition)</dc:title><res></res>
              <r:type>shortcut</r:type>
              <r:resMD>&lt;DIDL-Lite xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/"&gt;&lt;container id="10082064album__UNENCODED_SLASH__2178485" parentID="-1" restricted="true"&gt;&lt;dc:title&gt;Kind Of Blue&lt;/dc:title&gt;&lt;upnp:class&gt;object.container.album.musicAlbum&lt;/upnp:class&gt;&lt;desc id="cdudn" nameSpace="urn:schemas-rinconnetworks-com:metadata-1-0/"&gt;SA_RINCON44551_X_#Svc44551-0-Token&lt;/desc&gt;&lt;/container&gt;&lt;/DIDL-Lite&gt;</r:resMD></item>
            <item id="FV:2/0"><dc:title>Trending Now</dc:title><res></res>
              <r:type>shortcut</r:type></item>
          </DIDL-Lite>"#;
        let items = Upnp::new("127.0.0.1".parse().unwrap())
            .items_from_didl(didl)
            .unwrap();
        // Saavn's type 41991 is service 164, as the URI's own sid says.
        assert_eq!(
            items[0].service_object(),
            Some(("164".into(), "TRACK_NEW:-sJuFNFc".into()))
        );
        assert_eq!(
            items[1].service_object(),
            Some(("174".into(), "album/2178485".into()))
        );
        assert_eq!(
            items[2].service_object(),
            None,
            "a menu entry names nothing"
        );
    }

    #[test]
    fn a_favorite_is_saved_as_its_queue_item_under_a_favorite_wrapper() {
        let inner = r#"<DIDL-Lite><item id="00032020a%3Ab"><dc:title>A &amp; B</dc:title></item></DIDL-Lite>"#;
        let didl = favorite_didl(&NewFavorite {
            title: "A & B",
            uri: "x-sonosapi-hls-static:00032020a%3Ab?sid=164&flags=65544&sn=13",
            metadata: inner,
            art_url: Some("https://art.example/a.jpg"),
            service_name: Some("Saavn"),
        });
        let doc = Document::parse(&didl).expect("well-formed");
        let item = doc.descendants().find(|n| n.has_tag_name("item")).unwrap();
        assert_eq!(item.attribute("parentID"), Some("FV:2"));
        assert_eq!(text_of(&doc, "title"), Some("A & B"));
        assert_eq!(text_of(&doc, "class"), Some("object.item.sonos-favorite"));
        assert_eq!(text_of(&doc, "type"), Some("instantPlay"));
        assert_eq!(text_of(&doc, "description"), Some("Saavn"));
        let res = doc.descendants().find(|n| n.has_tag_name("res")).unwrap();
        assert_eq!(
            res.attribute("protocolInfo"),
            Some("x-sonosapi-hls-static:*:*:*")
        );
        assert_eq!(
            res.text(),
            Some("x-sonosapi-hls-static:00032020a%3Ab?sid=164&flags=65544&sn=13")
        );
        // Escaped once here and once more by the SOAP envelope, so the item's
        // own DIDL arrives as text and comes back out whole.
        assert_eq!(text_of(&doc, "resMD"), Some(inner));
    }

    fn item(uri: Option<&str>, art: Option<&str>) -> BrowseItem {
        BrowseItem {
            id: "Q:0/1".into(),
            title: "t".into(),
            uri: uri.map(str::to_string),
            metadata: String::new(),
            art_url: art.map(str::to_string),
            shortcut: false,
        }
    }

    #[test]
    fn serials_come_off_plain_and_percent_encoded_urls() {
        // A queue item's own URI, and the art URL that wraps the same query
        // percent-encoded - both seen on this household.
        let items = [
            item(Some("x-sonos-http:podcast.mp3?sid=6&flags=8&sn=15"), None),
            item(
                None,
                Some(
                    "/getaa?s=1&u=x-sonosapi-hls-static%3acloudcast%3fsid%3d181%26flags%3d8232%26sn%3d17",
                ),
            ),
        ];
        let got = serials_in(&items);
        assert!(got.contains(&("6".to_string(), "15".to_string())));
        assert!(got.contains(&("181".to_string(), "17".to_string())));
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn one_service_can_hold_several_serials() {
        // sid 6 held sn_5 and sn_15 at once, which is the whole reason this
        // returns pairs rather than a map keyed by service.
        let items = [
            item(Some("x:a?sid=6&sn=5"), None),
            item(Some("x:b?sid=6&sn=15"), None),
        ];
        assert_eq!(serials_in(&items).len(), 2);
    }

    #[test]
    fn items_naming_no_account_are_skipped() {
        let items = [
            item(Some("x-rincon-queue:RINCON_1#0"), None),
            item(Some("x:c?sid=333"), None),
            item(None, None),
        ];
        assert!(serials_in(&items).is_empty());
    }
}
