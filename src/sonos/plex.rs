//! Plex account linking, and why it does not go through SMAPI.
//!
//! Plex's SMAPI endpoint (`https://sonos.plex.tv/v2.2/soap`) implements the
//! content half of the protocol - `search`, `getMetadata`, `getMediaURI` - and
//! honours a **plain Plex account token** as the `loginToken/token` in the
//! credentials header (verified 2026-08-31: a search over it returned the track
//! the household was playing at that moment). Its *link* half is dead, though:
//! `getAppLink` answers `Server.ServiceUnknownError` and `getDeviceLinkCode`
//! answers `Client.AuthTokenExpired`, whatever the credentials header carries -
//! with or without a `loginToken`, a `deviceId`, or the extra WSDL fields.
//!
//! So the token comes from Plex directly, through the PIN flow Plex publishes
//! for any client (`plex.tv/api/v2/pins` - the same flow every third-party Plex
//! app uses): mint a pin, send the person to a browser page that claims it, and
//! poll the pin until it carries the account's token. The shape is exactly a
//! SMAPI device link - regUrl, code, poll - which is why `x2rock link Plex`
//! looks identical to any other link from the outside.
//!
//! This is the first service-specific auth path in x2rock. It earns the
//! exception by being the service's own published flow, not a scraped one, and
//! the token it mints is visible and revocable on the account's device list at
//! plex.tv.

use std::borrow::Cow;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use roxmltree::Document;

use super::http;

/// Plex's id in the Sonos service catalogue. Stable where the name is not,
/// which is the rule credentials are keyed by.
pub const SERVICE_ID: &str = "212";

/// plex.tv answers fast, but it is an internet service like any SMAPI one and
/// gets the same budget.
const TIMEOUT: Duration = Duration::from_secs(6);

/// A pin waiting to be claimed in a browser.
#[derive(Debug, Clone)]
pub struct Pin {
    id: u64,
    code: String,
    /// The client identifier the pin was minted under. The poll must present
    /// the same one, and the token ends up filed under it on the account's
    /// device list.
    client: String,
}

/// The identifier this machine links as. Stable so that re-linking replaces
/// the device entry on the Plex account instead of growing a new one each time.
fn client_identifier() -> String {
    let host = std::fs::read_to_string("/etc/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_default();
    match host.is_empty() {
        true => "x2rock".to_string(),
        false => format!("x2rock-{host}"),
    }
}

/// Mint a pin. Returns the pin to poll and the URL to put in front of the
/// person - `app.plex.tv/auth` with the code embedded, so logging in is the
/// whole interaction and nothing has to be typed.
pub async fn pin() -> Result<(Pin, String)> {
    let client = client_identifier();
    // `strong=true` asks for a code that can ride in the auth URL; the weak
    // four-character kind is for typing into plex.tv/link, which would put a
    // transcription step in a flow that does not need one. The X-Plex fields
    // travel as query parameters, which plex.tv accepts everywhere it accepts
    // the headers.
    let path = format!(
        "/api/v2/pins?strong=true&X-Plex-Product=x2rock&X-Plex-Client-Identifier={}",
        http::urlencode(&client)
    );
    let (status, body) = http::post(&format!("https://plex.tv{path}"), &[], "", TIMEOUT).await?;
    if status != 201 && status != 200 {
        bail!("plex.tv refused to mint a link pin: HTTP {status}");
    }
    let (id, code, _) = parse_pin(&body)?;
    let url = format!(
        "https://app.plex.tv/auth#?clientID={}&code={}&context%5Bdevice%5D%5Bproduct%5D=x2rock",
        http::urlencode(&client),
        http::urlencode(&code)
    );
    Ok((Pin { id, code, client }, url))
}

/// Ask whether the pin has been claimed. `Ok(None)` is *pending*, exactly like
/// `smapi::device_auth_token`: the reply is well-formed and simply carries no
/// token until the person finishes in the browser.
pub async fn poll(pin: &Pin) -> Result<Option<String>> {
    let url = format!(
        "https://plex.tv/api/v2/pins/{}?code={}&X-Plex-Client-Identifier={}",
        pin.id,
        http::urlencode(&pin.code),
        http::urlencode(&pin.client)
    );
    let (status, body) = http::get(&url, TIMEOUT).await?;
    // An expired or foreign pin is a 404; anything else unexpected is worth
    // showing rather than polling through.
    if status == 404 {
        bail!("the Plex link pin expired before it was claimed");
    }
    if status != 200 {
        bail!("plex.tv answered HTTP {status} while waiting for the link");
    }
    let (_, _, token) = parse_pin(&body)?;
    Ok(token)
}

/// Read `(id, code, authToken)` out of a pin document. plex.tv answers XML by
/// default - one `<pin>` element with everything as attributes - and an empty
/// `authToken` means unclaimed, not missing.
fn parse_pin(body: &str) -> Result<(u64, String, Option<String>)> {
    let doc = Document::parse(body).context("parsing plex.tv pin response")?;
    let pin = doc
        .descendants()
        .find(|n| n.has_tag_name("pin"))
        .ok_or_else(|| anyhow!("plex.tv answered without a pin element"))?;
    let id = pin
        .attribute("id")
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| anyhow!("plex.tv pin carries no id"))?;
    let code = pin
        .attribute("code")
        .map(str::to_string)
        .ok_or_else(|| anyhow!("plex.tv pin carries no code"))?;
    let token = pin
        .attribute("authToken")
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    Ok((id, code, token))
}

