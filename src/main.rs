mod audio;
mod daemon;
mod lastfm;
mod remote;
mod sources;
mod ui;

use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent,
    MouseEventKind,
};
use ratatui::widgets::TableState;
use serde_json::{json, Value};

use remote::Remote;

/// Where the background player listens.
pub fn socket_path() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
    home.join(".muzik").join("sock")
}

/// Where played YouTube tracks are cached, so a song never downloads twice.
pub fn music_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
    home.join("Downloads").join("music")
}

/// Maps YouTube id to saved file name, since file names no longer carry the id.
fn index_path() -> PathBuf {
    music_dir().join(".muzik.json")
}

static INDEX_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn read_index() -> serde_json::Map<String, Value> {
    std::fs::read_to_string(index_path())
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

/// A saved audio file for this YouTube id, if one is already in the music dir.
pub fn cached_audio(id: &str) -> Option<PathBuf> {
    let name = read_index().get(id)?.as_str()?.to_string();
    let path = music_dir().join(name);
    path.is_file().then_some(path)
}

/// Move a saved song to the Trash and drop it from the index, so playing
/// that video again downloads it afresh. Only files in the music folder.
pub fn trash_saved(path: &std::path::Path) -> Result<(), String> {
    let dir = music_dir();
    if path.parent() != Some(dir.as_path()) || !path.is_file() {
        return Err("not a saved song".into());
    }
    let name = path.file_name().and_then(|n| n.to_str()).ok_or("bad file name")?.to_string();
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or("no HOME")?;
    let trash = home.join(".Trash");
    let mut to = trash.join(&name);
    if to.exists() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        to = trash.join(format!("{stamp} {name}"));
    }
    std::fs::rename(path, &to).map_err(|e| e.to_string())?;
    let _guard = INDEX_LOCK.lock().map_err(|_| "index lock poisoned")?;
    let mut index = read_index();
    index.retain(|_, v| v.as_str() != Some(name.as_str()));
    let text = serde_json::to_string_pretty(&Value::Object(index)).map_err(|e| e.to_string())?;
    std::fs::write(index_path(), text).map_err(|e| e.to_string())
}

/// Side of the square cover art kept in memory, in pixels.
pub const ART: usize = 48;

/// The YouTube video a track's cover comes from: its own, or, for a saved
/// file, the one the index says it was downloaded from.
fn art_id(kind: &Kind) -> Option<String> {
    match kind {
        Kind::YouTube(id) => Some(id.clone()),
        Kind::Local(path) => {
            let name = std::path::Path::new(path).file_name()?.to_str()?.to_string();
            let mut ids: Vec<String> =
                read_index().into_iter().filter(|(_, v)| v.as_str() == Some(name.as_str())).map(|(k, _)| k).collect();
            ids.sort();
            ids.into_iter().next()
        }
        Kind::Radio(_) => None,
    }
}

/// Download a video thumbnail and cut its middle square down to ART x ART.
fn fetch_art(id: &str) -> Option<Vec<[u8; 3]>> {
    let url = format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg");
    let reply = ureq::get(&url).timeout(Duration::from_secs(10)).call().ok()?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(reply.into_reader(), 4 << 20), &mut bytes).ok()?;
    let img = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg).ok()?.to_rgb8();
    // hqdefault letterboxes 16:9 videos into 4:3 with black bars: skip the bars,
    // then take the square in the middle of the picture.
    let content = (img.width() * 9 / 16).min(img.height());
    let side = img.width().min(content);
    let (x, y) = ((img.width() - side) / 2, (img.height() - side) / 2);
    let square = image::imageops::crop_imm(&img, x, y, side, side).to_image();
    let small = image::imageops::resize(&square, ART as u32, ART as u32, image::imageops::FilterType::Triangle);
    Some(small.pixels().map(|p| p.0).collect())
}

/// Bytes the music folder's files take, and the size and free space of its disk.
pub fn folder_space() -> (u64, u64, u64) {
    let dir = music_dir();
    let used = std::fs::read_dir(&dir)
        .map(|entries| entries.flatten().filter_map(|e| e.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum())
        .unwrap_or(0);
    let (mut total, mut free) = (0, 0);
    if let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) {
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0 {
            total = st.f_blocks as u64 * st.f_frsize as u64;
            free = st.f_bavail as u64 * st.f_frsize as u64;
        }
    }
    (used, total, free)
}

/// A byte count for people: "131 MB", "4.2 GB".
pub fn human_size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e12 {
        format!("{:.1} TB", b / 1e12)
    } else if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.0} MB", b / 1e6)
    } else {
        format!("{:.0} KB", b / 1e3)
    }
}

/// Lowercase words joined by underscores; apostrophes vanish, other punctuation separates.
fn snake(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if !matches!(c, '\'' | '’' | '\u{300}'..='\u{36f}') && !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_end_matches('_').to_string()
}

