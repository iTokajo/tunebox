#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod auth;
mod config;
mod eq;
mod innertube;
mod media;
mod player;
mod resolver;
mod ring;
mod sha256;
mod stream;
mod taste;
mod thumbs;
mod unzip;
mod ytdlp;

use auth::Account;
use config::Config;
use innertube::{Client, Item, Kind, Section};
use player::{Command, Event, Player};
use resolver::Resolver;
use slint::{ComponentHandle, Image, Model, ModelRc, Timer, TimerMode, VecModel};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

slint::include_modules!();

/// Thread-safe context shared with background jobs.
pub struct Ctx {
    agent: ureq::Agent,
    api: Client,
    resolver: Resolver,
    config: Mutex<Config>,
    /// Bumped on every page change so stale results/thumbnails are dropped.
    page_gen: AtomicU64,
    /// Bumped on every track change.
    track_gen: AtomicU64,
    signin_cancel: Mutex<Arc<AtomicBool>>,
    taste: Mutex<Option<(std::time::Instant, Arc<taste::Taste>)>>,
    thumbs: thumbs::Loader,
}

impl Ctx {
    /// Access token for the active account, refreshing it when needed.
    fn token(&self) -> anyhow::Result<Option<String>> {
        let (client, mut acc) = {
            let c = self.config.lock().unwrap();
            match c.active() {
                Some(a) => (auth::ClientCredentials::effective(&c.client), a.clone()),
                None => return Ok(None),
            }
        };
        if auth::ensure_token(&self.agent, &client, &mut acc)? {
            let mut c = self.config.lock().unwrap();
            if let Some(slot) = c
                .accounts
                .iter_mut()
                .find(|a| a.refresh_token == acc.refresh_token)
            {
                *slot = acc.clone();
            }
            c.save();
        }
        Ok(Some(acc.access_token))
    }
}

#[derive(Clone)]
struct Page {
    page: i32,
    title: String,
    /// What to load: a browse id, or a search query when page == 1.
    source: String,
    sections: Vec<Section>,
    /// Next page token for long personal lists (loaded on scroll).
    continuation: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Repeat {
    Off,
    All,
    One,
}

struct State {
    stack: Vec<Page>,
    queue: Vec<Item>,
    queue_idx: usize,
    shuffle: bool,
    repeat: Repeat,
    duration: f64,
    /// Recovery attempts for the current track.
    retries: u32,
    /// Position to continue from after recovering from a stream error.
    resume_at: Option<f64>,
    playing_requested: bool,
}

struct App {
    ui: slint::Weak<AppWindow>,
    ctx: Arc<Ctx>,
    player: Player,
    state: RefCell<State>,
    timer: Timer,
    rows: RefCell<Rc<VecModel<RowData>>>,
    loading_more: std::cell::Cell<bool>,
    sidebar: RefCell<Vec<Item>>,
    media: RefCell<Option<media::Media>>,
    /// Title/artist/cover of the current track, for the OS Now Playing widget.
    now_meta: RefCell<(String, String, String)>,
}

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// Runs `f` with the app on the UI thread.
fn with_app(f: impl FnOnce(&Rc<App>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = APP.with(|a| a.borrow().clone()) {
            f(&app);
        }
    });
}

/// Builds Home in YouTube Music's order, fetching the parts in parallel:
/// Listen again (local history), Quick picks (radio from what you played
/// last), the TV Music tab's personal shelves (Forgotten favorites, mixes),
/// New releases, your playlists, then the public music home.
fn home_sections(ctx: &Ctx, home_id: &str) -> anyhow::Result<Vec<Section>> {
    let token = ctx.token()?;
    let history = ctx.config.lock().unwrap().history.clone();
    let api = &ctx.api;
    let log = |what: &str, e: anyhow::Error| {
        eprintln!("home: {what} failed: {e:#}");
    };
    let (quick, tv, explore, playlists, public) = std::thread::scope(|sc| {
        let t = token.as_deref();
        let history = &history;
        let quick = sc.spawn(move || {
            // The taste profile is fairly expensive; reuse it for 20 minutes.
            let mut cache = ctx.taste.lock().unwrap();
            if let Some((at, taste)) = cache.as_ref()
                && at.elapsed() < Duration::from_secs(20 * 60)
            {
                return Ok::<_, anyhow::Error>(taste.clone());
            }
            let taste = Arc::new(taste::build(api, t, history, auth::now()));
            *cache = Some((std::time::Instant::now(), taste.clone()));
            Ok(taste)
        });
        let tv = sc.spawn(move || match t {
            Some(t) => api.tv_music_shelves(t, 18),
            None => Ok(vec![]),
        });
        let explore = sc.spawn(|| api.browse("FEmusic_explore"));
        let playlists = sc.spawn(move || match t {
            Some(t) => api.library_playlists(t),
            None => Ok(vec![]),
        });
        let public = sc.spawn(|| api.browse(home_id));
        (
            quick.join().unwrap(),
            tv.join().unwrap(),
            explore.join().unwrap(),
            playlists.join().unwrap(),
            public.join().unwrap(),
        )
    });

    // Google's own shelves (when the TV Music tab offers them) win over our
    // approximations; order follows YouTube Music.
    let mut tv = match tv {
        Ok(v) => v,
        Err(e) => {
            log("music shelves", e);
            vec![]
        }
    };
    let mut take_tv = |name: &str| -> Option<Section> {
        let i = tv.iter().position(|s| s.title.to_lowercase().contains(name))?;
        Some(tv.remove(i))
    };
    let google_listen_again = take_tv("listen again");
    let forgotten = take_tv("forgotten");
    let mut out = Vec::new();
    let taste = match quick {
        Ok(t) => Some(t),
        Err(e) => {
            log("taste", e);
            None
        }
    };
    match (google_listen_again, &taste) {
        (Some(s), _) => out.push(s),
        (None, Some(t)) if !t.listen_again.is_empty() => out.push(Section {
            title: "Listen again".into(),
            items: t.listen_again.clone(),
            carousel: true,
            more: None,
        }),
        _ => {}
    }
    if let Some(t) = &taste
        && !t.quick_picks.is_empty()
    {
        out.push(Section {
            title: "Quick picks".into(),
            items: t.quick_picks.clone(),
            carousel: true,
            more: None,
        });
    }
    out.extend(forgotten);
    out.extend(tv);
    match explore {
        Ok(secs) => {
            if let Some(mut s) = secs
                .into_iter()
                .find(|s| s.title.to_lowercase().starts_with("new albums"))
            {
                s.title = "New releases".into();
                out.push(s);
            }
        }
        Err(e) => log("new releases", e),
    }
    match playlists {
        Ok(items) if !items.is_empty() => out.push(Section {
            title: "Your playlists".into(),
            items,
            carousel: true,
            more: None,
        }),
        Ok(_) => {}
        Err(e) => log("playlists", e),
    }
    eprintln!(
        "home: {}",
        out.iter().map(|s| format!("{} ({})", s.title, s.items.len())).collect::<Vec<_>>().join(", ")
    );
    match public {
        Ok(secs) => out.extend(secs),
        Err(e) => {
            if out.is_empty() {
                return Err(e);
            }
            log("public home", e);
        }
    }
    Ok(out)
}

fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn item_data(it: &Item) -> ItemData {
    let (artist, rest) = match it.subtitle.split_once(" • ") {
        Some((a, r)) => (a.to_string(), format!(" • {r}")),
        None => (it.subtitle.clone(), String::new()),
    };
    ItemData {
        artist: artist.into(),
        rest: rest.into(),
        title: it.title.as_str().into(),
        subtitle: it.subtitle.as_str().into(),
        duration: it.duration.as_str().into(),
        thumb: Image::default(),
        kind: match it.kind {
            Kind::Song { .. } => 0,
            Kind::Browse { .. } => 1,
            Kind::Watch { .. } => 2,
        },
        playing: false,
    }
}

fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let r = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(url).spawn();
    if let Err(e) = r {
        eprintln!("could not open browser: {e}");
    }
}

fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    #[cfg(target_os = "macos")]
    let cmds: &[&[&str]] = &[&["pbcopy"]];
    #[cfg(target_os = "windows")]
    let cmds: &[&[&str]] = &[&["clip"]];
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmds: &[&[&str]] = &[&["wl-copy"], &["xclip", "-selection", "clipboard"], &["xsel", "-b", "-i"]];
    for cmd in cmds {
        if let Ok(mut child) = std::process::Command::new(cmd[0])
            .args(&cmd[1..])
            .stdin(std::process::Stdio::piped())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
            return;
        }
    }
}

impl App {
    fn ui(&self) -> AppWindow {
        self.ui.upgrade().expect("window alive")
    }

    // ------------------------------------------------------------ pages

    fn show_page(self: &Rc<Self>, page: Page, push: bool) {
        {
            let mut st = self.state.borrow_mut();
            if push {
                st.stack.push(page.clone());
            } else {
                st.stack.clear();
                st.stack.push(page.clone());
            }
        }
        let ui = self.ui();
        ui.set_page(page.page);
        ui.set_page_title(page.title.as_str().into());
        ui.set_can_go_back(self.state.borrow().stack.len() > 1);
        self.render_sections(&page.sections);
        if page.sections.is_empty() {
            self.load_page();
        }
    }

    fn render_sections(&self, sections: &[Section]) {
        let tgen = self.ctx.page_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let model = Rc::new(VecModel::<RowData>::default());
        self.ui().set_rows(ModelRc::from(model.clone()));
        *self.rows.borrow_mut() = model;
        for (si, s) in sections.iter().enumerate() {
            self.append_section_rows(si, s, 0, tgen);
        }
    }

    /// Appends rows for `section.items[from..]` (a header and carousel the
    /// first time) and requests their thumbnails.
    fn append_section_rows(&self, si: usize, section: &Section, from: usize, tgen: u64) {
        let model = self.rows.borrow().clone();
        let all_songs = section.items.iter().all(|i| matches!(i.kind, Kind::Song { .. }));
        let grid = section.carousel && all_songs;
        // Mixed shelves (songs and playlists) are shown as cards too.
        let all_browse = !grid
            && (section.carousel
                || section.items.iter().all(|i| !matches!(i.kind, Kind::Song { .. })));
        let chips = all_browse && section.items.iter().all(|i| i.thumb.is_empty());
        let empty = || ItemData::default();
        // (row index, index inside the row's items, url)
        let mut thumbs: Vec<(usize, Option<usize>, String)> = Vec::new();
        // Physical pixels: song rows show 48pt thumbnails, cards 148pt.
        let card_px = if grid { 96 } else { 296 };
        if from == 0 && !section.title.is_empty() && !grid {
            model.push(RowData {
                kind: 0,
                title: section.title.as_str().into(),
                more: section.more.is_some(),
                section: si as i32,
                ..Default::default()
            });
        }
        if grid {
            if from == 0 {
                let row = model.row_count();
                // Balanced: 4 columns, as many rows as needed up to 5.
                let rows = section.items.len().div_ceil(4).clamp(1, 5);
                model.push(RowData {
                    kind: 4,
                    index: rows as i32,
                    more: section.more.is_some(),
                    title: section.title.as_str().into(),
                    items: ModelRc::new(VecModel::from(
                        section.items.iter().map(item_data).collect::<Vec<_>>(),
                    )),
                    item: empty(),
                    section: si as i32,
                    ..Default::default()
                });
                for (ii, it) in section.items.iter().enumerate() {
                    if !it.thumb.is_empty() {
                        thumbs.push((row, Some(ii), it.thumb.clone()));
                    }
                }
            }
        } else if all_browse {
            if from == 0 {
                let row = model.row_count();
                model.push(RowData {
                    kind: if chips { 3 } else { 1 },
                    items: ModelRc::new(VecModel::from(
                        section.items.iter().map(item_data).collect::<Vec<_>>(),
                    )),
                    item: empty(),
                    section: si as i32,
                    ..Default::default()
                });
                for (ii, it) in section.items.iter().enumerate() {
                    if !it.thumb.is_empty() {
                        thumbs.push((row, Some(ii), it.thumb.clone()));
                    }
                }
            }
        } else {
            for (ii, it) in section.items.iter().enumerate().skip(from) {
                if !matches!(it.kind, Kind::Song { .. }) {
                    continue;
                }
                let row = model.row_count();
                model.push(RowData {
                    kind: 2,
                    item: item_data(it),
                    section: si as i32,
                    index: ii as i32,
                    ..Default::default()
                });
                if !it.thumb.is_empty() {
                    thumbs.push((row, None, it.thumb.clone()));
                }
            }
        }
        for (row, sub, url) in thumbs {
            let ctx = self.ctx.clone();
            let px = if sub.is_some() { card_px } else { 96 };
            self.ctx.thumbs.request(url, px, move |path| {
                with_app(move |app| {
                    if ctx.page_gen.load(Ordering::Relaxed) != tgen {
                        return;
                    }
                    let Ok(img) = Image::load_from_path(&path) else { return };
                    let rows = app.rows.borrow().clone();
                    let Some(mut r) = rows.row_data(row) else { return };
                    match sub {
                        None => {
                            r.item.thumb = img;
                            rows.set_row_data(row, r);
                        }
                        Some(i) => {
                            if let Some(mut it) = r.items.row_data(i) {
                                it.thumb = img;
                                r.items.set_row_data(i, it);
                            }
                        }
                    }
                });
            });
        }
    }