/// The Plex token a player's own art URL carries, if any.
///
/// The household's Plex integration puts its token in every Plex art URL the
/// players hand out - `getMetadataStatus` image URLs end in
/// `...%26X-Plex-Token%3D<token>&width=300` - so any controller on the LAN can
/// read it unauthenticated, exactly as `keep` reads object ids. That token is
/// the household integration's own: it does everything the SMAPI endpoint
/// offers (root browse included, which a fresh account token cannot on a
/// server without Remote Access), and it dies whenever the owner relinks Plex
/// to Sonos. `x2rock link plex --from-player` stores it deliberately, with
/// that trade written down.
///
/// The token appears percent-encoded (`%3D`) inside the outer URL, but not
/// always, so every spelling [`token_spans`] knows is accepted.
pub fn token_in(url: &str) -> Option<String> {
    token_spans(url)
        .next()
        .map(|(start, end)| url[start..end].to_string())
}

/// URL or text with every `X-Plex-Token` parameter redacted to `<token>`.
/// Shares [`token_spans`] with [`token_in`], so what one can find the other
/// hides.
pub fn redact_token(url: &str) -> Cow<'_, str> {
    let mut spans = token_spans(url).peekable();
    if spans.peek().is_none() {
        return Cow::Borrowed(url);
    }
    let mut out = String::with_capacity(url.len());
    let mut done = 0;
    for (start, end) in spans {
        out.push_str(&url[done..start]);
        out.push_str("<token>");
        done = end;
    }
    out.push_str(&url[done..]);
    Cow::Owned(out)
}

/// The byte range of each `X-Plex-Token` value in `url`, in order: the name in
/// any case, then `=` plain, percent-encoded once (`%3D`) or twice (`%253D`, a
/// URL nested in a URL nested in a URL), then the token itself. A name with no
/// separator or an empty value is skipped, not stopped at.
fn token_spans(url: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    const NAME: &str = "x-plex-token";
    // ASCII lowercasing keeps every byte where it was, so offsets carry over.
    let lower = url.to_ascii_lowercase();
    let mut at = 0;
    std::iter::from_fn(move || {
        while let Some(found) = lower.get(at..)?.find(NAME) {
            let after = at + found + NAME.len();
            at = after;
            let Some(sep) = ["=", "%3d", "%253d"]
                .into_iter()
                .find(|sep| lower[after..].starts_with(sep))
            else {
                continue;
            };
            let start = after + sep.len();
            let len = url[start..]
                .bytes()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == b'-' || *c == b'_')
                .count();
            if len > 0 {
                at = start + len;
                return Some((start, start + len));
            }
        }
        None
    })
}

/// How long one of the account's own servers gets to answer for its libraries.
/// A server on this LAN answers in a fraction of a second (0.18s, home,
/// 2026-11-21); one that is off should not hold the listing for long.
const SERVER_TIMEOUT: Duration = Duration::from_secs(3);

/// A music library on one of the account's own Plex servers.
#[derive(Debug)]
struct Library {
    /// The server's `clientIdentifier`, the first part of every Plex SMAPI id.
    machine: String,
    server: String,
    /// The library section's key, the second part.
    key: String,
    title: String,
}

/// One of the account's own servers, as `plex.tv/api/v2/resources` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Server {
    machine: String,
    name: String,
    access_token: String,
    /// Direct addresses, local first; never a relay.
    uris: Vec<String>,
}