/// Drop "(Official Video)", "[Remastered]" and the like.
pub fn strip_brackets(text: &str) -> String {
    let mut depth = 0usize;
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// File stem "artist-song" in snake case, from whatever YouTube knows about the video.
pub fn track_stem(artist: &str, track: &str, uploader: &str, title: &str) -> String {
    let title = strip_brackets(title);
    let track = strip_brackets(track);
    let mut parts: Vec<String> = Vec::new();
    for sep in [" - ", " – ", " — ", "|", "｜"] {
        if title.contains(sep) {
            for part in title.split(sep).map(snake).filter(|p| !p.is_empty()) {
                if parts.last() != Some(&part) {
                    parts.push(part);
                }
            }
            break;
        }
    }
    let (artist, song) = if !snake(artist).is_empty() && !snake(&track).is_empty() {
        (snake(artist), snake(&track))
    } else if parts.len() >= 2 {
        (parts[0].clone(), parts[1].clone())
    } else {
        let uploader = uploader.trim_end_matches(" - Topic").trim_end_matches("VEVO").trim_end_matches(" Official");
        (snake(if artist.is_empty() { uploader } else { artist }), snake(&title))
    };
    match (artist.is_empty(), song.is_empty()) {
        (_, true) => artist,
        (true, false) => song,
        (false, false) => format!("{artist}-{song}"),
    }
}

/// Move a downloaded file to its "artist-song" name and remember which id it holds.
/// If that song is already saved (another video of it), drop this copy and reuse the saved one.
fn file_track(id: &str, from: &std::path::Path, stem: &str) -> Option<PathBuf> {
    let _guard = INDEX_LOCK.lock().ok()?;
    let mut index = read_index();
    let ext = from.extension().and_then(|e| e.to_str()).unwrap_or("webm").to_string();
    let stem = if stem.is_empty() { id } else { stem };
    let saved = std::fs::read_dir(music_dir()).ok()?.flatten().map(|e| e.path()).find(|p| {
        p != from && p.is_file() && p.file_stem().and_then(|s| s.to_str()) == Some(stem)
    });
    let to = match saved {
        Some(saved) => {
            let _ = std::fs::remove_file(from);
            saved
        }
        None => {
            let to = music_dir().join(format!("{stem}.{ext}"));
            if to != from {
                std::fs::rename(from, &to).ok()?;
            }
            to
        }
    };
    let name = to.file_name()?.to_str()?.to_string();
    index.insert(id.to_string(), Value::String(name));
    std::fs::write(index_path(), serde_json::to_string_pretty(&Value::Object(index)).ok()?).ok()?;
    Some(to)
}

const META: &str = "%(artist|)s\t%(track|)s\t%(uploader|)s\t%(title)s";

/// Save a copy of a YouTube track in the background, once, for offline replay.
pub fn cache_download(id: &str) {
    let id = id.to_string();
    thread::spawn(move || {
        if cached_audio(&id).is_some() {
            return;
        }
        let dir = music_dir();
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        // Hidden name while downloading; renamed to "artist-song" once complete.
        let template = dir.join(format!(".{id}.%(ext)s"));
        // Blocks in this thread so the child is reaped; failure is harmless (we still streamed).
        let Ok(out) = std::process::Command::new("yt-dlp")
            .args(["-q", "--no-warnings", "--no-playlist", "-f", "bestaudio/best", "--no-simulate"])
            .args(["--print", &format!("after_move:%(filepath)s\t{META}"), "-o"])
            .arg(template)
            .arg(format!("https://www.youtube.com/watch?v={id}"))
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
        else {
            return;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let Some(line) = text.lines().find(|l| l.contains('\t')) else { return };
        let f: Vec<&str> = line.splitn(5, '\t').collect();
        if f.len() == 5 {
            file_track(&id, std::path::Path::new(f[0]), &track_stem(f[1], f[2], f[3], f[4]));
        }
    });
}

/// Delete saved songs until the music folder holds at most `cap` bytes, the
/// longest unplayed first. Only files muzik downloaded itself (those in its
/// index) are ever deleted, and never one whose name is in `keep`.
/// `recent`: YouTube ids of played songs, most recent first.
pub fn trim_music(cap: u64, keep: &[String], recent: &[String]) {
    let Ok(_guard) = INDEX_LOCK.lock() else { return };
    let mut index = read_index();
    let dir = music_dir();
    let size = |p: &std::path::Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let mut total: u64 = std::fs::read_dir(&dir)
        .map(|entries| entries.flatten().map(|e| size(&e.path())).sum())
        .unwrap_or(0);
    if total <= cap {
        return;
    }
    let mut candidates: Vec<(usize, std::time::SystemTime, String, PathBuf)> = index
        .iter()
        .filter_map(|(id, name)| {
            let name = name.as_str()?;
            if keep.iter().any(|k| k == name) {
                return None;
            }
            let path = dir.join(name);
            let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
            // Never played (or played long ago) ranks oldest.
            let rank = recent.iter().position(|r| r == id).unwrap_or(usize::MAX);
            Some((rank, modified, id.clone(), path))
        })
        .collect();
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    for (_, _, id, path) in candidates {
        if total <= cap {
            break;
        }
        let bytes = size(&path);
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(bytes);
            index.remove(&id);
        }
    }
    if let Ok(text) = serde_json::to_string_pretty(&Value::Object(index)) {
        let _ = std::fs::write(index_path(), text);
    }
}

/// Rename files saved under the old "Title [id].ext" scheme to "artist-song.ext".
fn tidy() {
    let Ok(entries) = std::fs::read_dir(music_dir()) else { return };
    for path in entries.flatten().map(|e| e.path()) {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        if stem.starts_with('.') || !stem.ends_with(']') || stem.len() < 14 {
            continue;
        }
        let Some(open) = stem.len().checked_sub(14).filter(|&i| stem.is_char_boundary(i)) else { continue };
        if !stem[open..].starts_with(" [") {
            continue;
        }
        let id = &stem[open + 2..stem.len() - 1];
        let old_title = &stem[..open];
        let meta = std::process::Command::new("yt-dlp")
            .args(["-q", "--no-warnings", "--no-playlist", "--skip-download", "--print", META, "--"])
            .arg(format!("https://www.youtube.com/watch?v={id}"))
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim_end().to_string())
            .unwrap_or_default();
        let f: Vec<&str> = meta.splitn(4, '\t').collect();
        let new_stem = if f.len() == 4 { track_stem(f[0], f[1], f[2], f[3]) } else { track_stem("", "", "", old_title) };
        match file_track(id, &path, &new_stem) {
            Some(to) => println!("{} -> {}", path.file_name().unwrap().to_string_lossy(), to.file_name().unwrap().to_string_lossy()),
            None => eprintln!("could not rename {}", path.display()),
        }
    }
}