    /// Loads the next page of the current list when the user nears the end.
    fn load_more(self: &Rc<Self>) {
        let (cont, depth, source) = {
            let st = self.state.borrow();
            let Some(top) = st.stack.last() else { return };
            let Some(c) = top.continuation.clone() else { return };
            (c, st.stack.len(), top.source.clone())
        };
        if self.loading_more.replace(true) {
            return;
        }
        self.ui().set_loading(true);
        let ctx = self.ctx.clone();
        let tgen = self.ctx.page_gen.load(Ordering::Relaxed);
        std::thread::spawn(move || {
            let res = ctx.token().and_then(|t| {
                let t = t.ok_or_else(|| anyhow::anyhow!("signed out"))?;
                ctx.api.tv_page(&t, None, Some(&cont))
            });
            with_app(move |app| {
                app.loading_more.set(false);
                app.ui().set_loading(false);
                if app.ctx.page_gen.load(Ordering::Relaxed) != tgen {
                    return;
                }
                let (items, next) = match res {
                    Ok(r) => r,
                    Err(e) => {
                        app.set_status(&format!("{e:#}"));
                        return;
                    }
                };
                let section = {
                    let mut st = app.state.borrow_mut();
                    if st.stack.len() != depth {
                        return;
                    }
                    let Some(top) = st.stack.last_mut() else { return };
                    if top.source != source {
                        return;
                    }
                    top.continuation = next;
                    let n = top.sections.len();
                    let Some(sec) = top.sections.last_mut() else { return };
                    let from = sec.items.len();
                    sec.items.extend(items);
                    (n - 1, sec.clone(), from)
                };
                app.append_section_rows(section.0, &section.1, section.2, tgen);
            });
        });
    }

    fn set_status(&self, s: &str) {
        self.ui().set_status_text(s.into());
    }

