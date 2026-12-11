//! A small taste profile built from what Google lets us read (liked music,
//! your playlists) plus the app's own play history. It drives two Home
//! shelves:
//! - **Listen again**: songs you keep coming back to: played often here,
//!   liked, and saved in several of your playlists.
//! - **Quick picks**: new-to-you songs from radios of your favourite
//!   artists, ranked by how many of those radios agree and by artist affinity.

use crate::config::HistoryEntry;
use crate::innertube::{Client, Item, Kind, TV_PREFIX};
use std::collections::{HashMap, HashSet};

pub struct Taste {
    pub listen_again: Vec<Item>,
    pub quick_picks: Vec<Item>,
}

#[derive(Default)]
struct Cand {
    item: Option<Item>,
    local: f64,
    playlists: u32,
    liked_rank: Option<usize>,
}

fn artist_key(item: &Item) -> String {
    item.subtitle
        .split(" • ")
        .next()
        .unwrap_or_default()
        .split([',', '&'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase()
}

fn history_item(h: &HistoryEntry) -> Item {
    Item {
        kind: Kind::Song {
            video_id: h.video_id.clone(),
        },
        title: h.title.clone(),
        subtitle: h.subtitle.clone(),
        duration: h.duration.clone(),
        thumb: h.thumb.clone(),
        artist_id: String::new(),
    }
}

/// Keeps the best-ranked items, at most `per_artist` per artist.
fn diverse(items: impl Iterator<Item = Item>, per_artist: usize, limit: usize) -> Vec<Item> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::new();
    for it in items {
        let c = counts.entry(artist_key(&it)).or_default();
        if *c >= per_artist {
            continue;
        }
        *c += 1;
        out.push(it);
        if out.len() >= limit {
            break;
        }
    }
    out
}

pub fn build(api: &Client, token: Option<&str>, history: &[HistoryEntry], now: u64) -> Taste {
    let mut cands: HashMap<String, Cand> = HashMap::new();
    for h in history {
        let c = cands.entry(h.video_id.clone()).or_default();
        c.local = h.score(now);
        c.item = Some(history_item(h));
    }

    if let Some(t) = token {
        // Liked music (a few pages) and the songs in your recent playlists.
        let (liked, playlist_songs) = std::thread::scope(|sc| {
            let liked = sc.spawn(move || {
                let mut all = Vec::new();
                let mut cont: Option<String> = None;
                for page in 0..4 {
                    let res = if page == 0 {
                        api.tv_page(t, Some("VLLM"), None)
                    } else {
                        match &cont {
                            Some(c) => api.tv_page(t, None, Some(c)),
                            None => break,
                        }
                    };
                    match res {
                        Ok((items, next)) => {
                            all.extend(items);
                            cont = next;
                        }
                        Err(_) => break,
                    }
                }
                all
            });
            let lists: Vec<String> = api
                .library_playlists(t)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|i| match i.kind {
                    Kind::Browse { browse_id } => browse_id.strip_prefix(TV_PREFIX).map(str::to_string),
                    _ => None,
                })
                .filter(|id| id != "VLLM")
                .take(8)
                .collect();
            let handles: Vec<_> = lists
                .into_iter()
                .map(|id| sc.spawn(move || api.tv_page(t, Some(&id), None).map(|r| r.0).unwrap_or_default()))
                .collect();
            let playlist_songs: Vec<Vec<Item>> = handles.into_iter().filter_map(|h| h.join().ok()).collect();
            (liked.join().unwrap_or_default(), playlist_songs)
        });
        for (rank, it) in liked.into_iter().enumerate() {
            let Some(id) = it.video_id().map(str::to_string) else { continue };
            let c = cands.entry(id).or_default();
            c.liked_rank.get_or_insert(rank);
            c.item.get_or_insert(it);
        }
        for list in playlist_songs {
            let mut seen = HashSet::new();
            for it in list {
                let Some(id) = it.video_id().map(str::to_string) else { continue };
                if !seen.insert(id.clone()) {
                    continue;
                }
                let c = cands.entry(id).or_default();
                c.playlists += 1;
                c.item.get_or_insert(it);
            }
        }
    }

    // Artist affinity across everything we know.
    let liked_total = cands.values().filter(|c| c.liked_rank.is_some()).count().max(1) as f64;
    let mut affinity: HashMap<String, f64> = HashMap::new();
    for c in cands.values() {
        let Some(it) = &c.item else { continue };
        let w = 2.0 * c.local + 0.5 * c.playlists as f64 + if c.liked_rank.is_some() { 1.0 } else { 0.0 };
        *affinity.entry(artist_key(it)).or_default() += w;
    }
    let aff = |it: &Item| affinity.get(&artist_key(it)).copied().unwrap_or(0.0);

    // Listen again.
    let mut scored: Vec<(f64, Item)> = cands
        .values()
        .filter_map(|c| {
            let it = c.item.clone()?;
            let liked = c
                .liked_rank
                .map(|r| 1.0 + 0.5 * (1.0 - r as f64 / liked_total))
                .unwrap_or(0.0);
            let s = 3.0 * c.local + 1.2 * c.playlists as f64 + liked;
            (s > 0.0).then(|| (s + 0.3 * (1.0 + aff(&it)).ln(), it))
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    let listen_again = diverse(scored.iter().map(|s| s.1.clone()), 2, 20);

    // Quick picks: radios seeded by the favourite song of each top artist.
    let mut artists: Vec<(String, f64)> = affinity.iter().map(|(a, w)| (a.clone(), *w)).collect();
    artists.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut seeds = Vec::new();
    for (artist, _) in artists.iter().take(6) {
        if let Some((_, it)) = scored.iter().find(|(_, it)| &artist_key(it) == artist)
            && let Some(id) = it.video_id()
        {
            seeds.push(id.to_string());
        }
    }
    let exclude: HashSet<String> = listen_again
        .iter()
        .filter_map(|i| i.video_id().map(str::to_string))
        .chain(seeds.iter().cloned())
        .collect();
    let radios: Vec<Vec<Item>> = std::thread::scope(|sc| {
        let hs: Vec<_> = seeds.iter().map(|s| sc.spawn(move || api.radio(s, None))).collect();
        hs.into_iter().filter_map(|h| h.join().ok()?.ok()).collect()
    });
    let mut pool: HashMap<String, (f64, Item)> = HashMap::new();
    for radio in &radios {
        for (pos, it) in radio.iter().enumerate().skip(1) {
            let Some(id) = it.video_id() else { continue };
            if exclude.contains(id) {
                continue;
            }
            let e = pool.entry(id.to_string()).or_insert((0.0, it.clone()));
            e.0 += 1.0 / (1.0 + pos as f64 / 10.0);
        }
    }
    let mut picks: Vec<(f64, Item)> = pool
        .into_values()
        .map(|(s, it)| (s + 0.4 * (1.0 + aff(&it)).ln(), it))
        .collect();
    picks.sort_by(|a, b| b.0.total_cmp(&a.0));
    let quick_picks = diverse(picks.into_iter().map(|p| p.1), 2, 20);

    eprintln!(
        "taste: {} candidates, {} artists, listen again {:?}, quick picks {:?}",
        cands.len(),
        affinity.len(),
        listen_again.iter().take(6).map(|i| i.title.as_str()).collect::<Vec<_>>(),
        quick_picks.iter().take(6).map(|i| i.title.as_str()).collect::<Vec<_>>()
    );
    Taste {
        listen_again,
        quick_picks,
    }
}