#[cfg(test)]
mod name_tests {
    use super::track_stem;

    #[test]
    fn names() {
        assert_eq!(track_stem("", "", "Billy Idol", "Billy Idol - Rebel Yell"), "billy_idol-rebel_yell");
        assert_eq!(track_stem("", "", "Iggy Pop Official", "Iggy Pop - The Passenger (Official Video)"), "iggy_pop-the_passenger");
        assert_eq!(track_stem("", "", "Passenger", "Passenger | Whispers (Official Full Album)"), "passenger-whispers");
        assert_eq!(track_stem("", "", "The Beatles", "The Beatles - The Beatles - A Day In The Life (Official Video)"), "the_beatles-a_day_in_the_life");
        assert_eq!(track_stem("The Beatles", "A Day In The Life (Remastered 2009)", "The Beatles", "A Day In The Life (Remastered 2009)"), "the_beatles-a_day_in_the_life");
        assert_eq!(track_stem("", "", "Some Band - Topic", "Don't Stop"), "some_band-dont_stop");
        assert_eq!(track_stem("", "", "KEXP", "Altın Gu\u{308}n - Goca Du\u{308}nya (Live on KEXP)"), "altın_gun-goca_dunya");
    }
}

#[derive(Clone, PartialEq)]
pub enum Kind {
    YouTube(String),
    Radio(String),
    /// Path of a saved audio file.
    Local(String),
}

#[derive(Clone)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub duration: Option<f64>,
    pub kind: Kind,
}

impl Track {
    pub fn live(&self) -> bool {
        matches!(self.kind, Kind::Radio(_))
    }

    pub fn to_json(&self) -> Value {
        let (kind, id) = match &self.kind {
            Kind::YouTube(id) => ("youtube", id),
            Kind::Radio(url) => ("radio", url),
            Kind::Local(path) => ("local", path),
        };
        json!({
            "title": self.title,
            "artist": self.artist,
            "duration": self.duration,
            "kind": kind,
            "id": id,
        })
    }

    pub fn from_json(v: &Value) -> Option<Track> {
        let id = v["id"].as_str()?.to_string();
        let kind = match v["kind"].as_str()? {
            "youtube" => Kind::YouTube(id),
            "radio" => Kind::Radio(id),
            "local" => Kind::Local(id),
            _ => return None,
        };
        Some(Track {
            title: v["title"].as_str()?.to_string(),
            artist: v["artist"].as_str().unwrap_or("").to_string(),
            duration: v["duration"].as_f64(),
            kind,
        })
    }
}

pub enum Msg {
    Search(u64, Result<Vec<Track>, String>),
    Radio(u64, Result<Vec<Track>, String>),
    Local(u64, Vec<Track>),
    /// Cover art for the video with this id: ART x ART pixels, row by row.
    Art(String, Vec<[u8; 3]>),
    /// A message from the background player.
    Server(Value),
    /// The background player went away.
    Lost,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Tab {
    Search,
    Radio,
    /// The songs saved in the music folder.
    Local,
    Queue,
    Favorites,
    History,
    /// What the player would put on after the current song.
    Suggested,
    /// Lyrics of the song playing.
    Lyrics,
    /// Saved playlists.
    Playlists,
}

pub struct App {
    pub tab: Tab,
    pub editing: bool,
    pub search_input: String,
    pub radio_input: String,
    pub results: Vec<Track>,
    pub stations: Vec<Track>,
    pub local: Vec<Track>,
    pub queue: Vec<Track>,
    pub queue_pos: Option<usize>,
    pub favorites: Vec<Track>,
    pub history: Vec<Track>,
    pub suggested: Vec<Track>,
    /// The equalizer as the player reports it: on, preset in use, presets on offer.
    eq_on: bool,
    eq_preset: Option<String>,
    eq_presets: Vec<String>,
    pub shuffle: bool,
    /// "off", "all" or "one".
    pub repeat: String,
    /// Sleep timer: seconds left, -1 for "end of song".
    pub sleep: Option<i64>,
    /// Lyrics of the song playing: timed lines, or plain text when there are none.
    pub lyrics_synced: Vec<(f64, String)>,
    pub lyrics_plain: String,
    pub lyrics_loading: bool,
    /// Saved playlists: name and songs.
    pub playlists: Vec<(String, Vec<Track>)>,
    pub playlists_state: TableState,
    pub now: Option<Track>,
    pub search_state: TableState,
    pub radio_state: TableState,
    pub local_state: TableState,
    pub queue_state: TableState,
    pub favorites_state: TableState,
    pub history_state: TableState,
    pub suggested_state: TableState,
    pub searching: bool,
    pub radio_loading: bool,
    pub local_loading: bool,
    /// Music folder size, disk size, disk free (bytes); the folder limit in GB, 0 for none.
    pub space: (u64, u64, u64),
    pub cap_gb: f64,
    /// Cover art of the song playing (video id, pixels), and the id last fetched.
    pub art: Option<(String, Vec<[u8; 3]>)>,
    art_wanted: Option<String>,
    radio_loaded: bool,
    search_req: u64,
    radio_req: u64,
    local_req: u64,
    pub status: Option<(String, Instant)>,
    pub tick: u64,
    /// Where scrolling is heading and when it last moved; the flag says the seek went out.
    /// One seek per wheel event would stutter: each restarts the stream.
    scrub: Option<(f64, Instant, bool)>,
    /// First screen row of the player, set when drawing: scrolling from here down seeks.
    pub player_top: u16,
    pub remote: Remote,
    tx: Sender<Msg>,
    quit: bool,
    /// Set when the background player disappeared under us.
    lost: bool,
    /// Set when this UI told the background player to quit.
    stopped: bool,
}

impl App {
    fn new(remote: Remote, tx: Sender<Msg>) -> Self {
        Self {
            tab: Tab::Search,
            editing: false,
            search_input: String::new(),
            radio_input: String::new(),
            results: Vec::new(),
            stations: Vec::new(),
            local: Vec::new(),
            queue: Vec::new(),
            queue_pos: None,
            favorites: Vec::new(),
            history: Vec::new(),
            suggested: Vec::new(),
            eq_on: false,
            eq_preset: None,
            eq_presets: Vec::new(),
            shuffle: false,
            repeat: "off".into(),
            sleep: None,
            lyrics_synced: Vec::new(),
            lyrics_plain: String::new(),
            lyrics_loading: false,
            playlists: Vec::new(),
            playlists_state: TableState::default(),
            now: None,
            search_state: TableState::default(),
            radio_state: TableState::default(),
            local_state: TableState::default(),
            queue_state: TableState::default(),
            favorites_state: TableState::default(),
            history_state: TableState::default(),
            suggested_state: TableState::default(),
            searching: false,
            radio_loading: false,
            local_loading: false,
            space: (0, 0, 0),
            cap_gb: 0.0,
            art: None,
            art_wanted: None,
            radio_loaded: false,
            search_req: 0,
            radio_req: 0,
            local_req: 0,
            status: None,
            tick: 0,
            scrub: None,
            player_top: u16::MAX,
            remote,
            tx,
            quit: false,
            lost: false,
            stopped: false,
        }
    }