    /// Loads the content of the top page in the background.
    fn load_page(self: &Rc<Self>) {
        let Some(page) = self.state.borrow().stack.last().cloned() else { return };
        if page.page == 1 && page.source.is_empty() {
            self.set_status("");
            return;
        }
        let depth = self.state.borrow().stack.len();
        self.ui().set_loading(true);
        self.set_status("");
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<(Vec<Section>, Option<String>)> {
                let api = &ctx.api;
                let mut next = None;
                let sections = match page.page {
                    1 => vec![Section {
                        title: String::new(),
                        items: api.search(&page.source)?,
                        ..Default::default()
                    }],
                    0 => home_sections(&ctx, &page.source)?,
                    2 => {
                        let Some(t) = ctx.token()? else {
                            anyhow::bail!("Sign in to see your library.");
                        };
                        let mut out = vec![Section {
                            title: "Playlists".into(),
                            items: api.library_playlists(&t)?,
                            ..Default::default()
                        }];
                        let (items, cont) = api.tv_page(&t, Some("VLLM"), None)?;
                        next = cont;
                        out.push(Section {
                            title: "Liked music".into(),
                            items,
                            ..Default::default()
                        });
                        out
                    }
                    _ => match page.source.strip_prefix(innertube::TV_PREFIX) {
                        Some(id) => {
                            let Some(t) = ctx.token()? else {
                                anyhow::bail!("Sign in to open this playlist.");
                            };
                            let (items, cont) = api.tv_page(&t, Some(id), None)?;
                            next = cont;
                            vec![Section {
                                title: String::new(),
                                items,
                                ..Default::default()
                            }]
                        }
                        None => api.browse(&page.source)?,
                    },
                };
                Ok((sections, next))
            })();
            with_app(move |app| {
                app.ui().set_loading(false);
                // Ignore if the user navigated away meanwhile.
                {
                    let st = app.state.borrow();
                    if st.stack.len() != depth
                        || st.stack.last().map(|p| &p.source) != Some(&page.source)
                    {
                        return;
                    }
                }
                match result {
                    Ok((sections, next)) => {
                        if sections.is_empty() {
                            app.set_status("Nothing here.");
                        }
                        if let Some(top) = app.state.borrow_mut().stack.last_mut() {
                            top.sections = sections.clone();
                            top.continuation = next;
                        }
                        app.render_sections(&sections);
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        app.set_status(&msg);
                        if msg.contains("sign in again") {
                            // Refresh token expired or revoked: ask to sign in.
                            app.add_account();
                            app.ui().set_signin_error(msg.into());
                        }
                    }
                }
            });
        });
    }

    fn navigate(self: &Rc<Self>, page: i32) {
        let (title, source) = match page {
            0 => ("Home", "FEmusic_home"),
            1 => ("Search", ""),
            4 => ("Explore", "FEmusic_explore"),
            _ => ("Library", "FEmusic_library_landing"),
        };
        self.ui().set_sidebar_selected(-1);
        let mut p = Page {
            page,
            title: title.into(),
            source: source.into(),
            sections: vec![],
            continuation: None,
        };
        if page == 1 {
            // Keep the last search when returning to the Search tab.
            let q = self.ui().get_search_text().to_string();
            p.source = q;
        }
        self.show_page(p, false);
    }

    fn go_back(self: &Rc<Self>) {
        let prev = {
            let mut st = self.state.borrow_mut();
            if st.stack.len() <= 1 {
                return;
            }
            st.stack.pop();
            st.stack.pop()
        };
        if let Some(p) = prev {
            self.show_page(p, true);
        }
    }

    fn search(self: &Rc<Self>, q: String) {
        let q = q.trim().to_string();
        if q.is_empty() {
            return;
        }
        self.show_page(
            Page {
                page: 1,
                title: "Search".into(),
                source: q,
                sections: vec![],
                continuation: None,
            },
            false,
        );
    }

    fn activate(self: &Rc<Self>, si: usize, ii: usize) {
        let (page_kind, section) = {
            let st = self.state.borrow();
            let Some(top) = st.stack.last() else { return };
            let Some(s) = top.sections.get(si) else { return };
            (top.page, s.clone())
        };
        let Some(item) = section.items.get(ii).cloned() else { return };
        match &item.kind {
            Kind::Song { video_id } => {
                if page_kind == 2 || page_kind == 3 || section.carousel {
                    // Library/playlist/album page: queue the whole list from here.
                    let songs: Vec<Item> = section
                        .items
                        .iter()
                        .filter(|i| matches!(i.kind, Kind::Song { .. }))
                        .cloned()
                        .collect();
                    let start = songs
                        .iter()
                        .position(|s| s.video_id() == Some(video_id))
                        .unwrap_or(0);
                    self.set_queue(songs, start);
                } else {
                    // Search/home: play the song, then fill the queue with its radio.
                    self.set_queue(vec![item.clone()], 0);
                    self.load_radio(video_id.clone(), None, true);
                }
            }
            Kind::Watch { video_id, playlist_id } => {
                self.set_queue(vec![], 0);
                self.load_radio(video_id.clone(), Some(playlist_id.clone()), false);
            }
            Kind::Browse { browse_id } => {
                self.show_page(
                    Page {
                        page: 3,
                        title: item.title.clone(),
                        source: browse_id.clone(),
                        sections: vec![],
                        continuation: None,
                    },
                    true,
                );
            }
        }
    }

    /// Opens the artist page for a song (looked up by name if the item
    /// carries no link).
    fn open_artist_of(self: &Rc<Self>, item: Item) {
        let name = item
            .subtitle
            .split(" • ")
            .next()
            .unwrap_or_default()
            .split([',', '&'])
            .next()
            .unwrap_or_default()
            .trim()
            .to_string();
        if !item.artist_id.is_empty() {
            self.show_artist(item.artist_id, name);
            return;
        }
        if name.is_empty() {
            return;
        }
        self.ui().set_loading(true);
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = ctx.api.find_artist(&name);
            with_app(move |app| {
                app.ui().set_loading(false);
                match res {
                    Ok(Some(id)) => app.show_artist(id, name),
                    Ok(None) => app.set_status(&format!("Couldn't find the artist \"{name}\".")),
                    Err(e) => app.set_status(&format!("{e:#}")),
                }
            });
        });
    }

    fn show_artist(self: &Rc<Self>, id: String, name: String) {
        self.ui().set_sidebar_selected(-1);
        self.show_page(
            Page {
                page: 3,
                title: name,
                source: id,
                sections: vec![],
                continuation: None,
            },
            true,
        );
    }

    fn open_artist(self: &Rc<Self>, si: usize, ii: usize) {
        let item = {
            let st = self.state.borrow();
            st.stack
                .last()
                .and_then(|p| p.sections.get(si))
                .and_then(|s| s.items.get(ii))
                .cloned()
        };
        if let Some(item) = item {
            self.open_artist_of(item);
        }
    }

    fn show_all(self: &Rc<Self>, si: usize) {
        let (title, more) = {
            let st = self.state.borrow();
            let Some(sec) = st.stack.last().and_then(|p| p.sections.get(si)) else { return };
            let Some(more) = sec.more.clone() else { return };
            let page_title = st.stack.last().map(|p| p.title.clone()).unwrap_or_default();
            let title = if sec.title.is_empty() || page_title.is_empty() || page_title == "Home" || page_title == "Explore" {
                sec.title.clone()
            } else {
                format!("{page_title} · {}", sec.title)
            };
            (title, more)
        };
        self.show_page(
            Page {
                page: 3,
                title,
                source: more,
                sections: vec![],
                continuation: None,
            },
            true,
        );
    }

    fn open_now_artist(self: &Rc<Self>) {
        let item = {
            let st = self.state.borrow();
            st.queue.get(st.queue_idx).cloned()
        };
        if let Some(item) = item {
            self.open_artist_of(item);
        }
    }

    // ------------------------------------------------------------ queue & playback

    fn load_radio(self: &Rc<Self>, video_id: String, playlist: Option<String>, append: bool) {
        let ctx = self.ctx.clone();
        let tgen = self.ctx.track_gen.load(Ordering::Relaxed);
        std::thread::spawn(move || {
            let res = ctx.api.radio(&video_id, playlist.as_deref());
            with_app(move |app| match res {
                Ok(items) => {
                    if append {
                        if app.ctx.track_gen.load(Ordering::Relaxed) != tgen + 1 {
                            return; // user already picked something else
                        }
                        let mut st = app.state.borrow_mut();
                        let first = st.queue.first().and_then(|i| i.video_id().map(str::to_string));
                        st.queue.extend(
                            items
                                .into_iter()
                                .filter(|i| i.video_id().map(str::to_string) != first),
                        );
                        drop(st);
                        app.render_queue();
                        app.prefetch_next();
                    } else if !items.is_empty() {
                        app.set_queue(items, 0);
                    } else {
                        app.set_status("This mix is empty.");
                    }
                }
                Err(e) => app.set_status(&format!("Couldn't load the queue: {e:#}")),
            });
        });
    }

    fn set_queue(self: &Rc<Self>, items: Vec<Item>, start: usize) {
        {
            let mut st = self.state.borrow_mut();
            st.queue = items;
            st.queue_idx = start;
        }
        self.render_queue();
        if !self.state.borrow().queue.is_empty() {
            self.play_index(start);
        }
    }

    fn render_queue(&self) {
        let st = self.state.borrow();
        let ui = self.ui();
        let model: Vec<ItemData> = st
            .queue
            .iter()
            .enumerate()
            .map(|(i, it)| {
                let mut d = item_data(it);
                d.playing = i == st.queue_idx;
                d
            })
            .collect();
        let vm = Rc::new(VecModel::from(model));
        ui.set_queue(ModelRc::from(vm.clone()));
        // Queue thumbnails are small and loaded lazily too.
        for (i, it) in st.queue.iter().enumerate().take(100) {
            if it.thumb.is_empty() {
                continue;
            }
            let weak = Rc::downgrade(&vm);
            let _ = weak; // VecModel is !Send; re-find it via the UI instead.
            self.ctx.thumbs.request(it.thumb.clone(), 96, move |path| {
                with_app(move |app| {
                    let Ok(img) = Image::load_from_path(&path) else { return };
                    let q = app.ui().get_queue();
                    if let Some(mut row) = q.row_data(i) {
                        row.thumb = img;
                        q.set_row_data(i, row);
                    }
                });
            });
        }
    }

    fn play_index(self: &Rc<Self>, idx: usize) {
        self.play_index_with(idx, false);
    }

    /// `gapless`: auto-advance at the end of a track, so the new one is
    /// appended after the audio still buffered instead of cutting it.
    fn play_index_with(self: &Rc<Self>, idx: usize, gapless: bool) {
        let item = {
            let mut st = self.state.borrow_mut();
            if idx >= st.queue.len() {
                return;
            }
            st.queue_idx = idx;
            st.retries = 0;
            st.resume_at = None;
            st.duration = 0.0;
            st.playing_requested = true;
            st.queue[idx].clone()
        };
        let Some(video_id) = item.video_id().map(str::to_string) else { return };
        let tgen = self.ctx.track_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let ui = self.ui();
        let mut now = item_data(&item);
        // Bigger art for the player bar.
        ui.set_has_track(true);
        ui.set_buffering(true);
        ui.set_playing(true);
        ui.set_position(0.0);
        ui.set_duration(0.0);
        ui.set_position_text("0:00".into());
        ui.set_duration_text(item.duration.as_str().into());
        now.playing = true;
        ui.set_now(now);
        *self.now_meta.borrow_mut() = (item.title.clone(), item.subtitle.clone(), item.thumb.clone());
        {
            let now = auth::now();
            let mut c = self.ctx.config.lock().unwrap();
            let mut entry = match c.history.iter().position(|h| h.video_id == video_id) {
                Some(i) => c.history.remove(i),
                None => config::HistoryEntry::default(),
            };
            entry.video_id = video_id.clone();
            entry.title = item.title.clone();
            entry.subtitle = item.subtitle.clone();
            entry.thumb = item.thumb.clone();
            entry.duration = item.duration.clone();
            entry.plays.retain(|t| now.saturating_sub(*t) < 60 * 86_400);
            entry.plays.push(now);
            c.history.insert(0, entry);
            c.history.truncate(300);
            c.save();
        }
        self.media_update(Some(0.0));
        self.update_queue_highlight();
        self.load_like_status();
        if !item.thumb.is_empty() {
            let ctx = self.ctx.clone();
            self.ctx.thumbs.request(item.thumb.clone(), 104, move |path| {
                with_app(move |app| {
                    if ctx.track_gen.load(Ordering::Relaxed) != tgen {
                        return;
                    }
                    if let Ok(img) = Image::load_from_path(&path) {
                        let ui = app.ui();
                        let mut n = ui.get_now();
                        n.thumb = img;
                        ui.set_now(n);
                    }
                });
            });
        }
        if !gapless {
            self.player.send(Command::Stop);
        }
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = ctx.resolver.resolve(&video_id);
            with_app(move |app| {
                if app.ctx.track_gen.load(Ordering::Relaxed) != tgen {
                    return;
                }
                match res {
                    Ok(stream) => {
                        let paused = !app.state.borrow().playing_requested;
                        app.ui().set_quality(stream.quality.as_str().into());
                        app.player.send(Command::Load {
                            url: stream.url,
                            start_paused: paused,
                            append: gapless,
                        });
                    }
                    Err(e) => {
                        app.ui().set_buffering(false);
                        app.set_status(&format!("Can't play \"{}\": {e:#}", item.title));
                        app.skip_after_error();
                    }
                }
            });
        });
        self.prefetch_next();
        self.start_timer();
    }

    fn current_video_id(&self) -> Option<String> {
        let st = self.state.borrow();
        st.queue
            .get(st.queue_idx)
            .and_then(|i| i.video_id().map(str::to_string))
    }

    /// Looks up whether the current song is liked/disliked.
    fn load_like_status(self: &Rc<Self>) {
        self.ui().set_like_status(0);
        let Some(id) = self.current_video_id() else { return };
        let tgen = self.ctx.track_gen.load(Ordering::Relaxed);
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let Ok(Some(t)) = ctx.token() else { return };
            let Ok(status) = ctx.api.like_status(&t, &id) else { return };
            with_app(move |app| {
                if app.ctx.track_gen.load(Ordering::Relaxed) == tgen {
                    app.ui().set_like_status(match status.as_str() {
                        "LIKE" => 1,
                        "DISLIKE" => -1,
                        _ => 0,
                    });
                }
            });
        });
    }

    /// Thumbs up/down. Pressing the active one removes the rating; a dislike
    /// skips the song, like YouTube Music.
    fn rate(self: &Rc<Self>, up: bool) {
        let Some(id) = self.current_video_id() else { return };
        let ui = self.ui();
        let current = ui.get_like_status();
        let (new_ui, status) = match (up, current) {
            (true, 1) | (false, -1) => (0, "INDIFFERENT"),
            (true, _) => (1, "LIKE"),
            (false, _) => (-1, "DISLIKE"),
        };
        ui.set_like_status(new_ui);
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = ctx
                .token()
                .and_then(|t| ctx.api.set_like(&t.ok_or_else(|| anyhow::anyhow!("signed out"))?, &id, status));
            if let Err(e) = res {
                with_app(move |app| {
                    app.set_status(&format!("Couldn't save rating: {e:#}"));
                    app.ui().set_like_status(current);
                });
            }
        });
        if new_ui == -1 {
            self.next(true);
        }
    }

    fn update_queue_highlight(&self) {
        let ui = self.ui();
        let q = ui.get_queue();
        let cur = self.state.borrow().queue_idx;
        for i in 0..q.row_count() {
            if let Some(mut r) = q.row_data(i)
                && r.playing != (i == cur)
            {
                r.playing = i == cur;
                q.set_row_data(i, r);
            }
        }
    }

    fn next_index(&self, user: bool) -> Option<usize> {
        let st = self.state.borrow();
        let n = st.queue.len();
        if n == 0 {
            return None;
        }
        if st.repeat == Repeat::One && !user {
            return Some(st.queue_idx);
        }
        if st.shuffle && n > 1 {
            // Cheap pseudo-random pick that avoids the current track.
            let seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as usize)
                .unwrap_or(1);
            let mut j = seed % n;
            if j == st.queue_idx {
                j = (j + 1) % n;
            }
            return Some(j);
        }
        if st.queue_idx + 1 < n {
            Some(st.queue_idx + 1)
        } else if st.repeat == Repeat::All {
            Some(0)
        } else {
            None
        }
    }

    /// Queue ran out: append recommendations based on the last track and
    /// keep playing, like YouTube Music's autoplay.
    fn autoplay(self: &Rc<Self>) {
        let (seed, known): (Option<String>, std::collections::HashSet<String>) = {
            let st = self.state.borrow();
            (
                st.queue
                    .get(st.queue_idx)
                    .and_then(|i| i.video_id().map(str::to_string)),
                st.queue
                    .iter()
                    .filter_map(|i| i.video_id().map(str::to_string))
                    .collect(),
            )
        };
        let Some(seed) = seed else { return };
        self.ui().set_buffering(true);
        let tgen = self.ctx.track_gen.load(Ordering::Relaxed);
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = ctx.api.radio(&seed, None);
            with_app(move |app| {
                if app.ctx.track_gen.load(Ordering::Relaxed) != tgen {
                    return; // the user started something else meanwhile
                }
                app.ui().set_buffering(false);
                let fresh: Vec<Item> = match res {
                    Ok(items) => items
                        .into_iter()
                        .filter(|i| i.video_id().is_some_and(|v| !known.contains(v)))
                        .collect(),
                    Err(e) => {
                        app.set_status(&format!("Couldn't load recommendations: {e:#}"));
                        vec![]
                    }
                };
                if fresh.is_empty() {
                    app.ui().set_playing(false);
                    app.state.borrow_mut().playing_requested = false;
                    app.media_update(None);
                    return;
                }
                let next = {
                    let mut st = app.state.borrow_mut();
                    let n = st.queue.len();
                    st.queue.extend(fresh);
                    n
                };
                app.render_queue();
                app.play_index_with(next, true);
            });
        });
    }

    fn prefetch_next(&self) {
        let st = self.state.borrow();
        if st.shuffle {
            return;
        }
        if let Some(id) = st.queue.get(st.queue_idx + 1).and_then(|i| i.video_id()) {
            self.ctx.resolver.prefetch(id);
        }
    }

    fn next(self: &Rc<Self>, user: bool) {
        match self.next_index(user) {
            Some(i) => self.play_index_with(i, !user),
            None if self.state.borrow().repeat == Repeat::Off && !self.state.borrow().queue.is_empty() => {
                self.autoplay()
            }
            None => {
                let ui = self.ui();
                ui.set_playing(false);
                self.state.borrow_mut().playing_requested = false;
                self.media_update(None);
            }
        }
    }

    fn prev(self: &Rc<Self>) {
        if self.player.position() > 3.0 {
            self.player.send(Command::Seek(0.0));
            return;
        }
        let idx = self.state.borrow().queue_idx;
        self.play_index(idx.saturating_sub(1));
    }

    fn skip_after_error(self: &Rc<Self>) {
        // Avoid tight loops through a queue of unplayable tracks.
        let app = self.clone();
        Timer::single_shot(Duration::from_millis(1500), move || app.next(true));
    }

    fn media_update(&self, duration: Option<f64>) {
        let ui = self.ui();
        if let Some(m) = self.media.borrow_mut().as_mut() {
            if !ui.get_has_track() {
                m.set_stopped();
                return;
            }
            if let Some(d) = duration {
                let (t, a, c) = self.now_meta.borrow().clone();
                m.set_track(&t, &a, &c, Some(d));
            }
            m.set_playing(ui.get_playing(), self.player.position());
        }
    }

    fn on_media_event(self: &Rc<Self>, ev: souvlaki::MediaControlEvent) {
        use souvlaki::{MediaControlEvent as E, SeekDirection};
        let playing = self.ui().get_playing();
        match ev {
            E::Play if !playing => self.toggle_play(),
            E::Pause | E::Stop if playing => self.toggle_play(),
            E::Toggle => self.toggle_play(),
            E::Next => self.next(true),
            E::Previous => self.prev(),
            E::SetPosition(p) => self.seek_to(p.0.as_secs_f64()),
            E::Seek(dir) | E::SeekBy(dir, _) => {
                let d = if dir == SeekDirection::Forward { 10.0 } else { -10.0 };
                self.seek_to(self.player.position() + d);
            }
            _ => {}
        }
    }

    fn seek_to(&self, secs: f64) {
        let secs = secs.max(0.0);
        self.player.send(Command::Seek(secs));
        self.ui().set_position(secs as f32);
        if let Some(m) = self.media.borrow_mut().as_mut() {
            m.set_playing(self.ui().get_playing(), secs);
        }
    }

    fn toggle_play(self: &Rc<Self>) {
        let ui = self.ui();
        if !ui.get_has_track() {
            return;
        }
        let playing = !ui.get_playing();
        ui.set_playing(playing);
        self.state.borrow_mut().playing_requested = playing;
        self.player
            .send(if playing { Command::Play } else { Command::Pause });
        self.media_update(None);
        if playing {
            self.start_timer();
        }
    }

    fn start_timer(self: &Rc<Self>) {
        if self.timer.running() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.timer
            .start(TimerMode::Repeated, Duration::from_millis(250), move || {
                let Some(app) = weak.upgrade() else { return };
                let ui = app.ui();
                if app.player.is_paused() {
                    if !ui.get_playing() && !ui.get_buffering() {
                        app.timer.stop(); // idle: no wakeups at all
                    }
                    return;
                }
                let pos = app.player.position();
                ui.set_position(pos as f32);
                ui.set_position_text(fmt_time(pos).into());
            });
    }

    fn on_player_event(self: &Rc<Self>, ev: Event) {
        let ui = self.ui();
        match ev {
            Event::Started { duration } => {
                ui.set_buffering(false);
                self.state.borrow_mut().duration = duration;
                ui.set_duration(duration as f32);
                if duration > 0.0 {
                    ui.set_duration_text(fmt_time(duration).into());
                }
                self.media_update(Some(duration));
                if let Some(p) = self.state.borrow_mut().resume_at.take() {
                    self.seek_to(p);
                }
                self.set_status("");
            }
            Event::Ended => self.next(false),
            Event::Error(e) => {
                ui.set_buffering(false);
                eprintln!("playback error: {e}");
                // Stream hiccup or expired link: fetch a fresh link and
                // continue where we were (not from the start), up to 3 times.
                let pos = self.player.position();
                let retry = {
                    let st = self.state.borrow();
                    st.retries < 3
                };
                let id = {
                    let st = self.state.borrow();
                    st.queue
                        .get(st.queue_idx)
                        .and_then(|i| i.video_id().map(str::to_string))
                };
                if retry && let Some(id) = id {
                    self.ctx.resolver.invalidate(&id);
                    let (idx, retries) = {
                        let st = self.state.borrow();
                        (st.queue_idx, st.retries)
                    };
                    self.play_index(idx);
                    let mut st = self.state.borrow_mut();
                    st.retries = retries + 1;
                    st.resume_at = (pos > 1.0).then_some(pos);
                    return;
                }
                self.set_status(&format!("Playback error: {e}"));
                self.skip_after_error();
            }
        }
    }

    // ------------------------------------------------------------ equalizer

    fn apply_eq_from_ui(&self) {
        let ui = self.ui();
        let gains: Vec<f32> = ui.get_eq_gains().iter().collect();
        let eq = &self.player.eq;
        eq.set_enabled(ui.get_eq_enabled());
        eq.set_preamp(ui.get_eq_preamp());
        for (i, g) in gains.iter().enumerate() {
            eq.set_gain(i, *g);
        }
        let mut c = self.ctx.config.lock().unwrap();
        c.eq_enabled = ui.get_eq_enabled();
        c.eq_preamp = ui.get_eq_preamp();
        for (i, g) in gains.iter().enumerate().take(10) {
            c.eq_gains[i] = *g;
        }
        c.save();
    }

    fn eq_preset(&self, i: usize) {
        let Some((_, gains)) = config::PRESETS.get(i) else { return };
        let ui = self.ui();
        ui.set_eq_gains(ModelRc::new(VecModel::from(gains.to_vec())));
        ui.set_eq_enabled(true);
        // Headroom so boosts don't clip.
        let max = gains.iter().cloned().fold(0.0f32, f32::max);
        ui.set_eq_preamp(-(max * 0.5).round());
        self.apply_eq_from_ui();
    }

    // ------------------------------------------------------------ accounts

    fn render_accounts(&self) {
        let ui = self.ui();
        let c = self.ctx.config.lock().unwrap();
        let list: Vec<AccountData> = c
            .accounts
            .iter()
            .enumerate()
            .map(|(i, a)| AccountData {
                name: a.name.as_str().into(),
                byline: a.byline.as_str().into(),
                photo: Image::default(),
                active: i == c.active_account,
            })
            .collect();
        ui.set_signed_in(c.active().is_some());
        ui.set_active_account(list.get(c.active_account).cloned().unwrap_or_default());
        ui.set_accounts(ModelRc::new(VecModel::from(list)));
        let photos: Vec<(usize, String)> = c
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| !a.photo_url.is_empty())
            .map(|(i, a)| (i, a.photo_url.clone()))
            .collect();
        drop(c);
        for (i, url) in photos {
            self.ctx.thumbs.request(url, 80, move |path| {
                with_app(move |app| {
                    let Ok(img) = Image::load_from_path(&path) else { return };
                    let ui = app.ui();
                    let accs = ui.get_accounts();
                    if let Some(mut a) = accs.row_data(i) {
                        a.photo = img.clone();
                        let active = a.active;
                        accs.set_row_data(i, a.clone());
                        if active {
                            ui.set_active_account(a);
                        }
                    }
                });
            });
        }
    }

    /// Sidebar: Liked music, then the 10 most recent playlists.
    fn load_sidebar(self: &Rc<Self>) {
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let items = match ctx.token() {
                Ok(Some(t)) => ctx.api.library_playlists(&t).unwrap_or_default(),
                _ => Vec::new(),
            };
            with_app(move |app| {
                let items: Vec<Item> = items.into_iter().take(11).collect();
                let model: Vec<ItemData> = items.iter().map(item_data).collect();
                app.ui().set_sidebar_playlists(ModelRc::new(VecModel::from(model)));
                *app.sidebar.borrow_mut() = items;
            });
        });
    }

    fn open_sidebar_playlist(self: &Rc<Self>, i: usize) {
        let Some(item) = self.sidebar.borrow().get(i).cloned() else { return };
        let Kind::Browse { browse_id } = item.kind else { return };
        self.show_page(
            Page {
                page: 3,
                title: item.title.clone(),
                source: browse_id,
                sections: vec![],
                continuation: None,
            },
            false,
        );
        self.ui().set_sidebar_selected(i as i32);
    }

    /// Fills in name/photo for accounts saved without them.
    fn refresh_account_info(self: &Rc<Self>) {
        let needs = {
            let c = self.ctx.config.lock().unwrap();
            c.active().is_some_and(|a| a.photo_url.is_empty())
        };
        if !needs {
            return;
        }
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let Ok(Some(token)) = ctx.token() else { return };
            let Ok(info) = ctx.api.account_info(&token) else { return };
            {
                let mut c = ctx.config.lock().unwrap();
                let i = c.active_account;
                if let Some(a) = c.accounts.get_mut(i) {
                    a.name = info.name;
                    a.byline = info.handle;
                    a.photo_url = info.photo;
                }
                c.save();
            }
            with_app(|app| app.render_accounts());
        });
    }

    fn add_account(self: &Rc<Self>) {
        let ui = self.ui();
        ui.set_signin_error("".into());
        let creds = auth::ClientCredentials::effective(&self.ctx.config.lock().unwrap().client);
        if !creds.is_set() {
            ui.set_client_id(creds.client_id.as_str().into());
            ui.set_client_secret(creds.client_secret.as_str().into());
            ui.set_signin_step(1);
            return;
        }
        self.start_device_flow();
    }

    fn save_client(self: &Rc<Self>) {
        let ui = self.ui();
        {
            let mut c = self.ctx.config.lock().unwrap();
            c.client.client_id = ui.get_client_id().trim().to_string();
            c.client.client_secret = ui.get_client_secret().trim().to_string();
            c.save();
        }
        self.start_device_flow();
    }

    fn start_device_flow(self: &Rc<Self>) {
        let ui = self.ui();
        ui.set_signin_step(3);
        ui.set_signin_error("".into());
        let cancel = Arc::new(AtomicBool::new(false));
        *self.ctx.signin_cancel.lock().unwrap() = cancel.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let creds = auth::ClientCredentials::effective(&ctx.config.lock().unwrap().client);
            let code = match auth::request_device_code(&ctx.agent, &creds) {
                Ok(c) => c,
                Err(e) => {
                    with_app(move |app| {
                        let ui = app.ui();
                        ui.set_signin_step(1);
                        ui.set_signin_error(format!("{e:#}").into());
                    });
                    return;
                }
            };
            let (user_code, url) = (code.user_code.clone(), code.verification_url.clone());
            with_app(move |app| {
                let ui = app.ui();
                ui.set_device_code(user_code.as_str().into());
                ui.set_device_url(url.as_str().into());
                ui.set_signin_step(2);
                open_url(&url);
            });
            let c2 = cancel.clone();
            let result = auth::wait_for_approval(&ctx.agent, &creds, &code, &move || {
                c2.load(Ordering::Relaxed)
            })
            .map(|mut acc| {
                // The profile lookup is cosmetic; keep the sign-in even if it fails.
                match ctx.api.account_info(&acc.access_token) {
                    Ok(info) => {
                        acc.name = info.name;
                        acc.byline = info.handle;
                        acc.photo_url = info.photo;
                    }
                    Err(e) => {
                        eprintln!("account info failed: {e:#}");
                        acc.name = "Google account".into();
                    }
                }
                acc
            });
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            with_app(move |app| match result {
                Ok(acc) => app.finish_signin(acc),
                Err(e) => {
                    let ui = app.ui();
                    ui.set_signin_step(4);
                    ui.set_signin_error(format!("{e:#}").into());
                }
            });
        });
    }

    fn finish_signin(self: &Rc<Self>, acc: Account) {
        {
            let mut c = self.ctx.config.lock().unwrap();
            // Same channel signed in again: replace it.
            if let Some(i) = c
                .accounts
                .iter()
                .position(|a| a.name == acc.name && a.byline == acc.byline)
            {
                c.accounts[i] = acc;
                c.active_account = i;
            } else {
                c.accounts.push(acc);
                c.active_account = c.accounts.len() - 1;
            }
            c.save();
        }
        self.ui().set_signin_step(0);
        self.render_accounts();
        self.load_sidebar();
        self.navigate(0);
    }

    fn switch_account(self: &Rc<Self>, i: usize) {
        {
            let mut c = self.ctx.config.lock().unwrap();
            if i >= c.accounts.len() {
                return;
            }
            c.active_account = i;
            c.save();
        }
        self.render_accounts();
        self.load_sidebar();
        let page = self.ui().get_page();
        self.navigate(if page == 3 { 0 } else { page });
    }

    fn remove_account(self: &Rc<Self>, i: usize) {
        {
            let mut c = self.ctx.config.lock().unwrap();
            if i >= c.accounts.len() {
                return;
            }
            c.accounts.remove(i);
            if c.active_account >= c.accounts.len() {
                c.active_account = c.accounts.len().saturating_sub(1);
            }
            c.save();
        }
        self.render_accounts();
        self.navigate(0);
    }
}