/// `root`'s rows when Plex refuses it: Artists, Albums and Playlists for each
/// music library on the account's own servers.
///
/// Plex's SMAPI `root` refuses a token from Plex's own PIN sign-in on a server
/// without Remote Access - `Server.ServiceUnknownError`, "Unexpected error." -
/// while every library under it browses with the same token (issue #25;
/// reproduced, home, 2026-11-21). The household's token browses `root`
/// itself, and never comes here. The ids are the ones Plex's own SMAPI answers
/// for, `{machine}:{section}:all:{artists|albums|playlists}`.
///
/// Only servers the account owns: a shared server is often unreachable from
/// here, and waiting on it held the listing open for seconds. A server that is
/// off (`presence` false) is not asked at all.
pub async fn library_rows(token: &str) -> Result<Vec<super::smapi::Item>> {
    let client = client_identifier();
    let mut headers = json_headers(token, &client).to_vec();
    headers.push(("X-Plex-Product", "x2rock"));
    let (status, body) = http::get_with(
        "https://plex.tv/api/v2/resources?includeHttps=1",
        TIMEOUT,
        &headers,
    )
    .await?;
    if status != 200 {
        bail!("plex.tv answered HTTP {status} for the account's servers");
    }
    let servers = parse_servers(&body)?;
    let found =
        futures_util::future::join_all(servers.iter().map(|s| libraries_on(s, &client))).await;
    Ok(rows(&found.into_iter().flatten().collect::<Vec<_>>()))
}

/// The headers every JSON request to plex.tv or a server carries.
fn json_headers<'a>(token: &'a str, client: &'a str) -> [(&'static str, &'a str); 3] {
    [
        ("Accept", "application/json"),
        ("X-Plex-Token", token),
        ("X-Plex-Client-Identifier", client),
    ]
}

/// The music libraries on `server`, from the first of its addresses to answer;
/// none if it cannot be reached. The addresses are asked at once, not in turn:
/// away from home the local one goes unanswered, and waiting out its timeout
/// before trying the public one held the listing for seconds.
async fn libraries_on(server: &Server, client: &str) -> Vec<Library> {
    // `select_ok` panics on nothing to select from.
    if server.uris.is_empty() {
        return Vec::new();
    }
    let headers = json_headers(&server.access_token, client);
    let headers = &headers;
    let asks = server.uris.iter().map(|uri| {
        Box::pin(async move {
            let url = format!("{uri}/library/sections");
            match http::get_with(&url, SERVER_TIMEOUT, headers).await? {
                (200, body) => parse_sections(&body),
                (status, _) => bail!("HTTP {status}"),
            }
        })
    });
    let Ok((sections, _)) = futures_util::future::select_ok(asks).await else {
        return Vec::new();
    };
    sections
        .into_iter()
        .map(|(key, title)| Library {
            machine: server.machine.clone(),
            server: server.name.clone(),
            key,
            title,
        })
        .collect()
}

/// The account's own, present servers out of a `resources` reply, each with
/// its direct addresses, local ones first.
fn parse_servers(body: &str) -> Result<Vec<Server>> {
    let resources: serde_json::Value =
        serde_json::from_str(body).context("plex.tv's list of servers is not JSON")?;
    let list = resources
        .as_array()
        .ok_or_else(|| anyhow!("plex.tv's list of servers is not a list"))?;
    Ok(list
        .iter()
        .filter(|r| {
            r["provides"]
                .as_str()
                .is_some_and(|p| p.split(',').any(|p| p == "server"))
                && r["owned"].as_bool() == Some(true)
                && r["presence"].as_bool() != Some(false)
        })
        .filter_map(|r| {
            let mut connections: Vec<&serde_json::Value> = r["connections"]
                .as_array()?
                .iter()
                .filter(|c| c["relay"].as_bool() != Some(true))
                .collect();
            connections.sort_by_key(|c| c["local"].as_bool() != Some(true));
            Some(Server {
                machine: r["clientIdentifier"].as_str()?.to_string(),
                name: r["name"].as_str().unwrap_or("Plex").to_string(),
                access_token: r["accessToken"].as_str()?.to_string(),
                uris: connections
                    .iter()
                    .filter_map(|c| c["uri"].as_str().map(str::to_string))
                    .collect(),
            })
        })
        .collect())
}

/// `(key, title)` of each music library in a server's `/library/sections`:
/// those of `type` `artist`, which is what Plex calls a music library.
fn parse_sections(body: &str) -> Result<Vec<(String, String)>> {
    let sections: serde_json::Value =
        serde_json::from_str(body).context("a Plex server's library list is not JSON")?;
    Ok(sections["MediaContainer"]["Directory"]
        .as_array()
        .map(|dirs| {
            dirs.iter()
                .filter(|d| d["type"].as_str() == Some("artist"))
                .filter_map(|d| {
                    let key = match &d["key"] {
                        serde_json::Value::String(k) => k.clone(),
                        serde_json::Value::Number(n) => n.to_string(),
                        _ => return None,
                    };
                    Some((key, d["title"].as_str().unwrap_or("Music").to_string()))
                })
                .collect()
        })
        .unwrap_or_default())
}

