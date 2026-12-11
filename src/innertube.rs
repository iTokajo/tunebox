//! Minimal YouTube Music (InnerTube WEB_REMIX) client.
//!
//! Responses are large and deeply nested; instead of modelling them we walk
//! the JSON and pick out the few renderers that carry songs and cards. That
//! keeps us resilient to layout changes and keeps memory low: the raw
//! response is dropped as soon as the items are extracted.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

const BASE: &str = "https://music.youtube.com/youtubei/v1/";
const TV_BASE: &str = "https://www.youtube.com/youtubei/v1/";
const TV_UA: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version";
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// Search filter: songs only.
const SONGS_FILTER: &str = "EgWKAQIIAWoMEA4QChADEAQQCRAF";
/// Search filter: artists only.
const ARTISTS_FILTER: &str = "EgWKAQIgAWoMEA4QChADEAQQCRAF";

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Song { video_id: String },
    /// Something that opens a list page (playlist, album, artist, mix).
    Browse { browse_id: String },
    /// A mix/radio that starts playback (watch endpoint with playlist).
    Watch { video_id: String, playlist_id: String },
}

#[derive(Clone, Debug)]
pub struct Item {
    pub kind: Kind,
    pub title: String,
    pub subtitle: String,
    pub duration: String,
    pub thumb: String,
    /// Artist page (browse id, "UC…") when known.
    pub artist_id: String,
}