    fn say(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), Instant::now()));
    }

    /// True while a track is selected but no audio has arrived yet.
    pub fn loading(&self) -> bool {
        self.remote.loading
    }

    fn set_tab(&mut self, tab: Tab) {
        self.tab = tab;
        self.editing = false;
        if tab == Tab::Queue && self.queue_state.selected().is_none() && !self.queue.is_empty() {
            self.queue_state.select(Some(self.queue_pos.unwrap_or(0)));
        }
        if tab == Tab::Favorites && self.favorites_state.selected().is_none() && !self.favorites.is_empty() {
            self.favorites_state.select(Some(0));
        }
        if tab == Tab::History && self.history_state.selected().is_none() && !self.history.is_empty() {
            self.history_state.select(Some(0));
        }
        if tab == Tab::Playlists && self.playlists_state.selected().is_none() && !self.playlists.is_empty() {
            self.playlists_state.select(Some(0));
        }
        if tab == Tab::Suggested && self.suggested_state.selected().is_none() && !self.suggested.is_empty() {
            self.suggested_state.select(Some(0));
        }
        if tab == Tab::Radio && !self.radio_loaded {
            self.load_radio();
        }
        // Read again on every visit: songs are saved as they play.
        if tab == Tab::Local {
            self.local_loading = true;
            self.local_req += 1;
            let (req, tx) = (self.local_req, self.tx.clone());
            thread::spawn(move || {
                let _ = tx.send(Msg::Local(req, sources::local_tracks("")));
            });
        }
    }

    fn load_radio(&mut self) {
        self.radio_loaded = true;
        self.radio_loading = true;
        self.radio_req += 1;
        let (req, query, tx) = (self.radio_req, self.radio_input.clone(), self.tx.clone());
        thread::spawn(move || {
            let _ = tx.send(Msg::Radio(req, sources::search_radio(&query)));
        });
    }

    fn submit(&mut self) {
        self.editing = false;
        match self.tab {
            Tab::Search => {
                let query = self.search_input.trim().to_string();
                if query.is_empty() {
                    return;
                }
                self.searching = true;
                self.search_req += 1;
                let (req, tx) = (self.search_req, self.tx.clone());
                thread::spawn(move || {
                    let _ = tx.send(Msg::Search(req, sources::search_youtube(&query)));
                });
            }
            Tab::Radio => self.load_radio(),
            Tab::Local | Tab::Queue | Tab::Favorites | Tab::History | Tab::Suggested | Tab::Lyrics | Tab::Playlists => {}
        }
    }

    fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Search(req, result) if req == self.search_req => {
                self.searching = false;
                match result {
                    Ok(tracks) => {
                        if tracks.is_empty() {
                            self.say("No results");
                        }
                        self.search_state.select((!tracks.is_empty()).then_some(0));
                        self.results = tracks;
                    }
                    Err(e) => self.say(format!("Search failed: {e}")),
                }
            }
            Msg::Radio(req, result) if req == self.radio_req => {
                self.radio_loading = false;
                match result {
                    Ok(stations) => {
                        if stations.is_empty() {
                            self.say("No stations found");
                        }
                        self.radio_state.select((!stations.is_empty()).then_some(0));
                        self.stations = stations;
                    }
                    Err(e) => self.say(format!("Radio directory: {e}")),
                }
            }
            Msg::Local(req, tracks) if req == self.local_req => {
                self.local_loading = false;
                let last = tracks.len().checked_sub(1);
                let selected = self.local_state.selected();
                self.local_state.select(last.map(|l| selected.unwrap_or(0).min(l)));
                self.local = tracks;
                self.space = folder_space();
            }
            Msg::Art(id, pixels) => {
                if self.art_wanted.as_deref() == Some(id.as_str()) {
                    self.art = Some((id, pixels));
                }
            }
            Msg::Server(v) => self.on_server(&v),
            Msg::Lost => {
                self.lost = true;
                self.quit = true;
            }
            _ => {}
        }
    }

    /// Mirror what the background player reports.
    fn on_server(&mut self, v: &Value) {
        match v["type"].as_str().unwrap_or("") {
            "state" => {
                self.now = Track::from_json(&v["now"]);
                self.want_art();
                self.queue_pos = v["queue_pos"].as_u64().map(|i| i as usize);
                self.remote.paused = v["paused"].as_bool().unwrap_or(false);
                self.remote.loading = v["loading"].as_bool().unwrap_or(false);
                self.remote.position = v["position"].as_f64().unwrap_or(0.0);
                self.remote.volume = v["volume"].as_u64().unwrap_or(0) as u32;
                self.sleep = v["sleep"].as_i64();
            }
            "queue" => {
                self.queue = v["tracks"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Track::from_json).collect())
                    .unwrap_or_default();
                let last = self.queue.len().checked_sub(1);
                let selected = self.queue_state.selected();
                self.queue_state.select(last.and_then(|l| selected.map(|i| i.min(l))));
            }
            "favorites" => {
                self.favorites = v["tracks"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Track::from_json).collect())
                    .unwrap_or_default();
                let last = self.favorites.len().checked_sub(1);
                let selected = self.favorites_state.selected();
                self.favorites_state.select(last.map(|l| selected.unwrap_or(0).min(l)));
            }
            "history" => {
                self.history = v["tracks"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Track::from_json).collect())
                    .unwrap_or_default();
                let last = self.history.len().checked_sub(1);
                let selected = self.history_state.selected();
                self.history_state.select(last.map(|l| selected.unwrap_or(0).min(l)));
            }
            "suggested" => {
                self.suggested = v["tracks"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Track::from_json).collect())
                    .unwrap_or_default();
                self.suggested_state.select((!self.suggested.is_empty()).then_some(0));
            }
            "settings" => {
                self.shuffle = v["shuffle"].as_bool().unwrap_or(false);
                self.repeat = v["repeat"].as_str().unwrap_or("off").to_string();
                self.cap_gb = v["cap_gb"].as_f64().unwrap_or(0.0);
            }
            "lyrics" => {
                self.lyrics_loading = v["loading"].as_bool().unwrap_or(false);
                self.lyrics_plain = v["plain"].as_str().unwrap_or("").to_string();
                self.lyrics_synced = v["synced"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|l| Some((l[0].as_f64()?, l[1].as_str()?.to_string())))
                            .collect()
                    })
                    .unwrap_or_default();
            }
            "playlists" => {
                self.playlists = v["lists"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|p| {
                                let tracks = p["tracks"].as_array()?.iter().filter_map(Track::from_json).collect();
                                Some((p["name"].as_str()?.to_string(), tracks))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let last = self.playlists.len().checked_sub(1);
                let selected = self.playlists_state.selected();
                self.playlists_state.select(last.map(|l| selected.unwrap_or(0).min(l)));
            }
            "eq" => {
                self.eq_on = v["on"].as_bool().unwrap_or(false);
                self.eq_preset = v["preset"].as_str().map(String::from);
                self.eq_presets = v["presets"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|p| p.as_str().map(String::from)).collect())
                    .unwrap_or_default();
            }
            "notice" => {
                if let Some(text) = v["text"].as_str() {
                    self.say(text);
                }
            }
            // A song ended: the search is done with, unless a new one is under way.
            "finished" if !self.searching && !(self.editing && self.tab == Tab::Search) => {
                self.search_input.clear();
                self.results.clear();
                self.search_state.select(None);
            }
            _ => {}
        }
    }

    fn activate(&mut self) {
        match self.tab {
            Tab::Search => {
                // The song plays alone; the player queues similar songs behind it.
                if let Some(track) = self.search_state.selected().and_then(|i| self.results.get(i)) {
                    self.remote.send(json!({"cmd": "play_list", "tracks": [track.to_json()], "index": 0}));
                }
            }
            Tab::Radio => {
                if let Some(station) = self.radio_state.selected().and_then(|i| self.stations.get(i)) {
                    self.remote.send(json!({"cmd": "play_track", "track": station.to_json()}));
                }
            }
            Tab::Local => {
                // The saved songs play as one playlist, from the chosen song on.
                if let Some(i) = self.local_state.selected().filter(|&i| i < self.local.len()) {
                    let tracks: Vec<Value> = self.local.iter().map(Track::to_json).collect();
                    self.remote.send(json!({"cmd": "play_list", "tracks": tracks, "index": i}));
                }
            }
            Tab::Playlists => {
                if let Some((name, _)) = self.playlists_state.selected().and_then(|i| self.playlists.get(i)) {
                    self.remote.send(json!({"cmd": "playlist_play", "name": name}));
                }
            }
            Tab::Lyrics => {}
            Tab::Suggested => {
                // The suggestions play in order, from the chosen song on.
                if let Some(i) = self.suggested_state.selected().filter(|&i| i < self.suggested.len()) {
                    let tracks: Vec<Value> = self.suggested.iter().map(Track::to_json).collect();
                    self.remote.send(json!({"cmd": "play_list", "tracks": tracks, "index": i}));
                }
            }
            Tab::Queue => {
                if let Some(i) = self.queue_state.selected() {
                    self.remote.send(json!({"cmd": "play_index", "index": i}));
                }
            }
            Tab::Favorites | Tab::History => {
                let list = if self.tab == Tab::History { &self.history } else { &self.favorites };
                let Some(track) = self.selected_track() else { return };
                let message = if track.live() {
                    json!({"cmd": "play_track", "track": track.to_json()})
                } else {
                    // A saved song plays within the songs of its list.
                    let songs: Vec<&Track> = list.iter().filter(|t| !t.live()).collect();
                    let index = songs.iter().position(|t| t.kind == track.kind).unwrap_or(0);
                    let tracks: Vec<Value> = songs.into_iter().map(Track::to_json).collect();
                    json!({"cmd": "play_list", "tracks": tracks, "index": index})
                };
                self.remote.send(message);
            }
        }
    }

    /// The highlighted row of the open tab.
    fn selected_track(&self) -> Option<&Track> {
        let (state, tracks) = match self.tab {
            Tab::Search => (&self.search_state, &self.results),
            Tab::Radio => (&self.radio_state, &self.stations),
            Tab::Local => (&self.local_state, &self.local),
            Tab::Queue => (&self.queue_state, &self.queue),
            Tab::Favorites => (&self.favorites_state, &self.favorites),
            Tab::History => (&self.history_state, &self.history),
            Tab::Suggested => (&self.suggested_state, &self.suggested),
            Tab::Lyrics | Tab::Playlists => return None,
        };
        state.selected().and_then(|i| tracks.get(i))
    }

    pub fn is_favorite(&self, track: &Track) -> bool {
        self.favorites.iter().any(|t| t.kind == track.kind)
    }

    fn toggle_favorite(&mut self) {
        let Some(track) = self.selected_track().cloned() else { return };
        let on = !self.is_favorite(&track);
        self.remote.send(json!({"cmd": "favorite", "track": track.to_json(), "on": on}));
        self.say(format!("{}: {}", if on { "Added to favorites" } else { "Removed from favorites" }, track.title));
    }

    fn enqueue(&mut self) {
        if !matches!(self.tab, Tab::Search | Tab::Local | Tab::Favorites | Tab::History | Tab::Suggested) {
            return;
        }
        if let Some(track) = self.selected_track().filter(|t| !t.live()).cloned() {
            self.remote.send(json!({"cmd": "enqueue", "track": track.to_json()}));
            self.say(format!("Queued: {}", track.title));
        }
    }

    fn remove_from_queue(&mut self) {
        // The selection is clamped when the shortened queue comes back.
        if let Some(i) = self.queue_state.selected().filter(|&i| i < self.queue.len()) {
            self.remote.send(json!({"cmd": "remove", "index": i}));
        }
    }

    /// Fetch the playing song's cover in the background when the song changes.
    fn want_art(&mut self) {
        let id = self.now.as_ref().and_then(|t| art_id(&t.kind));
        if id == self.art_wanted {
            return;
        }
        self.art_wanted = id.clone();
        if self.art.as_ref().map(|(a, _)| a) != id.as_ref() {
            self.art = None;
        }
        let Some(id) = id else { return };
        let tx = self.tx.clone();
        thread::spawn(move || {
            if let Some(pixels) = fetch_art(&id) {
                let _ = tx.send(Msg::Art(id, pixels));
            }
        });
    }

    /// Move the selected saved song to the Trash; skip ahead if it is playing.
    fn trash_local(&mut self) {
        let Some(i) = self.local_state.selected().filter(|&i| i < self.local.len()) else { return };
        let track = self.local[i].clone();
        let Kind::Local(path) = &track.kind else { return };
        match trash_saved(std::path::Path::new(path)) {
            Ok(()) => {
                if self.now.as_ref().is_some_and(|n| n.kind == track.kind) {
                    self.command("next");
                }
                self.local.remove(i);
                let last = self.local.len().checked_sub(1);
                self.local_state.select(last.map(|l| i.min(l)));
                self.space = folder_space();
                self.say(format!("Moved to Trash: {}", track.title));
            }
            Err(e) => self.say(format!("Could not delete: {e}")),
        }
    }

    fn command(&mut self, cmd: &str) {
        self.remote.send(json!({"cmd": cmd}));
    }

    /// Position to show: the scroll target while one is pending.
    pub fn shown_position(&self) -> f64 {
        self.scrub.map_or(self.remote.position(), |(target, ..)| target)
    }

    fn scrub(&mut self, delta: f64) {
        let Some(duration) = self.now.as_ref().filter(|t| !t.live()).and_then(|t| t.duration) else {
            return;
        };
        let target = (self.shown_position() + delta).clamp(0.0, (duration - 1.0).max(0.0));
        self.scrub = Some((target, Instant::now(), false));
    }

    /// The wheel seeks over the player and walks the list above it;
    /// sideways scrolling seeks anywhere.
    fn on_mouse(&mut self, mouse: MouseEvent) {
        let over_player = mouse.row >= self.player_top;
        match mouse.kind {
            MouseEventKind::ScrollUp if over_player => self.scrub(5.0),
            MouseEventKind::ScrollDown if over_player => self.scrub(-5.0),
            MouseEventKind::ScrollUp => self.move_selection(-1),
            MouseEventKind::ScrollDown => self.move_selection(1),
            MouseEventKind::ScrollRight => self.scrub(5.0),
            MouseEventKind::ScrollLeft => self.scrub(-5.0),
            _ => {}
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let (state, len) = match self.tab {
            Tab::Search => (&mut self.search_state, self.results.len()),
            Tab::Radio => (&mut self.radio_state, self.stations.len()),
            Tab::Local => (&mut self.local_state, self.local.len()),
            Tab::Queue => (&mut self.queue_state, self.queue.len()),
            Tab::Favorites => (&mut self.favorites_state, self.favorites.len()),
            Tab::History => (&mut self.history_state, self.history.len()),
            Tab::Suggested => (&mut self.suggested_state, self.suggested.len()),
            Tab::Playlists => (&mut self.playlists_state, self.playlists.len()),
            Tab::Lyrics => return,
        };
        if len == 0 {
            return;
        }
        let current = state.selected().unwrap_or(0) as isize;
        state.select(Some((current + delta).clamp(0, len as isize - 1) as usize));
    }

    fn input(&mut self) -> Option<&mut String> {
        match self.tab {
            Tab::Search => Some(&mut self.search_input),
            Tab::Radio => Some(&mut self.radio_input),
            Tab::Local | Tab::Queue | Tab::Favorites | Tab::History | Tab::Suggested | Tab::Lyrics | Tab::Playlists => None,
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if self.editing {
            match key.code {
                KeyCode::Enter => self.submit(),
                KeyCode::Esc | KeyCode::Down => self.editing = false,
                KeyCode::Tab => self.next_tab(),
                KeyCode::Backspace => {
                    self.input().map(|s| s.pop());
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.input().map(|s| s.clear());
                }
                // A query never starts with a space, so on an empty field it pauses.
                KeyCode::Char(' ') if self.input().is_some_and(|s| s.is_empty()) => self.command("toggle"),
                KeyCode::Char(c) => {
                    self.input().map(|s| s.push(c));
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('Q') => {
                self.command("shutdown");
                self.stopped = true;
                self.quit = true;
            }
            KeyCode::Char('/') | KeyCode::Char('i') if matches!(self.tab, Tab::Search | Tab::Radio) => self.editing = true,
            KeyCode::Tab => self.next_tab(),
            KeyCode::Char('1') => self.set_tab(Tab::Search),
            KeyCode::Char('2') => self.set_tab(Tab::Radio),
            KeyCode::Char('3') => self.set_tab(Tab::Local),
            KeyCode::Char('4') => self.set_tab(Tab::Queue),
            KeyCode::Char('5') => self.set_tab(Tab::Favorites),
            KeyCode::Char('6') => self.set_tab(Tab::History),
            KeyCode::Char('7') => self.set_tab(Tab::Suggested),
            KeyCode::Char('8') => self.set_tab(Tab::Lyrics),
            KeyCode::Char('9') => self.set_tab(Tab::Playlists),
            KeyCode::Char('z') => {
                self.remote.send(json!({"cmd": "settings", "shuffle": !self.shuffle}));
                self.say(if self.shuffle { "Shuffle off" } else { "Shuffle on" });
            }
            KeyCode::Char('r') => {
                let next = match self.repeat.as_str() {
                    "off" => "all",
                    "all" => "one",
                    _ => "off",
                };
                self.remote.send(json!({"cmd": "settings", "repeat": next}));
                self.say(format!("Repeat: {next}"));
            }
            // Sleep timer steps: off, 15, 30, 60 minutes, end of song.
            KeyCode::Char('t') => {
                let (minutes, text) = match self.sleep {
                    None => (15.0, "Sleep in 15 min"),
                    Some(-1) => (0.0, "Sleep timer off"),
                    Some(s) if s <= 15 * 60 => (30.0, "Sleep in 30 min"),
                    Some(s) if s <= 30 * 60 => (60.0, "Sleep in 60 min"),
                    Some(_) => (-1.0, "Sleep at end of song"),
                };
                self.remote.send(json!({"cmd": "sleep", "minutes": minutes}));
                self.say(text);
            }
            // Move the selected queue entry down or up.
            KeyCode::Char('J') | KeyCode::Char('K') if self.tab == Tab::Queue => {
                if let Some(i) = self.queue_state.selected().filter(|&i| i < self.queue.len()) {
                    let to = if key.code == KeyCode::Char('J') { i + 1 } else { i.wrapping_sub(1) };
                    if to < self.queue.len() {
                        self.remote.send(json!({"cmd": "move", "from": i, "to": to}));
                        self.queue_state.select(Some(to));
                    }
                }
            }
            // Save the queue as a playlist, numbered.
            KeyCode::Char('w') if self.tab == Tab::Queue && !self.queue.is_empty() => {
                let name = format!("Queue {}", self.playlists.len() + 1);
                self.remote.send(json!({"cmd": "playlist_save", "name": name}));
            }
            KeyCode::Char('d') if self.tab == Tab::Playlists => {
                if let Some((name, _)) = self.playlists_state.selected().and_then(|i| self.playlists.get(i)) {
                    self.remote.send(json!({"cmd": "playlist_delete", "name": name}));
                }
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::PageDown => self.move_selection(10),
            KeyCode::PageUp => self.move_selection(-10),
            KeyCode::Home | KeyCode::Char('g') => self.move_selection(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.move_selection(isize::MAX / 2),
            KeyCode::Enter => self.activate(),
            KeyCode::Char('a') => self.enqueue(),
            KeyCode::Char('f') => self.toggle_favorite(),
            KeyCode::Char('d') if self.tab == Tab::Favorites => self.toggle_favorite(),
            KeyCode::Char('d') if self.tab == Tab::Queue => self.remove_from_queue(),
            KeyCode::Char('d') if self.tab == Tab::Local => self.trash_local(),
            KeyCode::Char('c') if self.tab == Tab::Queue => self.command("clear"),
            KeyCode::Char('c') if self.tab == Tab::History => self.command("clear_history"),
            // e walks the equalizer presets, E turns the equalizer on and off.
            KeyCode::Char('e') if !self.eq_presets.is_empty() => {
                let at = self.eq_preset.as_ref().and_then(|p| self.eq_presets.iter().position(|n| n == p));
                let next = self.eq_presets[at.map_or(0, |i| (i + 1) % self.eq_presets.len())].clone();
                self.remote.send(json!({"cmd": "eq", "preset": next}));
                self.say(format!("Equalizer: {next}"));
            }
            KeyCode::Char('E') => {
                self.remote.send(json!({"cmd": "eq", "on": !self.eq_on}));
                self.say(format!("Equalizer {}", if self.eq_on { "off" } else { "on" }));
            }
            KeyCode::Char(' ') => self.command("toggle"),
            KeyCode::Char('s') => self.command("stop"),
            KeyCode::Char('n') => self.command("next"),
            KeyCode::Char('p') => self.command("prev"),
            KeyCode::Right | KeyCode::Char('l') => self.remote.send(json!({"cmd": "seek", "delta": 10})),
            KeyCode::Left | KeyCode::Char('h') => self.remote.send(json!({"cmd": "seek", "delta": -10})),
            KeyCode::Char('+') | KeyCode::Char('=') => self.remote.send(json!({"cmd": "volume", "delta": 5})),
            KeyCode::Char('-') | KeyCode::Char('_') => self.remote.send(json!({"cmd": "volume", "delta": -5})),
            _ => {}
        }
    }

    fn next_tab(&mut self) {
        self.set_tab(match self.tab {
            Tab::Search => Tab::Radio,
            Tab::Radio => Tab::Local,
            Tab::Local => Tab::Queue,
            Tab::Queue => Tab::Favorites,
            Tab::Favorites => Tab::History,
            Tab::History => Tab::Suggested,
            Tab::Suggested => Tab::Lyrics,
            Tab::Lyrics => Tab::Playlists,
            Tab::Playlists => Tab::Search,
        });
    }

    fn on_tick(&mut self) {
        self.tick += 1;
        if self.status.as_ref().is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(6)) {
            self.status = None;
        }
        // Seek once the scrolling pauses, then show the target until the player is there.
        if let Some((target, at, sent)) = self.scrub {
            if !sent && at.elapsed() > Duration::from_millis(150) {
                self.remote.send(json!({"cmd": "seek_to", "position": target}));
                self.scrub = Some((target, Instant::now(), true));
            } else if sent && at.elapsed() > Duration::from_secs(1) {
                self.scrub = None;
            }
        }

    }
}

fn run(terminal: &mut ratatui::DefaultTerminal, app: &mut App, rx: Receiver<Msg>) -> std::io::Result<()> {
    let frame = Duration::from_millis(33);
    while !app.quit {
        while let Ok(msg) = rx.try_recv() {
            app.on_msg(msg);
        }
        app.on_tick();
        terminal.draw(|f| ui::draw(f, app))?;

        let deadline = Instant::now() + frame;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if !event::poll(left)? {
                break;
            }
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => app.on_key(key),
                Event::Mouse(mouse) => app.on_mouse(mouse),
                _ => {}
            }
        }
    }
    Ok(())
}

/// Apps started from Finder get a bare PATH; add the usual homes of ffmpeg and yt-dlp.
fn add_tool_paths() {
    let mut paths: Vec<PathBuf> =
        std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    let mut extra = vec![PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin")];
    if let Some(home) = std::env::var_os("HOME") {
        extra.push(PathBuf::from(home).join(".local/bin"));
    }
    for path in extra {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        std::env::set_var("PATH", joined);
    }
}

fn check_tools() {
    let paths: Vec<PathBuf> =
        std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    for tool in ["ffmpeg", "yt-dlp"] {
        if !paths.iter().any(|dir| dir.join(tool).is_file()) {
            fail(&format!("needs `{tool}` on PATH. Install it with: brew install {tool}"));
        }
    }
}

fn fail(message: &str) -> ! {
    eprintln!("muzik: {message}");
    std::process::exit(1);
}

fn tui() {
    let (tx, rx) = channel();
    let remote = Remote::connect(tx.clone()).unwrap_or_else(|e| fail(&e));
    let mut app = App::new(remote, tx);
    let mut terminal = ratatui::init();
    // The wheel is reported only while the mouse is captured; give it back on any way out.
    let _ = ratatui::crossterm::execute!(std::io::stdout(), EnableMouseCapture);
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = ratatui::crossterm::execute!(std::io::stdout(), DisableMouseCapture);
        hook(info);
    }));
    let result = run(&mut terminal, &mut app, rx);
    let _ = ratatui::crossterm::execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    if let Err(e) = result {
        fail(&e.to_string());
    }
    if app.stopped {
    } else if app.lost {
        fail("the background player stopped");
    } else if app.now.is_some() {
        println!("Still playing in the background. `muzik` reopens the player, `muzik quit` stops it.");
    }
}

fn main() {
    add_tool_paths();
    match std::env::args().nth(1).as_deref() {
        None => {
            check_tools();
            tui();
        }
        Some("daemon") => {
            check_tools();
            if let Err(e) = daemon::run() {
                fail(&e);
            }
        }
        Some("quit") => match remote::dial() {
            Some(mut stream) => {
                let _ = stream.write_all(b"{\"cmd\":\"shutdown\"}\n");
            }
            None => println!("muzik is not playing"),
        },
        Some("tidy") => tidy(),
        Some("lastfm-login") => {
            if let Err(e) = lastfm::login() {
                eprintln!("muzik: {e}");
                std::process::exit(1);
            }
        }
        Some(_) => {
            eprintln!("usage: muzik            open the player\n       muzik daemon     run the background player in the foreground\n       muzik quit       stop the background player\n       muzik tidy       rename saved tracks to artist-song");
            std::process::exit(2);
        }
    }
}