fn main() -> anyhow::Result<()> {
    config::migrate_dirs();
    let cfg = Config::load();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_body(Some(Duration::from_secs(30)))
        .build()
        .into();

    // macOS: draw under a transparent title bar, like most modern Mac apps.
    #[cfg(target_os = "macos")]
    {
        use slint::winit_030::winit::platform::macos::WindowAttributesExtMacOS;
        slint::BackendSelector::new()
            .with_winit_window_attributes_hook(|a| {
                a.with_titlebar_transparent(true)
                    .with_fullsize_content_view(true)
                    .with_title_hidden(true)
            })
            .select()?;
    }
    let ctx_cell: Arc<std::sync::OnceLock<std::sync::Weak<Ctx>>> = Default::default();
    let ui = AppWindow::new()?;
    ui.set_inline_titlebar(cfg!(target_os = "macos"));
    let ctx = Arc::new(Ctx {
        api: Client::new(agent.clone()),
        resolver: Resolver::new(
            agent.clone(),
            cfg.ytdlp_path.clone(),
            |msg| {
                let msg = msg.to_string();
                with_app(move |app| app.set_status(&msg));
            },
            {
                let cell = ctx_cell.clone();
                move || cell.get()?.upgrade()?.token().ok().flatten()
            },
        ),
        thumbs: thumbs::Loader::new(agent.clone(), config::cache_dir().join("thumbs")),
        agent: agent.clone(),
        config: Mutex::new(cfg.clone()),
        page_gen: AtomicU64::new(0),
        track_gen: AtomicU64::new(0),
        signin_cancel: Mutex::new(Arc::new(AtomicBool::new(false))),
        taste: Mutex::new(None),
    });

    let _ = ctx_cell.set(Arc::downgrade(&ctx));
    let player = Player::new(agent, |ev| with_app(move |app| app.on_player_event(ev)))?;
    player.set_volume(cfg.volume);
    player.eq.set_enabled(cfg.eq_enabled);
    player.eq.set_preamp(cfg.eq_preamp);
    for (i, g) in cfg.eq_gains.iter().enumerate() {
        player.eq.set_gain(i, *g);
    }
    ui.set_volume(cfg.volume);
    ui.set_eq_enabled(cfg.eq_enabled);
    ui.set_eq_preamp(cfg.eq_preamp);
    ui.set_eq_gains(ModelRc::new(VecModel::from(cfg.eq_gains.to_vec())));

    let app = Rc::new(App {
        ui: ui.as_weak(),
        ctx,
        player,
        state: RefCell::new(State {
            stack: vec![],
            queue: vec![],
            queue_idx: 0,
            shuffle: false,
            repeat: Repeat::Off,
            duration: 0.0,
            retries: 0,
            resume_at: None,
            playing_requested: false,
        }),
        timer: Timer::default(),
        rows: RefCell::new(Rc::new(VecModel::default())),
        loading_more: std::cell::Cell::new(false),
        sidebar: RefCell::new(Vec::new()),
        media: RefCell::new(None),
        now_meta: RefCell::new(Default::default()),
    });
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));

    macro_rules! cb {
        ($on:ident, |$app:ident $(, $arg:ident)*| $body:expr) => {{
            let w = Rc::downgrade(&app);
            ui.$on(move |$($arg),*| {
                if let Some($app) = w.upgrade() {
                    $body
                }
            });
        }};
    }

    cb!(on_navigate, |a, p| a.navigate(p));
    cb!(on_go_back, |a| a.go_back());
    cb!(on_search, |a, q| a.search(q.to_string()));
    cb!(on_activate, |a, s, i| a.activate(s as usize, i as usize));
    cb!(on_toggle_play, |a| a.toggle_play());
    cb!(on_like, |a| a.rate(true));
    cb!(on_dislike, |a| a.rate(false));
    cb!(on_next, |a| a.next(true));
    cb!(on_prev, |a| a.prev());
    cb!(on_seek, |a, s| a.seek_to(s as f64));
    cb!(on_toggle_maximize, |a| {
        use slint::winit_030::WinitWindowAccessor;
        let _ = a.ui().window().with_winit_window(|w| w.set_maximized(!w.is_maximized()));
    });
    cb!(on_set_volume, |a, v| {
        a.player.set_volume(v);
        let mut c = a.ctx.config.lock().unwrap();
        c.volume = v;
        c.save();
    });
    cb!(on_toggle_shuffle, |a| {
        let s = !a.state.borrow().shuffle;
        a.state.borrow_mut().shuffle = s;
        a.ui().set_shuffle(s);
    });
    cb!(on_cycle_repeat, |a| {
        let r = match a.state.borrow().repeat {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        };
        a.state.borrow_mut().repeat = r;
        a.ui().set_repeat_mode(r as i32);
    });
    cb!(on_play_queue_index, |a, i| a.play_index(i as usize));
    cb!(on_eq_changed, |a| a.apply_eq_from_ui());
    cb!(on_eq_preset, |a, i| a.eq_preset(i as usize));
    cb!(on_switch_account, |a, i| a.switch_account(i as usize));
    cb!(on_add_account, |a| a.add_account());
    cb!(on_remove_account, |a, i| a.remove_account(i as usize));
    cb!(on_save_client, |a| a.save_client());
    cb!(on_load_more, |a| a.load_more());
    cb!(on_open_artist, |a, s, i| a.open_artist(s as usize, i as usize));
    cb!(on_open_now_artist, |a| a.open_now_artist());
    cb!(on_show_all, |a, si| a.show_all(si as usize));
    cb!(on_open_sidebar_playlist, |a, i| a.open_sidebar_playlist(i as usize));
    cb!(on_drag_window, |a| {
        use slint::winit_030::WinitWindowAccessor;
        let _ = a.ui().window().with_winit_window(|w| w.drag_window());
    });
    cb!(on_start_signin, |a| a.add_account());
    cb!(on_open_device_url, |a| open_url(&a.ui().get_device_url()));
    cb!(on_copy_code, |a| copy_to_clipboard(&a.ui().get_device_code()));
    cb!(on_cancel_signin, |a| {
        a.ctx.signin_cancel.lock().unwrap().store(true, Ordering::Relaxed);
        a.ui().set_signin_step(0);
    });

    app.render_accounts();
    app.refresh_account_info();
    app.load_sidebar();
    app.navigate(0);
    // First run: offer sign-in (the user can skip and browse anonymously).
    if app.ctx.config.lock().unwrap().accounts.is_empty() {
        app.ui().set_signin_step(4);
    }

    {
        let w = Rc::downgrade(&app);
        Timer::single_shot(Duration::from_millis(50), move || {
            let Some(app) = w.upgrade() else { return };
            #[cfg(target_os = "windows")]
            let hwnd = {
                use slint::winit_030::WinitWindowAccessor;
                use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
                app.ui().window().with_winit_window(|w| match w.window_handle().map(|h| h.as_raw()) {
                    Ok(RawWindowHandle::Win32(h)) => Some(h.hwnd.get() as *mut std::ffi::c_void),
                    _ => None,
                }).flatten()
            };
            #[cfg(not(target_os = "windows"))]
            let hwnd = None;
            let m = media::Media::new(hwnd, |ev| with_app(move |app| app.on_media_event(ev)));
            *app.media.borrow_mut() = Some(m);
        });
    }

    ui.run()?;
    APP.with(|a| a.borrow_mut().take());
    Ok(())
}