impl Item {
    pub fn video_id(&self) -> Option<&str> {
        match &self.kind {
            Kind::Song { video_id } => Some(video_id),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Section {
    pub title: String,
    pub items: Vec<Item>,
    /// Came from a horizontal shelf (shown as a paged grid when it holds songs).
    pub carousel: bool,
    /// "Show all" target ("browseId" or "browseId?params").
    pub more: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct AccountInfo {
    pub name: String,
    pub handle: String,
    pub photo: String,
}

pub struct Client {
    agent: ureq::Agent,
    hl: String,
}

fn client_version() -> String {
    // Same scheme the web client uses: 1.YYYYMMDD.01.00 (a few days back
    // so we never claim a version from the future).
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .saturating_sub(3 * 86_400);
    let days = (secs / 86_400) as i64;
    let (y, m, d) = civil_from_days(days);
    format!("1.{y:04}{m:02}{d:02}.01.00")
}

/// Howard Hinnant's days → civil date.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[derive(Clone, Copy, PartialEq)]
enum Api {
    /// music.youtube.com, WEB_REMIX client, anonymous.
    Music,
    /// www.youtube.com, TVHTML5 client. Google only accepts tokens from
    /// third-party OAuth clients with the TV client, so everything personal
    /// (library, liked songs, playlists, account) goes through here.
    Tv,
}

fn tv_client_version() -> String {
    client_version().replacen("1.", "7.", 1).replace(".01.00", ".19.00")
}

/// Prefix for browse ids that must be opened through the TV API.
pub const TV_PREFIX: &str = "tv:";

impl Client {
    pub fn new(agent: ureq::Agent) -> Self {
        Self {
            agent,
            hl: "en".into(),
        }
    }

    fn post(&self, api: Api, endpoint: &str, token: Option<&str>, mut body: Value) -> Result<Value> {
        let (base, client) = match api {
            Api::Music => (
                BASE,
                json!({ "clientName": "WEB_REMIX", "clientVersion": client_version(), "hl": self.hl }),
            ),
            Api::Tv => (
                TV_BASE,
                json!({ "clientName": "TVHTML5", "clientVersion": tv_client_version(), "hl": self.hl }),
            ),
        };
        body["context"] = json!({ "client": client, "user": {} });
        let origin = if api == Api::Music { "https://music.youtube.com" } else { "https://www.youtube.com" };
        let mut req = self
            .agent
            .post(format!("{base}{endpoint}?prettyPrint=false"))
            .header("Content-Type", "application/json")
            .header("Origin", origin)
            .header("User-Agent", if api == Api::Music { UA } else { TV_UA });
        if api == Api::Tv
            && let Some(t) = token
        {
            req = req
                .header("Authorization", &format!("Bearer {t}"))
                .header("X-Goog-Request-Time", &crate::auth::now().to_string());
        }
        let mut resp = req
            .config()
            .http_status_as_error(false)
            .build()
            .send(body.to_string())
            .with_context(|| format!("POST {endpoint}"))?;
        let status = resp.status();
        let text = resp
            .body_mut()
            .with_config()
            .limit(32 << 20)
            .read_to_string()?;
        if !status.is_success() {
            eprintln!("{endpoint} -> {status}: {}", text.chars().take(2000).collect::<String>());
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
                .unwrap_or_else(|| text.chars().take(200).collect());
            bail!("YouTube returned {status}: {msg}");
        }
        serde_json::from_str(&text).context("invalid JSON from YouTube")
    }

    pub fn search(&self, query: &str) -> Result<Vec<Item>> {
        let v = self.post(
            Api::Music,
            "search",
            None,
            json!({ "query": query, "params": SONGS_FILTER }),
        )?;
        let mut out = Vec::new();
        collect_items(&v, &mut out);
        Ok(out)
    }

    /// Finds an artist's page by name (for items that carry no link).
    pub fn find_artist(&self, name: &str) -> Result<Option<String>> {
        let v = self.post(
            Api::Music,
            "search",
            None,
            json!({ "query": name, "params": ARTISTS_FILTER }),
        )?;
        let mut items = Vec::new();
        collect_items(&v, &mut items);
        Ok(items.into_iter().find_map(|i| match i.kind {
            Kind::Browse { browse_id } if browse_id.starts_with("UC") => Some(browse_id),
            _ => None,
        }))
    }

    /// Public YouTube Music pages: home, albums, artists, public playlists.
    pub fn browse(&self, browse_id: &str) -> Result<Vec<Section>> {
        let mut body = json!({});
        match browse_id.split_once('?') {
            Some((id, params)) => {
                body["browseId"] = json!(id);
                body["params"] = json!(params);
            }
            None => body["browseId"] = json!(browse_id),
        }
        let v = self.post(Api::Music, "browse", None, body)?;
        Ok(collect_sections(&v))
    }

    /// One page of a personal list (playlist, liked music) through the TV
    /// API. Pass a browse id for the first page or a continuation token for
    /// the next; returns the items and the next continuation, if any.
    pub fn tv_page(
        &self,
        token: &str,
        browse_id: Option<&str>,
        continuation: Option<&str>,
    ) -> Result<(Vec<Item>, Option<String>)> {
        let body = match (browse_id, continuation) {
            (_, Some(c)) => json!({ "continuation": c }),
            (Some(b), None) => json!({ "browseId": b }),
            (None, None) => bail!("nothing to load"),
        };
        let v = self.post(Api::Tv, "browse", Some(token), body)?;
        let mut items = Vec::new();
        collect_tiles(&v, &mut items);
        Ok((items, continuation_of(&v)))
    }

    /// Personalised music shelves from the TV app's Music tab ("Listen
    /// again", "Forgotten favorites", "Recently played", mixes…). Each shelf
    /// only carries 6 items, so we follow its own continuation to reach
    /// `min_items`, and the page continuation once for more shelves.
    pub fn tv_music_shelves(&self, token: &str, min_items: usize) -> Result<Vec<Section>> {
        let first = self.post(Api::Tv, "browse", Some(token), json!({ "browseId": "FEtopics_music" }))?;
        let (mut shelves, page_cont) = tv_shelves_of(&first);
        if let Some(c) = page_cont
            && let Ok(more) = self.post(Api::Tv, "browse", Some(token), json!({ "continuation": c }))
        {
            shelves.extend(tv_shelves_of(&more).0);
        }
        std::thread::scope(|sc| {
            let handles: Vec<_> = shelves
                .iter_mut()
                .map(|(sec, cont)| {
                    sc.spawn(move || {
                        let mut cont = cont.take();
                        let mut seen: std::collections::HashSet<String> =
                            sec.items.iter().filter_map(|i| i.video_id().map(str::to_string)).collect();
                        for _ in 0..5 {
                            if sec.items.len() >= min_items {
                                break;
                            }
                            let Some(c) = cont.take() else { break };
                            let Ok(v) = self.post(Api::Tv, "browse", Some(token), json!({ "continuation": c }))
                            else {
                                break;
                            };
                            let mut items = Vec::new();
                            collect_tiles(&v, &mut items);
                            if items.is_empty() {
                                break;
                            }
                            for it in items {
                                let fresh = it.video_id().is_none_or(|id| seen.insert(id.to_string()));
                                if fresh {
                                    sec.items.push(it);
                                }
                            }
                            cont = continuation_of(&v);
                        }
                    })
                })
                .collect();
            for h in handles {
                let _ = h.join();
            }
        });
        Ok(shelves.into_iter().map(|(s, _)| s).filter(|s| !s.items.is_empty()).collect())
    }

    /// "LIKE", "DISLIKE" or "INDIFFERENT" for a song.
    pub fn like_status(&self, token: &str, video_id: &str) -> Result<String> {
        let v = self.post(Api::Tv, "next", Some(token), json!({ "videoId": video_id }))?;
        let mut status = None;
        walk(&v, &mut |k, r| {
            if status.is_none() && k == "likeStatus" {
                status = r.as_str().map(str::to_string);
            }
            status.is_none()
        });
        Ok(status.unwrap_or_else(|| "INDIFFERENT".into()))
    }

    /// Sets a song's rating: "LIKE", "DISLIKE" or "INDIFFERENT" (remove).
    pub fn set_like(&self, token: &str, video_id: &str, status: &str) -> Result<()> {
        let endpoint = match status {
            "LIKE" => "like/like",
            "DISLIKE" => "like/dislike",
            _ => "like/removelike",
        };
        self.post(Api::Tv, endpoint, Some(token), json!({ "target": { "videoId": video_id } }))?;
        Ok(())
    }

    /// The signed-in user's playlists (first card: Liked music).
    pub fn library_playlists(&self, token: &str) -> Result<Vec<Item>> {
        let v = self.post(Api::Tv, "browse", Some(token), json!({ "browseId": "FElibrary" }))?;
        let mut tiles = Vec::new();
        collect_tiles(&v, &mut tiles);
        let mut out = vec![Item {
            kind: Kind::Browse {
                browse_id: format!("{TV_PREFIX}VLLM"),
            },
            title: "Liked music".into(),
            subtitle: "Auto playlist".into(),
            duration: String::new(),
            thumb: String::new(),
            artist_id: String::new(),
        }];
        let mut seen = std::collections::HashSet::new();
        for it in tiles {
            if let Kind::Browse { browse_id } = &it.kind
                && browse_id.starts_with(&format!("{TV_PREFIX}VL"))
                && browse_id != &format!("{TV_PREFIX}VLLL") // "Liked videos" is not music
                && seen.insert(browse_id.clone())
            {
                out.push(it);
            }
        }
        Ok(out)
    }

    /// Radio / up-next queue for a song (or a mix when `video_id` is empty).
    pub fn radio(&self, video_id: &str, playlist_id: Option<&str>) -> Result<Vec<Item>> {
        let pl = playlist_id
            .map(str::to_string)
            .unwrap_or_else(|| format!("RDAMVM{video_id}"));
        let mut body = json!({
            "playlistId": pl,
            "isAudioOnly": true,
            "enablePersistentPlaylistPanel": true,
            "tunerSettingValue": "AUTOMIX_SETTING_NORMAL",
        });
        if !video_id.is_empty() {
            body["videoId"] = json!(video_id);
        }
        let v = self.post(Api::Music, "next", None, body)?;
        let mut out = Vec::new();
        walk(&v, &mut |k, r| {
            if k == "playlistPanelVideoRenderer" {
                if let Some(it) = parse_panel_video(r) {
                    out.push(it);
                }
                return false;
            }
            true
        });
        Ok(out)
    }

    pub fn account_info(&self, token: &str) -> Result<AccountInfo> {
        let v = self.post(Api::Tv, "account/accounts_list", Some(token), json!({}))?;
        let mut info = None;
        walk(&v, &mut |k, r| {
            if k == "accountItem" {
                if info.is_none() || r["isSelected"].as_bool() == Some(true) {
                    info = Some(AccountInfo {
                        name: text(&r["accountName"]),
                        handle: text(&r["channelHandle"]),
                        photo: best_thumb(&r["accountPhoto"]["thumbnails"], 88),
                    });
                }
                return false;
            }
            true
        });
        info.context("Google did not return the signed-in account")
    }
}

/// Shelves (with their own continuation) and the page continuation.
fn tv_shelves_of(v: &Value) -> (Vec<(Section, Option<String>)>, Option<String>) {
    let mut out = Vec::new();
    walk(v, &mut |k, r| {
        if k == "shelfRenderer" {
            let mut title = String::new();
            walk(&r["headerRenderer"], &mut |k2, t| {
                if k2 == "title" && title.is_empty() {
                    title = text(t);
                }
                title.is_empty()
            });
            let mut items = Vec::new();
            collect_tiles(r, &mut items);
            out.push((
                Section {
                    title,
                    items,
                    carousel: true,
                    more: None,
                },
                continuation_of(r),
            ));
            return false;
        }
        true
    });
    // The page continuation is the one outside every shelf.
    let shelf_conts: std::collections::HashSet<String> =
        out.iter().filter_map(|(_, c)| c.clone()).collect();
    let mut page = None;
    walk(v, &mut |k, r| {
        if page.is_none()
            && k == "nextContinuationData"
            && let Some(c) = r["continuation"].as_str()
            && !shelf_conts.contains(c)
        {
            page = Some(c.to_string());
        }
        page.is_none()
    });
    (out, page)
}

fn continuation_of(v: &Value) -> Option<String> {
    let mut found = None;
    walk(v, &mut |k, r| {
        if found.is_none() && k == "nextContinuationData" {
            found = r["continuation"].as_str().map(str::to_string);
        }
        found.is_none()
    });
    found
}

/// TV tiles: songs/videos and playlists. Shorts and channels are skipped.
fn parse_tile(r: &Value) -> Option<Item> {
    let cmd = &r["onSelectCommand"];
    let content = r["contentType"].as_str().unwrap_or_default();
    let kind = if content == "TILE_CONTENT_TYPE_PLAYLIST"
        && let Some(pl) = cmd["watchEndpoint"]["playlistId"].as_str()
    {
        // Mixes: start playing the mix.
        Kind::Watch {
            video_id: cmd["watchEndpoint"]["videoId"].as_str().unwrap_or_default().to_string(),
            playlist_id: pl.to_string(),
        }
    } else if let Some(v) = cmd["watchEndpoint"]["videoId"].as_str() {
        Kind::Song {
            video_id: v.to_string(),
        }
    } else if content == "TILE_CONTENT_TYPE_PLAYLIST"
        && let Some(b) = cmd["browseEndpoint"]["browseId"].as_str()
    {
        Kind::Browse {
            browse_id: format!("{TV_PREFIX}{b}"),
        }
    } else {
        return None;
    };
    let meta = &r["metadata"]["tileMetadataRenderer"];
    let mut lines = Vec::new();
    if let Some(ls) = meta["lines"].as_array() {
        for l in ls {
            if let Some(items) = l["lineRenderer"]["items"].as_array() {
                for it in items {
                    let t = text(&it["lineItemRenderer"]["text"]);
                    let t = t.trim();
                    if !t.is_empty() && t != "•" {
                        lines.push(t.to_string());
                    }
                }
            }
        }
    }
    // "Song • 342K views" → "Song"; drop view counts.
    let subtitle = lines
        .join(" • ")
        .split(" • ")
        .filter(|p| !p.ends_with("views") && !p.ends_with("view") && !p.ends_with("ago"))
        .collect::<Vec<_>>()
        .join(" • ");
    let header = &r["header"]["tileHeaderRenderer"];
    let mut duration = String::new();
    if let Some(ovs) = header["thumbnailOverlays"].as_array() {
        for o in ovs {
            let t = text(&o["thumbnailOverlayTimeStatusRenderer"]["text"]);
            if !t.is_empty() {
                duration = t;
            }
        }
    }
    Some(Item {
        kind,
        title: text(&meta["title"]),
        subtitle,
        duration,
        thumb: best_thumb(&header["thumbnail"]["thumbnails"], 120),
        artist_id: String::new(),
    })
}

fn collect_tiles(v: &Value, out: &mut Vec<Item>) {
    walk(v, &mut |k, r| {
        if k == "tileRenderer" {
            out.extend(parse_tile(r));
            return false;
        }
        true
    });
}

/// Depth-first walk calling `f(key, value)` for every object member; if `f`
/// returns false the value's children are skipped.
fn walk(v: &Value, f: &mut dyn FnMut(&str, &Value) -> bool) {
    match v {
        Value::Object(m) => {
            for (k, child) in m {
                if f(k, child) {
                    walk(child, f);
                }
            }
        }
        Value::Array(a) => {
            for child in a {
                walk(child, f);
            }
        }
        _ => {}
    }
}

/// Browse id of the first artist linked in a `{runs:[...]}` text.
fn artist_of(v: &Value) -> String {
    v["runs"]
        .as_array()
        .and_then(|runs| {
            runs.iter().find_map(|r| {
                let b = &r["navigationEndpoint"]["browseEndpoint"];
                let id = b["browseId"].as_str()?;
                let page = b["browseEndpointContextSupportedConfigs"]["browseEndpointContextMusicConfig"]
                    ["pageType"]
                    .as_str()
                    .unwrap_or_default();
                (page == "MUSIC_PAGE_TYPE_ARTIST" || (page.is_empty() && id.starts_with("UC")))
                    .then(|| id.to_string())
            })
        })
        .unwrap_or_default()
}

/// Concatenated text of a `{runs:[{text}]}` or `{simpleText}` node.
fn text(v: &Value) -> String {
    if let Some(s) = v["simpleText"].as_str() {
        return s.to_string();
    }
    v["runs"]
        .as_array()
        .map(|runs| runs.iter().filter_map(|r| r["text"].as_str()).collect())
        .unwrap_or_default()
}

/// Picks the smallest thumbnail at least `px` wide and, for resizable
/// googleusercontent URLs, asks the server for exactly that size.
fn best_thumb(thumbs: &Value, px: u32) -> String {
    let Some(list) = thumbs.as_array() else {
        return String::new();
    };
    let pick = list
        .iter()
        .filter(|t| t["width"].as_u64().unwrap_or(0) >= px as u64)
        .min_by_key(|t| t["width"].as_u64().unwrap_or(u64::MAX))
        .or_else(|| list.last());
    let url = pick
        .and_then(|t| t["url"].as_str())
        .unwrap_or_default()
        .to_string();
    if url.contains("googleusercontent.com")
        && let Some(i) = url.rfind("=w")
    {
        return format!("{}=w{px}-h{px}-l90-rj", &url[..i]);
    }
    if url.starts_with("//") {
        return format!("https:{url}");
    }
    url
}

fn thumbs_of(r: &Value) -> &Value {
    for p in [
        &r["thumbnail"]["musicThumbnailRenderer"]["thumbnail"]["thumbnails"],
        &r["thumbnailRenderer"]["musicThumbnailRenderer"]["thumbnail"]["thumbnails"],
        &r["thumbnail"]["thumbnails"],
    ] {
        if p.is_array() {
            return p;
        }
    }
    &Value::Null
}

fn endpoint_kind(ep: &Value) -> Option<Kind> {
    if let Some(w) = ep.get("watchEndpoint") {
        let vid = w["videoId"].as_str();
        let pl = w["playlistId"].as_str();
        return match (vid, pl) {
            (Some(v), _) => Some(Kind::Song {
                video_id: v.to_string(),
            }),
            (None, Some(p)) => Some(Kind::Watch {
                video_id: String::new(),
                playlist_id: p.to_string(),
            }),
            _ => None,
        };
    }
    if let Some(w) = ep.get("watchPlaylistEndpoint") {
        return w["playlistId"].as_str().map(|p| Kind::Watch {
            video_id: String::new(),
            playlist_id: p.to_string(),
        });
    }
    let b = &ep["browseEndpoint"];
    let id = b["browseId"].as_str()?;
    // Moods/genres pages need their params; ordinary pages don't.
    let browse_id = match b["params"].as_str() {
        Some(p) if id.starts_with("FEmusic_") => format!("{id}?{p}"),
        _ => id.to_string(),
    };
    Some(Kind::Browse { browse_id })
}

fn parse_list_item(r: &Value) -> Option<Item> {
    let cols = r["flexColumns"].as_array()?;
    let col_text = |i: usize| -> &Value {
        cols.get(i)
            .map(|c| &c["musicResponsiveListItemFlexColumnRenderer"]["text"])
            .unwrap_or(&Value::Null)
    };
    let title = text(col_text(0));
    let subtitle = (1..cols.len())
        .map(|i| text(col_text(i)))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" • ");
    let kind = if let Some(v) = r["playlistItemData"]["videoId"].as_str() {
        Kind::Song {
            video_id: v.to_string(),
        }
    } else if let Some(k) = col_text(0)["runs"][0]
        .get("navigationEndpoint")
        .and_then(endpoint_kind)
    {
        k
    } else if let Some(k) = r.get("navigationEndpoint").and_then(endpoint_kind) {
        k
    } else {
        // Unplayable rows (e.g. greyed-out tracks) have no endpoint.
        return None;
    };
    let duration = &r["fixedColumns"][0]["musicResponsiveListItemFixedColumnRenderer"]["text"];
    Some(Item {
        kind,
        title,
        subtitle,
        duration: text(duration),
        thumb: best_thumb(thumbs_of(r), 120),
        artist_id: cols
            .iter()
            .skip(1)
            .map(|c| artist_of(&c["musicResponsiveListItemFlexColumnRenderer"]["text"]))
            .find(|a| !a.is_empty())
            .unwrap_or_default(),
    })
}

fn parse_two_row(r: &Value) -> Option<Item> {
    let mut kind = r
        .get("navigationEndpoint")
        .and_then(endpoint_kind)
        .or_else(|| r["title"]["runs"][0].get("navigationEndpoint").and_then(endpoint_kind))?;
    // Albums and singles start playing on click instead of opening a list.
    if let Kind::Browse { browse_id } = &kind
        && browse_id.starts_with("MPRE")
        && let Some(pl) = r["thumbnailOverlay"]["musicItemThumbnailOverlayRenderer"]["content"]
            ["musicPlayButtonRenderer"]["playNavigationEndpoint"]["watchPlaylistEndpoint"]
            ["playlistId"]
            .as_str()
    {
        kind = Kind::Watch {
            video_id: String::new(),
            playlist_id: pl.to_string(),
        };
    }
    Some(Item {
        kind,
        title: text(&r["title"]),
        subtitle: text(&r["subtitle"]),
        duration: String::new(),
        thumb: best_thumb(thumbs_of(r), 226),
        artist_id: artist_of(&r["subtitle"]),
    })
}

fn parse_panel_video(r: &Value) -> Option<Item> {
    let vid = r["videoId"]
        .as_str()
        .or_else(|| r["navigationEndpoint"]["watchEndpoint"]["videoId"].as_str())?;
    let byline = text(&r["longBylineText"]);
    // "Artist • 1.2B views • 19M likes" → keep artist/album parts only.
    let subtitle = byline
        .split(" • ")
        .filter(|p| !p.ends_with("views") && !p.ends_with("likes"))
        .collect::<Vec<_>>()
        .join(" • ");
    Some(Item {
        kind: Kind::Song {
            video_id: vid.to_string(),
        },
        title: text(&r["title"]),
        subtitle,
        duration: text(&r["lengthText"]),
        thumb: best_thumb(thumbs_of(r), 120),
        artist_id: artist_of(&r["longBylineText"]),
    })
}

fn collect_items(v: &Value, out: &mut Vec<Item>) {
    walk(v, &mut |k, r| match k {
        "musicResponsiveListItemRenderer" => {
            out.extend(parse_list_item(r));
            false
        }
        "musicTwoRowItemRenderer" => {
            out.extend(parse_two_row(r));
            false
        }
        "musicNavigationButtonRenderer" => {
            if let Some(kind) = r.get("clickCommand").and_then(endpoint_kind) {
                out.push(Item {
                    kind,
                    title: text(&r["buttonText"]),
                    subtitle: String::new(),
                    duration: String::new(),
                    thumb: String::new(),
                    artist_id: String::new(),
                });
            }
            false
        }
        _ => true,
    });
}

/// "browseId?params" for a browse endpoint, keeping its params.
fn more_link(ep: &Value) -> Option<String> {
    let b = &ep["browseEndpoint"];
    let id = b["browseId"].as_str()?;
    Some(match b["params"].as_str() {
        Some(p) => format!("{id}?{p}"),
        None => id.to_string(),
    })
}

fn collect_sections(v: &Value) -> Vec<Section> {
    let mut sections = Vec::new();
    walk(v, &mut |k, r| match k {
        "musicCarouselShelfRenderer" => {
            let h = &r["header"]["musicCarouselShelfBasicHeaderRenderer"];
            let title = text(&h["title"]);
            let more = more_link(&h["moreContentButton"]["buttonRenderer"]["navigationEndpoint"])
                .or_else(|| more_link(&h["title"]["runs"][0]["navigationEndpoint"]));
            let mut items = Vec::new();
            collect_items(&r["contents"], &mut items);
            if !items.is_empty() {
                sections.push(Section { title, items, carousel: true, more });
            }
            false
        }
        "musicShelfRenderer" | "musicPlaylistShelfRenderer" | "gridRenderer" => {
            let title = text(&r["title"]);
            let title = if title.is_empty() {
                text(&r["header"]["gridHeaderRenderer"]["title"])
            } else {
                title
            };
            let mut items = Vec::new();
            collect_items(&r["contents"], &mut items);
            collect_items(&r["items"], &mut items);
            let more = more_link(&r["bottomEndpoint"])
                .or_else(|| more_link(&r["title"]["runs"][0]["navigationEndpoint"]));
            if !items.is_empty() {
                sections.push(Section { title, items, carousel: false, more });
            }
            false
        }
        _ => true,
    });
    sections
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_date() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_433), (2025, 12, 11));
    }

    #[test]
    fn thumb_is_resized() {
        let t = json!([{"url":"https://yt3.googleusercontent.com/abc=w60-h60-l90-rj","width":60}]);
        assert_eq!(
            best_thumb(&t, 120),
            "https://yt3.googleusercontent.com/abc=w120-h120-l90-rj"
        );
    }

    #[test]
    fn parses_search_row() {
        let r = json!({
            "thumbnail": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
                {"url": "https://lh3.googleusercontent.com/x=w60-h60", "width": 60}]}}},
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Song"}]}}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Artist"}, {"text": " • "}, {"text": "3:21"}]}}}
            ],
            "playlistItemData": {"videoId": "abc"}
        });
        let it = parse_list_item(&r).unwrap();
        assert_eq!(it.title, "Song");
        assert_eq!(it.subtitle, "Artist • 3:21");
        assert_eq!(it.video_id(), Some("abc"));
    }
}