/// Three rows per library. With more than one library each row names its own,
/// and its server too where two servers hold one of the same name.
fn rows(libraries: &[Library]) -> Vec<super::smapi::Item> {
    let several = libraries.len() > 1;
    libraries
        .iter()
        .flat_map(|lib| {
            let clash = libraries
                .iter()
                .any(|other| other.machine != lib.machine && other.title == lib.title);
            let prefix = match (several, clash) {
                (false, _) => String::new(),
                (true, false) => format!("{} · ", lib.title),
                (true, true) => format!("{} · {} · ", lib.server, lib.title),
            };
            [
                ("artists", "Artists"),
                ("albums", "Albums"),
                ("playlists", "Playlists"),
            ]
            .map(|(part, name)| super::smapi::Item {
                id: format!("{}:{}:all:{part}", lib.machine, lib.key),
                title: format!("{prefix}{name}"),
                item_type: "container".to_string(),
                summary: None,
                art_url: None,
                container: true,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured off the owner's account (home, 2026-11-21), trimmed and
    /// redacted: names, ids, addresses and the server's token replaced.
    const RESOURCES: &str = include_str!("testdata/plex-resources.json");
    /// The same server's `/library/sections`, trimmed to one movie, one TV and
    /// the one music library.
    const SECTIONS: &str = include_str!("testdata/plex-sections.json");

    #[test]
    fn an_owned_server_is_asked_at_its_direct_addresses_local_first() {
        let servers = parse_servers(RESOURCES).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(
            servers[0].machine,
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(servers[0].access_token, "REDACTED-SERVER-TOKEN");
        // The relay is left out; the local address comes before the public one.
        assert_eq!(
            servers[0].uris,
            [
                "https://192-168-1-20.0123456789abcdef0123456789abcdef.plex.direct:32400",
                "https://198-51-100-9.0123456789abcdef0123456789abcdef.plex.direct:32400",
            ]
        );
    }

    /// Synthetic: a shared server, one that is off, and a player, around one
    /// owned server whose public address is listed before its local one.
    #[test]
    fn only_owned_present_servers_are_asked() {
        let body = r#"[
            {"provides":"server","owned":false,"presence":true,"clientIdentifier":"shared","name":"A friend's","accessToken":"t1",
             "connections":[{"uri":"https://shared","local":true,"relay":false}]},
            {"provides":"server","owned":true,"presence":false,"clientIdentifier":"off","name":"Off","accessToken":"t2",
             "connections":[{"uri":"https://off","local":true,"relay":false}]},
            {"provides":"player,pubsub-player","owned":true,"presence":true,"clientIdentifier":"phone","name":"Phone","accessToken":"t3",
             "connections":[]},
            {"provides":"server","owned":true,"presence":true,"clientIdentifier":"mine","name":"Mine","accessToken":"t4",
             "connections":[{"uri":"https://public","local":false,"relay":false},{"uri":"https://local","local":true,"relay":false}]}
        ]"#;
        let servers = parse_servers(body).unwrap();
        assert_eq!(
            servers
                .iter()
                .map(|s| s.machine.as_str())
                .collect::<Vec<_>>(),
            ["mine"]
        );
        assert_eq!(servers[0].uris, ["https://local", "https://public"]);
    }

    #[test]
    fn a_music_library_is_a_section_of_type_artist() {
        assert_eq!(
            parse_sections(SECTIONS).unwrap(),
            [("63".to_string(), "Music".to_string())]
        );
    }

    fn library(machine: &str, server: &str, key: &str, title: &str) -> Library {
        Library {
            machine: machine.into(),
            server: server.into(),
            key: key.into(),
            title: title.into(),
        }
    }

    /// The ids are the ones browsed with a PIN token on the owner's server
    /// (2026-11-21): `{machine}:{section}:all:{artists|albums|playlists}`.
    #[test]
    fn one_library_is_three_plain_rows() {
        let rows = rows(&[library("m", "Media Server", "63", "Music")]);
        let got: Vec<_> = rows
            .iter()
            .map(|r| (r.id.as_str(), r.title.as_str(), r.opens()))
            .collect();
        assert_eq!(
            got,
            [
                ("m:63:all:artists", "Artists", true),
                ("m:63:all:albums", "Albums", true),
                ("m:63:all:playlists", "Playlists", true),
            ]
        );
    }

    /// Synthetic: two libraries name themselves; two servers' "Music" name
    /// their servers too, so no two rows read alike.
    #[test]
    fn several_libraries_say_whose_rows_are_whose() {
        let titles = |libs: &[Library]| rows(libs).into_iter().map(|r| r.title).collect::<Vec<_>>();
        assert_eq!(
            titles(&[
                library("m", "Home", "1", "Music"),
                library("m", "Home", "2", "Audiobooks")
            ])[..4],
            [
                "Music · Artists",
                "Music · Albums",
                "Music · Playlists",
                "Audiobooks · Artists"
            ]
        );
        let clash = titles(&[
            library("a", "Home", "1", "Music"),
            library("b", "Office", "1", "Music"),
        ]);
        assert_eq!(clash[0], "Home · Music · Artists");
        assert_eq!(clash[3], "Office · Music · Artists");
    }

    #[test]
    fn an_unclaimed_pin_parses_as_pending() {
        let body = r#"<?xml version="1.0" encoding="UTF-8"?>
            <pin id="12345" code="abcDEF123" product="x2rock" authToken=""/>"#;
        let (id, code, token) = parse_pin(body).unwrap();
        assert_eq!(id, 12345);
        assert_eq!(code, "abcDEF123");
        assert_eq!(token, None);
    }

    #[test]
    fn a_claimed_pin_carries_the_token() {
        let body = r#"<pin id="9" code="c" authToken="tok-123"/>"#;
        let (_, _, token) = parse_pin(body).unwrap();
        assert_eq!(token.as_deref(), Some("tok-123"));
    }

    #[test]
    fn a_reply_without_a_pin_is_an_error_naming_plex() {
        let err = parse_pin("<errors><error>nope</error></errors>")
            .unwrap_err()
            .to_string();
        assert!(err.contains("without a pin"), "{err}");
    }

    #[test]
    fn the_token_is_read_out_of_a_real_art_url() {
        // The shape a player actually hands out: the token percent-encoded
        // inside the outer sonos.plex.tv wrapper, followed by an outer query
        // parameter of its own.
        let url = "https://sonos.plex.tv/img?height=1&url=https%3A%2F%2Fx.plex.direct%3A13502%2Flibrary%2Fmetadata%2F68162%2Fthumb%2F1%3FX-Plex-Client-Identifier%3Dsonos-abc%26X-Plex-Token%3Dz8mPgbR9RQEbBatkru1V&width=300";
        assert_eq!(token_in(url).as_deref(), Some("z8mPgbR9RQEbBatkru1V"));
        // A plain, un-encoded spelling works too, and absence is None.
        assert_eq!(
            token_in("http://x/y?X-Plex-Token=abc-123&z=1").as_deref(),
            Some("abc-123")
        );
        assert_eq!(token_in("http://x/y?X-Plex-Token="), None);
        assert_eq!(token_in("http://x/y?width=300"), None);
    }

    #[test]
    fn redact_token_replaces_plain_and_percent_encoded_tokens() {
        assert_eq!(
            redact_token("https://example.com/art.jpg"),
            "https://example.com/art.jpg"
        );
        assert_eq!(
            redact_token(
                "http://192.168.1.50:32400/photo/:/transcode?X-Plex-Token=secret123&width=300"
            ),
            "http://192.168.1.50:32400/photo/:/transcode?X-Plex-Token=<token>&width=300"
        );
        assert_eq!(
            redact_token(
                "https://sonos.plex.tv/img?url=https%3A%2F%2Fx%3FX-Plex-Token%3Dsecret456&z=1"
            ),
            "https://sonos.plex.tv/img?url=https%3A%2F%2Fx%3FX-Plex-Token%3D<token>&z=1"
        );
        assert_eq!(
            redact_token("http://x?X-Plex-Token%3dabc_123-def"),
            "http://x?X-Plex-Token%3d<token>"
        );
        assert_eq!(
            redact_token("http://x?X-Plex-Token="),
            "http://x?X-Plex-Token="
        );
        assert_eq!(
            redact_token(
                "http://x?x-plex-token=lower&u=a%253Fx-plex-token%253Dnested&X-Plex-Token=3"
            ),
            "http://x?x-plex-token=<token>&u=a%253Fx-plex-token%253D<token>&X-Plex-Token=<token>"
        );
        // A bare name before the real one does not hide the real one.
        assert_eq!(
            token_in("http://x/X-Plex-Token/y?X-Plex-Token=abc").as_deref(),
            Some("abc")
        );
    }
}
