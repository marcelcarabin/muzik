//! Background player: owns the audio engine and the queue, and serves clients
//! (the terminal UI, the menu bar app) on a Unix socket.
//!
//! Protocol: one JSON object per line, in both directions.
//!
//! Client to daemon, selected by `"cmd"`:
//!   play_list {tracks, index}   replace the queue and play `index`; when the last
//!                               queued song plays, similar songs are appended
//!   play_track {track}          play one track outside the queue (radio)
//!   play_index {index}          play a queue entry
//!   enqueue {track}             add to the queue, ahead of any auto-added songs
//!   remove {index} | clear
//!   toggle | stop | next | prev
//!   seek {delta} | seek_to {position}        seconds
//!   volume {delta} | set_volume {value}      0..=100
//!   search {id, source: "youtube"|"radio"|"local", query}
//!   favorite {track, on?}       add or remove a favorite; without `on`, flip it
//!   clear_history
//!   eq {on?, preamp?, gains?, preset?}       dB; a preset name sets the gains and turns it on
//!   settings {shuffle?, repeat?: "off"|"all"|"one", normalize?, cap_gb?}   0 GB: no limit
//!   sleep {minutes}             pause after that long; 0 cancels, -1 stops at the end of the song
//!   move {from, to}             reorder the queue
//!   playlist_save {name}        save the queue under a name (replaces one of that name)
//!   playlist_add {name, track}  add a track to a saved playlist, creating it if needed
//!   playlist_delete {name} | playlist_play {name, index?}
//!   levels {on}                 send this client `levels` while music plays (default off)
//!   shutdown
//!
//! Daemon to client, selected by `"type"`:
//!   state    now, paused, loading, position, volume, queue_pos, queue_len, sleep
//!            (sleep: seconds left, -1 for "end of song", or null)
//!   queue    tracks (sent on connect and whenever the queue changes)
//!   favorites  tracks (sent on connect and whenever the favorites change)
//!   history  tracks, most recent first (sent on connect and whenever it changes)
//!   eq       on, preamp, gains, preset (null when set by hand), presets, speakers, genre
//!            (genre: what the automatic preset went by; on connect and on change)
//!   settings   shuffle, repeat, normalize, cap_gb, speaker_fix, auto_eq, lastfm (user name or null)
//!   playlists  lists: [{name, tracks}]
//!   lyrics     id, synced: [[seconds, line]], plain   (for the song playing)
//!   suggested  tracks: what would follow the current song (on connect and on change)
//!   results  id, tracks | error (answer to `search`, to the asking client only)
//!   notice   text
//!   finished   a song played to its end (clients clear their search)
//!   levels   l, r: peak sample per channel since the last one, 1.0 = full scale (about
//!            30 a second while playing, to clients that asked; zeros for 2 s after it stops)

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::audio::{EqSettings, Player, EQ_MAX_DB, EQ_PRESETS};
use crate::{lastfm, sources, Kind, Track};

const TICK: Duration = Duration::from_millis(33);
/// Clients get state on every Nth tick.
const SLOW_EVERY: u64 = 8;
/// With no clients and nothing playing, exit after this long.
const IDLE_EXIT: Duration = Duration::from_secs(300);
/// Played tracks remembered, most recent first.
const HISTORY_MAX: usize = 200;

pub enum Event {
    Connected(u64, UnixStream),
    Line(u64, String),
    Gone(u64),
    PlayerError(u64, String),
    Found(u64, u64, Result<Vec<Track>, String>),
    /// Songs similar to the YouTube id they were asked for.
    Similar(String, Vec<Track>),
    /// What would follow the track of this kind.
    Suggested(Kind, Vec<Track>),
    /// Lyrics message for the track of this kind.
    Lyrics(Kind, Value),
    /// Genre of the track of this kind, for the automatic equalizer preset.
    Genre(Kind, Option<String>),
}

/// Choices kept in `settings.json`.
struct Settings {
    shuffle: bool,
    /// "off", "all" or "one".
    repeat: String,
    /// Level the loudness of every song.
    normalize: bool,
    /// Largest the music folder may grow, in GB; 0 for no limit.
    cap_gb: f64,
    /// Layer the built-in speaker correction under the equalizer while those speakers play.
    speaker_fix: bool,
    /// Pick the equalizer preset from each song's genre.
    auto_eq: bool,
}

fn load_settings() -> Settings {
    let v: Value = std::fs::read_to_string(list_path("settings.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    Settings {
        shuffle: v["shuffle"].as_bool().unwrap_or(false),
        repeat: v["repeat"].as_str().filter(|r| ["off", "all", "one"].contains(r)).unwrap_or("off").to_string(),
        normalize: v["normalize"].as_bool().unwrap_or(true),
        cap_gb: v["cap_gb"].as_f64().unwrap_or(0.0).max(0.0),
        speaker_fix: v["speaker_fix"].as_bool().unwrap_or(true),
        auto_eq: v["auto_eq"].as_bool().unwrap_or(false),
    }
}

/// The song being timed for a scrobble.
struct Scrobble {
    track: Track,
    /// Unix seconds when it began.
    started: u64,
    sent: bool,
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

struct Client {
    out: UnixStream,
    /// Queue revision this client last received.
    queue_rev: u64,
    /// Favorites revision this client last received.
    fav_rev: u64,
    /// History revision this client last received.
    history_rev: u64,
    /// Suggestions revision this client last received.
    suggest_rev: u64,
    /// Equalizer revision this client last received.
    eq_rev: u64,
    settings_rev: u64,
    playlists_rev: u64,
    lyrics_rev: u64,
    /// Wants `levels` messages.
    levels: bool,
}

struct Daemon {
    player: Player,
    tx: Sender<Event>,
    clients: BTreeMap<u64, Client>,
    queue: Vec<Track>,
    queue_pos: Option<usize>,
    queue_rev: u64,
    /// Where the auto-added similar songs start, so songs the user queues go before them.
    auto_from: Option<usize>,
    /// YouTube id whose similar songs were last asked for.
    similar_seed: Option<String>,
    /// True while that answer is still on its way.
    similar_pending: bool,
    /// Kept on disk in `favorites.json` next to the socket.
    favorites: Vec<Track>,
    fav_rev: u64,
    /// Most recent first; kept on disk in `history.json`.
    history: Vec<Track>,
    history_rev: u64,
    settings: Settings,
    settings_rev: u64,
    /// State of the shuffle's random numbers.
    rng: u64,
    /// Songs shuffle has played this round, so none repeats before the rest have played.
    shuffle_seen: Vec<Kind>,
    /// When the sleep timer pauses the music.
    sleep_at: Option<Instant>,
    /// The sleep timer stops the music when this song ends.
    sleep_eot: bool,
    /// Next song whose download was started ahead of time.
    prefetched: Option<Kind>,
    /// Named playlists, kept on disk in `playlists.json`.
    playlists: Vec<(String, Vec<Track>)>,
    playlists_rev: u64,
    /// The lyrics message for the song playing.
    lyrics: Value,
    lyrics_rev: u64,
    lyrics_seed: Option<Kind>,
    scrobble: Option<Scrobble>,
    /// The track whose genre was last looked up, and the genre found.
    genre_seed: Option<Kind>,
    eq_genre: Option<String>,
    /// Kept on disk in `eq.json`.
    eq: EqSettings,
    /// Name of the preset the gains came from, if they were not set by hand.
    eq_preset: Option<String>,
    eq_rev: u64,
    /// What would follow the current song, for the Suggested tab.
    suggested: Vec<Track>,
    suggest_rev: u64,
    /// The track those were last asked for.
    suggest_seed: Option<Kind>,
    now: Option<Track>,
    idle_since: Instant,
    quit: bool,
    /// Ticks in a row with no sound; `levels` stop after a couple of seconds of it.
    quiet_ticks: u32,
}

pub fn run() -> Result<(), String> {
    let path = crate::socket_path();
    if UnixStream::connect(&path).is_ok() {
        return Err("already running".into());
    }
    detach();
    let dir = path.parent().ok_or("bad socket path")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;

    let (tx, rx) = channel();
    let player = Player::new(tx.clone())?;
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    accept(listener, tx.clone());

    let (eq, eq_preset) = load_eq();
    player.set_eq(eq);
    let settings = load_settings();
    player.set_normalize(settings.normalize);
    let playlists = load_playlists();
    let mut daemon = Daemon {
        player,
        settings,
        settings_rev: 0,
        rng: SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64) | 1,
        shuffle_seen: Vec::new(),
        sleep_at: None,
        sleep_eot: false,
        prefetched: None,
        playlists,
        playlists_rev: 0,
        lyrics: json!({"type": "lyrics", "id": null, "synced": [], "plain": ""}),
        lyrics_rev: 0,
        lyrics_seed: None,
        scrobble: None,
        genre_seed: None,
        eq_genre: None,
        eq,
        eq_preset,
        eq_rev: 0,
        tx,
        clients: BTreeMap::new(),
        queue: Vec::new(),
        queue_pos: None,
        queue_rev: 0,
        auto_from: None,
        similar_seed: None,
        similar_pending: false,
        favorites: load_tracks("favorites.json"),
        fav_rev: 0,
        history: load_tracks("history.json"),
        history_rev: 0,
        suggested: Vec::new(),
        suggest_rev: 0,
        suggest_seed: None,
        now: None,
        idle_since: Instant::now(),
        quit: false,
        quiet_ticks: u32::MAX,
    };
    let mut next = Instant::now() + TICK;
    let mut ticks = 0u64;
    while !daemon.quit {
        match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(event) => {
                daemon.on_event(event);
                daemon.broadcast();
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if Instant::now() >= next {
            next = Instant::now() + TICK;
            ticks += 1;
            daemon.on_tick();
            daemon.send_levels();
            if ticks % SLOW_EVERY == 0 {
                daemon.broadcast();
            }
        }
    }
    let _ = std::fs::remove_file(&path);
    Ok(())
}

/// Leave the terminal's session so closing the terminal does not stop the music.
fn detach() {
    unsafe {
        libc::setsid();
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
}

fn accept(listener: UnixListener, tx: Sender<Event>) {
    thread::spawn(move || {
        let mut id = 0u64;
        loop {
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(_) => {
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            let Ok(out) = stream.try_clone() else { continue };
            // A stalled client must not hold up the others for long.
            let _ = out.set_write_timeout(Some(Duration::from_millis(500)));
            id += 1;
            if tx.send(Event::Connected(id, out)).is_err() {
                return;
            }
            let tx = tx.clone();
            thread::spawn(move || {
                for line in BufReader::new(stream).lines() {
                    let Ok(line) = line else { break };
                    if tx.send(Event::Line(id, line)).is_err() {
                        return;
                    }
                }
                let _ = tx.send(Event::Gone(id));
            });
        }
    });
}

/// A saved track list next to the socket.
fn list_path(name: &str) -> PathBuf {
    crate::socket_path().with_file_name(name)
}

fn load_tracks(name: &str) -> Vec<Track> {
    std::fs::read_to_string(list_path(name))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(Track::from_json).collect()))
        .unwrap_or_default()
}

/// Write to a temporary file first so a crash cannot leave half a list behind.
fn save_tracks(name: &str, tracks: &[Track]) -> std::io::Result<()> {
    let path = list_path(name);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, format!("{:#}\n", tracks_json(tracks)))?;
    std::fs::rename(&tmp, &path)
}

fn load_playlists() -> Vec<(String, Vec<Track>)> {
    let v: Value = std::fs::read_to_string(list_path("playlists.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let name = p["name"].as_str()?.to_string();
            let tracks = p["tracks"].as_array()?.iter().filter_map(Track::from_json).collect();
            Some((name, tracks))
        })
        .collect()
}

fn load_eq() -> (EqSettings, Option<String>) {
    let mut eq = EqSettings::default();
    let Some(v) = std::fs::read_to_string(list_path("eq.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return (eq, Some("Flat".into()));
    };
    eq.on = v["on"].as_bool().unwrap_or(false);
    eq.preamp = (v["preamp"].as_f64().unwrap_or(0.0) as f32).clamp(-EQ_MAX_DB, EQ_MAX_DB);
    if let Some(gains) = v["gains"].as_array().filter(|a| a.len() == eq.gains.len()) {
        for (gain, value) in eq.gains.iter_mut().zip(gains) {
            *gain = (value.as_f64().unwrap_or(0.0) as f32).clamp(-EQ_MAX_DB, EQ_MAX_DB);
        }
    }
    (eq, v["preset"].as_str().map(String::from))
}

fn tracks_json(tracks: &[Track]) -> Value {
    Value::Array(tracks.iter().map(Track::to_json).collect())
}

impl Daemon {
    fn on_event(&mut self, event: Event) {
        match event {
            Event::Connected(id, out) => {
                self.clients.insert(id, Client { out, queue_rev: u64::MAX, fav_rev: u64::MAX, history_rev: u64::MAX, suggest_rev: u64::MAX, eq_rev: u64::MAX, settings_rev: u64::MAX, playlists_rev: u64::MAX, lyrics_rev: u64::MAX, levels: false });
            }
            Event::Line(id, line) => self.on_line(id, &line),
            Event::Gone(id) => self.drop_client(id),
            Event::PlayerError(gen, e) if gen == self.player.gen() => {
                self.notify(&format!("Playback failed: {e}"));
                // Skip a broken track; a broken station just stops.
                if !self.advance(false) {
                    self.stop();
                }
            }
            Event::PlayerError(..) => {}
            Event::Found(client, id, result) => {
                let reply = match result {
                    Ok(tracks) => json!({"type": "results", "id": id, "tracks": tracks_json(&tracks)}),
                    Err(e) => json!({"type": "results", "id": id, "error": e}),
                };
                self.send(client, &reply);
            }
            Event::Similar(seed, tracks) => self.add_similar(&seed, tracks),
            Event::Genre(seed, genre) => {
                if self.genre_seed.as_ref() == Some(&seed) && self.settings.auto_eq {
                    self.auto_preset(genre);
                }
            }
            Event::Lyrics(seed, message) => {
                if self.lyrics_seed.as_ref() == Some(&seed) {
                    self.lyrics = message;
                    self.lyrics_rev += 1;
                }
            }
            Event::Suggested(seed, tracks) => {
                if self.suggest_seed.as_ref() == Some(&seed) {
                    self.suggested = tracks;
                    self.suggest_rev += 1;
                }
            }
        }
    }

    fn on_line(&mut self, client: u64, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return };
        let index = v["index"].as_u64().map(|i| i as usize);
        match v["cmd"].as_str().unwrap_or("") {
            "play_list" => {
                self.queue = v["tracks"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Track::from_json).collect())
                    .unwrap_or_default();
                self.queue_rev += 1;
                self.queue_pos = None;
                self.auto_from = None;
                self.similar_seed = None;
                self.shuffle_seen.clear();
                self.play_queue(index.unwrap_or(0));
            }
            "play_track" => {
                if let Some(track) = Track::from_json(&v["track"]) {
                    self.queue_pos = None;
                    self.start(track);
                }
            }
            "play_index" => {
                if let Some(i) = index {
                    self.play_queue(i);
                }
            }
            "enqueue" => {
                if let Some(track) = Track::from_json(&v["track"]) {
                    // Ahead of the auto-added songs, but never before the one playing.
                    let at = match self.auto_from {
                        Some(auto) => auto.max(self.queue_pos.map_or(0, |pos| pos + 1)).min(self.queue.len()),
                        None => self.queue.len(),
                    };
                    self.queue.insert(at, track);
                    if self.auto_from.is_some() {
                        self.auto_from = Some(at + 1);
                    }
                    self.queue_rev += 1;
                }
            }
            "remove" => {
                if let Some(i) = index.filter(|&i| i < self.queue.len()) {
                    self.queue.remove(i);
                    self.queue_rev += 1;
                    self.queue_pos = match self.queue_pos {
                        Some(pos) if pos == i => None,
                        Some(pos) if pos > i => Some(pos - 1),
                        other => other,
                    };
                    self.auto_from = self.auto_from.map(|auto| if i < auto { auto - 1 } else { auto });
                }
            }
            "clear" => {
                self.queue.clear();
                self.queue_rev += 1;
                self.queue_pos = None;
                self.auto_from = None;
                self.similar_seed = None;
            }
            "favorite" => {
                if let Some(track) = Track::from_json(&v["track"]) {
                    self.set_favorite(track, v["on"].as_bool());
                }
            }
            "clear_history" => {
                self.history.clear();
                self.save_history();
            }
            "toggle" => self.toggle_pause(),
            "stop" => self.stop(),
            "next" => {
                self.advance(false);
            }
            "prev" => self.previous(),
            "seek" => {
                if let Some(delta) = v["delta"].as_f64() {
                    self.seek(self.player.position() + delta);
                }
            }
            "seek_to" => {
                if let Some(position) = v["position"].as_f64() {
                    self.seek(position);
                }
            }
            "volume" => {
                if let Some(delta) = v["delta"].as_i64() {
                    self.player.set_volume(self.player.volume() as i64 + delta);
                }
            }
            "set_volume" => {
                if let Some(value) = v["value"].as_f64() {
                    self.player.set_volume(value.round() as i64);
                }
            }
            "search" => {
                let id = v["id"].as_u64().unwrap_or(0);
                let query = v["query"].as_str().unwrap_or("").trim().to_string();
                let source = v["source"].as_str().unwrap_or("").to_string();
                let tx = self.tx.clone();
                thread::spawn(move || {
                    let result = match source.as_str() {
                        "radio" => sources::search_radio(&query),
                        "local" => Ok(sources::local_tracks(&query)),
                        _ => sources::search_youtube(&query),
                    };
                    let _ = tx.send(Event::Found(client, id, result));
                });
            }
            "settings" => {
                if let Some(on) = v["shuffle"].as_bool() {
                    self.settings.shuffle = on;
                    self.shuffle_seen.clear();
                    self.prefetched = None;
                }
                if let Some(mode) = v["repeat"].as_str().filter(|r| ["off", "all", "one"].contains(r)) {
                    self.settings.repeat = mode.to_string();
                    self.prefetched = None;
                }
                if let Some(on) = v["normalize"].as_bool() {
                    self.settings.normalize = on;
                    self.player.set_normalize(on);
                    // Heard from the next song; restart this one where it is so it applies now.
                    if self.now.as_ref().is_some_and(|t| !t.live()) {
                        self.seek(self.player.position());
                    }
                }
                if let Some(on) = v["speaker_fix"].as_bool() {
                    self.settings.speaker_fix = on;
                }
                if let Some(on) = v["auto_eq"].as_bool() {
                    self.settings.auto_eq = on;
                    // Look up the song playing now, too.
                    self.genre_seed = None;
                    if !on {
                        self.eq_genre = None;
                        self.eq_rev += 1;
                    }
                }
                if let Some(gb) = v["cap_gb"].as_f64() {
                    self.settings.cap_gb = gb.max(0.0);
                    self.trim_music_folder();
                }
                self.settings_rev += 1;
                let s = &self.settings;
                let body = json!({"shuffle": s.shuffle, "repeat": s.repeat, "normalize": s.normalize, "cap_gb": s.cap_gb,
                                 "speaker_fix": s.speaker_fix, "auto_eq": s.auto_eq});
                let _ = std::fs::write(list_path("settings.json"), body.to_string());
            }
            "sleep" => {
                let minutes = v["minutes"].as_f64().unwrap_or(0.0);
                self.sleep_eot = minutes < 0.0;
                self.sleep_at = (minutes > 0.0).then(|| Instant::now() + Duration::from_secs_f64(minutes * 60.0));
            }
            "move" => {
                let (from, to) = (v["from"].as_u64().map(|i| i as usize), v["to"].as_u64().map(|i| i as usize));
                if let (Some(from), Some(to)) = (from, to) {
                    if from < self.queue.len() && to < self.queue.len() && from != to {
                        let track = self.queue.remove(from);
                        self.queue.insert(to, track);
                        // Keep pointing at the song that is playing.
                        self.queue_pos = self.queue_pos.map(|pos| {
                            if pos == from {
                                to
                            } else if from < pos && to >= pos {
                                pos - 1
                            } else if from > pos && to <= pos {
                                pos + 1
                            } else {
                                pos
                            }
                        });
                        self.queue_rev += 1;
                        self.prefetched = None;
                    }
                }
            }
            "playlist_save" => {
                let name = v["name"].as_str().unwrap_or("").trim().to_string();
                if !name.is_empty() {
                    let tracks: Vec<Track> = self.queue.iter().filter(|t| !t.live()).cloned().collect();
                    match self.playlists.iter_mut().find(|(n, _)| *n == name) {
                        Some((_, list)) => *list = tracks,
                        None => self.playlists.push((name.clone(), tracks)),
                    }
                    self.save_playlists();
                    self.notify(&format!("Saved playlist: {name}"));
                }
            }
            "playlist_add" => {
                let name = v["name"].as_str().unwrap_or("").trim().to_string();
                if let (false, Some(track)) = (name.is_empty(), Track::from_json(&v["track"])) {
                    let at = match self.playlists.iter().position(|(n, _)| *n == name) {
                        Some(at) => at,
                        None => {
                            self.playlists.push((name.clone(), Vec::new()));
                            self.playlists.len() - 1
                        }
                    };
                    let list = &mut self.playlists[at].1;
                    if !list.iter().any(|t| t.kind == track.kind) {
                        list.push(track.clone());
                    }
                    self.save_playlists();
                    self.notify(&format!("Added to {name}: {}", track.title));
                }
            }
            "playlist_delete" => {
                let name = v["name"].as_str().unwrap_or("");
                self.playlists.retain(|(n, _)| n != name);
                self.save_playlists();
            }
            "playlist_play" => {
                let name = v["name"].as_str().unwrap_or("");
                if let Some((_, tracks)) = self.playlists.iter().find(|(n, _)| n == name).filter(|(_, t)| !t.is_empty()) {
                    self.queue = tracks.clone();
                    self.queue_rev += 1;
                    self.queue_pos = None;
                    self.auto_from = None;
                    self.similar_seed = None;
                    self.shuffle_seen.clear();
                    let start = if self.settings.shuffle && index.is_none() {
                        self.random(self.queue.len())
                    } else {
                        index.unwrap_or(0)
                    };
                    self.play_queue(start);
                }
            }
            "eq" => {
                if let Some(on) = v["on"].as_bool() {
                    self.eq.on = on;
                }
                if let Some(preamp) = v["preamp"].as_f64() {
                    self.eq.preamp = (preamp as f32).clamp(-EQ_MAX_DB, EQ_MAX_DB);
                }
                if let Some((name, gains)) = v["preset"].as_str().and_then(|p| EQ_PRESETS.iter().find(|(n, _)| *n == p)) {
                    self.eq.gains = *gains;
                    self.eq.on = true;
                    self.eq_preset = Some(name.to_string());
                } else if let Some(gains) = v["gains"].as_array().filter(|a| a.len() == self.eq.gains.len()) {
                    for (gain, value) in self.eq.gains.iter_mut().zip(gains) {
                        *gain = (value.as_f64().unwrap_or(0.0) as f32).clamp(-EQ_MAX_DB, EQ_MAX_DB);
                    }
                    self.eq_preset = None;
                }
                self.player.set_eq(self.eq);
                self.eq_rev += 1;
                let _ = std::fs::write(list_path("eq.json"), self.eq_json().to_string());
            }
            "shutdown" => self.quit = true,
            "levels" => {
                if let Some(c) = self.clients.get_mut(&client) {
                    c.levels = v["on"].as_bool().unwrap_or(true);
                }
            }
            _ => {}
        }
    }

    fn on_tick(&mut self) {
        self.want_similar();
        self.want_suggested();
        self.want_lyrics();
        self.want_genre();
        self.prefetch();
        self.check_scrobble();
        // The output can change between songs (headphones in or out).
        let speakers = self.settings.speaker_fix && self.player.on_builtin_speakers();
        if speakers != self.eq.speakers {
            self.eq.speakers = speakers;
            self.player.set_eq(self.eq);
            self.eq_rev += 1;
        }
        if self.sleep_at.is_some_and(|at| Instant::now() >= at) {
            self.sleep_at = None;
            if self.now.is_some() && !self.player.paused() {
                self.toggle_pause();
            }
            self.notify("Sleep timer: paused");
        }
        if self.now.is_some() && self.player.finished() {
            if self.sleep_eot {
                // The sleep timer was waiting for this song to end.
                self.sleep_eot = false;
                self.stop();
                self.notify("Sleep timer: stopped");
                self.announce(&json!({"type": "finished"}));
            } else if self.advance(true) {
                self.announce(&json!({"type": "finished"}));
            } else if !self.similar_pending {
                // Otherwise wait: the similar songs are about to arrive.
                self.stop();
                self.announce(&json!({"type": "finished"}));
            }
        }
        let audible = self.now.is_some() && !self.player.paused();
        self.player.set_active(audible);

        if !self.clients.is_empty() || self.now.is_some() {
            self.idle_since = Instant::now();
        } else if self.idle_since.elapsed() > IDLE_EXIT {
            self.quit = true;
        }
    }

    /// While the last queued song plays, ask for songs like it, once per song.
    fn want_similar(&mut self) {
        // Repeat plays the queue again instead of growing it.
        if self.settings.repeat != "off" {
            return;
        }
        let Some(Track { kind: Kind::YouTube(id), artist, .. }) = &self.now else { return };
        let last = self.queue_pos.is_some_and(|pos| pos + 1 == self.queue.len());
        if !last || self.similar_seed.as_ref() == Some(id) {
            return;
        }
        self.similar_seed = Some(id.clone());
        self.similar_pending = true;
        let (id, artist, tx) = (id.clone(), artist.clone(), self.tx.clone());
        thread::spawn(move || {
            let mut tracks = sources::youtube_mix(&id).unwrap_or_default();
            // No mix for this video: more from the same artist is the next best thing.
            if tracks.is_empty() && !artist.is_empty() {
                tracks = sources::search_youtube(&artist).unwrap_or_default();
            }
            let _ = tx.send(Event::Similar(id, tracks));
        });
    }

    /// Look up the lyrics of the current song, once per song.
    fn want_lyrics(&mut self) {
        let Some(track) = self.now.as_ref().filter(|t| !t.live()) else { return };
        if self.lyrics_seed.as_ref() == Some(&track.kind) {
            return;
        }
        self.lyrics_seed = Some(track.kind.clone());
        let id = track.to_json()["id"].clone();
        // Clear the old song's lyrics at once; the new ones follow when found.
        self.lyrics = json!({"type": "lyrics", "id": id, "synced": [], "plain": "", "loading": true});
        self.lyrics_rev += 1;
        let (track, tx) = (track.clone(), self.tx.clone());
        thread::spawn(move || {
            let (synced, plain) = sources::lyrics(&track).unwrap_or_default();
            let synced: Vec<Value> = synced.into_iter().map(|(t, line)| json!([t, line])).collect();
            let message = json!({"type": "lyrics", "id": id, "synced": synced, "plain": plain});
            let _ = tx.send(Event::Lyrics(track.kind, message));
        });
    }

    /// With the automatic equalizer on, look up the genre of each new song.
    fn want_genre(&mut self) {
        if !self.settings.auto_eq {
            return;
        }
        let Some(track) = self.now.as_ref().filter(|t| !t.live()) else { return };
        if self.genre_seed.as_ref() == Some(&track.kind) {
            return;
        }
        self.genre_seed = Some(track.kind.clone());
        let (track, tx) = (track.clone(), self.tx.clone());
        thread::spawn(move || {
            let genre = sources::genre(&track);
            let _ = tx.send(Event::Genre(track.kind, genre));
        });
    }

    /// Switch to the preset for this genre. A genre with no fitting preset, or
    /// none found, gets the vocal preset.
    fn auto_preset(&mut self, genre: Option<String>) {
        let name = genre.as_deref().and_then(sources::preset_for_genre).unwrap_or("Vocal");
        if let Some((name, gains)) = EQ_PRESETS.iter().find(|(n, _)| *n == name) {
            self.eq.gains = *gains;
            self.eq.on = true;
            self.eq_preset = Some(name.to_string());
            self.player.set_eq(self.eq);
        }
        self.eq_genre = Some(genre.unwrap_or_else(|| "unknown genre".into()));
        self.eq_rev += 1;
    }

    /// Download the next song while this one plays, so it starts at once.
    fn prefetch(&mut self) {
        if !self.player.started() || self.settings.shuffle || self.settings.repeat == "one" {
            return;
        }
        let Some(pos) = self.queue_pos else { return };
        let next = if pos + 1 < self.queue.len() {
            pos + 1
        } else if self.settings.repeat == "all" && !self.queue.is_empty() {
            0
        } else {
            return;
        };
        let kind = self.queue[next].kind.clone();
        if self.prefetched.as_ref() == Some(&kind) {
            return;
        }
        if let Kind::YouTube(id) = &kind {
            crate::cache_download(id);
        }
        self.prefetched = Some(kind);
    }

    /// Scrobble the song once it has played half its length or four minutes.
    fn check_scrobble(&mut self) {
        let Some(s) = self.scrobble.as_mut().filter(|s| !s.sent) else { return };
        if self.now.as_ref().map(|t| &t.kind) != Some(&s.track.kind) {
            return;
        }
        let Some(duration) = s.track.duration.filter(|d| *d > 30.0) else { return };
        if self.player.position() < (duration / 2.0).min(240.0) {
            return;
        }
        s.sent = true;
        let (track, started) = (s.track.clone(), s.started);
        thread::spawn(move || {
            if let Some(account) = lastfm::account() {
                let (artist, title) = sources::song_names(&track);
                let _ = lastfm::scrobble(&account, &artist, &title, track.duration, started);
            }
        });
    }

    fn save_playlists(&mut self) {
        self.playlists_rev += 1;
        let body: Vec<Value> =
            self.playlists.iter().map(|(name, tracks)| json!({"name": name, "tracks": tracks_json(tracks)})).collect();
        if let Err(e) = std::fs::write(list_path("playlists.json"), Value::Array(body).to_string()) {
            self.notify(&format!("Could not save playlists: {e}"));
        }
    }

    /// Keep the music folder under its size limit, sparing favorites, saved
    /// playlists and the songs queued now.
    fn trim_music_folder(&self) {
        if self.settings.cap_gb <= 0.0 {
            return;
        }
        let cap = (self.settings.cap_gb * 1e9) as u64;
        let index = std::fs::read_to_string(crate::music_dir().join(".muzik.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .unwrap_or(Value::Null);
        let kept = self.favorites.iter().chain(self.playlists.iter().flat_map(|(_, t)| t)).chain(&self.queue);
        let keep: Vec<String> = kept
            .filter_map(|t| match &t.kind {
                Kind::YouTube(id) => index[id].as_str().map(String::from),
                Kind::Local(path) => std::path::Path::new(path).file_name()?.to_str().map(String::from),
                Kind::Radio(_) => None,
            })
            .collect();
        let recent: Vec<String> = self
            .history
            .iter()
            .filter_map(|t| match &t.kind {
                Kind::YouTube(id) => Some(id.clone()),
                _ => None,
            })
            .collect();
        thread::spawn(move || crate::trim_music(cap, &keep, &recent));
    }

    /// A number below `n` (xorshift; plenty for shuffling).
    fn random(&mut self, n: usize) -> usize {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        (self.rng % n.max(1) as u64) as usize
    }

    /// Next song for shuffle: one not yet played this round.
    fn shuffle_pick(&mut self) -> Option<usize> {
        let pos = self.queue_pos;
        let fresh = |d: &Self| -> Vec<usize> {
            (0..d.queue.len()).filter(|&i| Some(i) != pos && !d.shuffle_seen.contains(&d.queue[i].kind)).collect()
        };
        let mut bag = fresh(self);
        if bag.is_empty() && self.settings.repeat == "all" {
            self.shuffle_seen.clear();
            bag = fresh(self);
        }
        if bag.is_empty() {
            return None;
        }
        let k = self.random(bag.len());
        Some(bag[k])
    }

    /// Ask what would follow the current song, once per song.
    fn want_suggested(&mut self) {
        let Some(track) = self.now.as_ref().filter(|t| !t.live()) else { return };
        if self.suggest_seed.as_ref() == Some(&track.kind) {
            return;
        }
        self.suggest_seed = Some(track.kind.clone());
        let (track, tx) = (track.clone(), self.tx.clone());
        thread::spawn(move || {
            let tracks = sources::suggested(&track);
            let _ = tx.send(Event::Suggested(track.kind, tracks));
        });
    }

    /// Append the similar songs, unless the listener moved on while they were fetched.
    fn add_similar(&mut self, seed: &str, tracks: Vec<Track>) {
        if self.similar_seed.as_deref() != Some(seed) {
            return;
        }
        self.similar_pending = false;
        let playing_seed = self.now.as_ref().is_some_and(|t| t.kind == Kind::YouTube(seed.to_string()));
        let last = self.queue_pos.is_some_and(|pos| pos + 1 == self.queue.len());
        if !playing_seed || !last {
            return;
        }
        let from = self.queue.len();
        for track in tracks {
            if !self.queue.iter().any(|t| t.kind == track.kind) {
                self.queue.push(track);
            }
        }
        if self.queue.len() > from {
            self.auto_from.get_or_insert(from);
            self.queue_rev += 1;
        }
    }

    /// Add or remove a favorite; `on: None` flips it.
    fn set_favorite(&mut self, track: Track, on: Option<bool>) {
        let at = self.favorites.iter().position(|t| t.kind == track.kind);
        match (at, on.unwrap_or(at.is_none())) {
            (Some(i), false) => {
                self.favorites.remove(i);
            }
            (None, true) => self.favorites.push(track),
            _ => return,
        }
        self.fav_rev += 1;
        if let Err(e) = save_tracks("favorites.json", &self.favorites) {
            self.notify(&format!("Could not save favorites: {e}"));
        }
    }

    /// Put a track at the top of the history, once.
    fn remember(&mut self, track: &Track) {
        if self.history.first().is_some_and(|t| t.kind == track.kind) {
            return;
        }
        self.history.retain(|t| t.kind != track.kind);
        self.history.insert(0, track.clone());
        self.history.truncate(HISTORY_MAX);
        self.save_history();
    }

    fn save_history(&mut self) {
        self.history_rev += 1;
        if let Err(e) = save_tracks("history.json", &self.history) {
            self.notify(&format!("Could not save history: {e}"));
        }
    }

    fn start(&mut self, track: Track) {
        self.player.play(&track.kind, 0.0);
        self.remember(&track);
        if !self.shuffle_seen.contains(&track.kind) {
            self.shuffle_seen.push(track.kind.clone());
        }
        self.scrobble = None;
        if !track.live() {
            if let Some(account) = lastfm::account() {
                self.scrobble = Some(Scrobble { track: track.clone(), started: unix_now(), sent: false });
                let t = track.clone();
                thread::spawn(move || {
                    let (artist, title) = sources::song_names(&t);
                    let _ = lastfm::now_playing(&account, &artist, &title, t.duration);
                });
            }
        }
        self.now = Some(track);
        self.trim_music_folder();
    }

    fn stop(&mut self) {
        self.player.stop();
        self.now = None;
    }

    fn play_queue(&mut self, index: usize) {
        if let Some(track) = self.queue.get(index).cloned() {
            self.queue_pos = Some(index);
            self.start(track);
        }
    }

    /// Move on from the current track, as shuffle and repeat say. False when
    /// there is nothing to move to. `natural`: the song played to its end, so
    /// "repeat one" plays it again; skipping moves on even then.
    fn advance(&mut self, natural: bool) -> bool {
        let Some(pos) = self.queue_pos else { return false };
        if natural && self.settings.repeat == "one" {
            self.play_queue(pos);
            return true;
        }
        let next = if self.settings.shuffle {
            self.shuffle_pick()
        } else if pos + 1 < self.queue.len() {
            Some(pos + 1)
        } else if self.settings.repeat == "all" && !self.queue.is_empty() {
            Some(0)
        } else {
            None
        };
        match next {
            Some(i) => {
                self.play_queue(i);
                true
            }
            None => false,
        }
    }

    fn previous(&mut self) {
        let Some(track) = self.now.clone() else { return };
        if track.live() {
            return;
        }
        match self.queue_pos {
            Some(pos) if pos > 0 && self.player.position() < 4.0 => self.play_queue(pos - 1),
            _ => self.start(track),
        }
    }

    fn toggle_pause(&mut self) {
        let Some(track) = &self.now else { return };
        if !track.live() {
            self.player.toggle_pause();
        } else if self.player.paused() {
            // A paused radio stream goes stale; reconnect to get back to live.
            let kind = track.kind.clone();
            self.player.play(&kind, 0.0);
        } else {
            self.player.stop_paused();
        }
    }

    fn seek(&mut self, target: f64) {
        let Some(track) = &self.now else { return };
        let Some(duration) = track.duration.filter(|_| !track.live()) else {
            return;
        };
        let was_paused = self.player.paused();
        let target = target.clamp(0.0, (duration - 1.0).max(0.0));
        let kind = track.kind.clone();
        self.player.play(&kind, target);
        if was_paused {
            self.player.toggle_pause();
        }
    }

    fn eq_json(&self) -> Value {
        json!({
            "type": "eq",
            "on": self.eq.on,
            "speakers": self.eq.speakers,
            "genre": self.eq_genre,
            "preamp": self.eq.preamp,
            "gains": self.eq.gains,
            "preset": self.eq_preset,
            "presets": EQ_PRESETS.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        })
    }

    fn state(&self) -> Value {
        let paused = self.player.paused();
        json!({
            "type": "state",
            "now": self.now.as_ref().map(Track::to_json),
            "paused": paused,
            "loading": self.now.is_some() && !self.player.started() && !paused,
            "position": (self.player.position() * 100.0).round() / 100.0,
            "volume": self.player.volume(),
            "queue_pos": self.queue_pos,
            "queue_len": self.queue.len(),
            "sleep": if self.sleep_eot {
                json!(-1)
            } else {
                self.sleep_at.map_or(Value::Null, |at| json!(at.saturating_duration_since(Instant::now()).as_secs()))
            },
        })
    }

    /// Push state, and whatever else changed, to every client.
    fn broadcast(&mut self) {
        let ids: Vec<u64> = self.clients.keys().copied().collect();
        for id in ids {
            let client = &self.clients[&id];
            let mut text = String::new();
            if client.queue_rev != self.queue_rev {
                text += &json!({"type": "queue", "tracks": tracks_json(&self.queue)}).to_string();
                text.push('\n');
            }
            if client.fav_rev != self.fav_rev {
                text += &json!({"type": "favorites", "tracks": tracks_json(&self.favorites)}).to_string();
                text.push('\n');
            }
            if client.history_rev != self.history_rev {
                text += &json!({"type": "history", "tracks": tracks_json(&self.history)}).to_string();
                text.push('\n');
            }
            if client.settings_rev != self.settings_rev {
                let s = &self.settings;
                let user = lastfm::account().map(|a| a.user);
                let m = json!({"type": "settings", "shuffle": s.shuffle, "repeat": s.repeat,
                               "normalize": s.normalize, "cap_gb": s.cap_gb, "lastfm": user,
                               "speaker_fix": s.speaker_fix, "auto_eq": s.auto_eq});
                text += &m.to_string();
                text.push('\n');
            }
            if client.playlists_rev != self.playlists_rev {
                let lists: Vec<Value> =
                    self.playlists.iter().map(|(name, tracks)| json!({"name": name, "tracks": tracks_json(tracks)})).collect();
                text += &json!({"type": "playlists", "lists": lists}).to_string();
                text.push('\n');
            }
            if client.lyrics_rev != self.lyrics_rev {
                text += &self.lyrics.to_string();
                text.push('\n');
            }
            if client.eq_rev != self.eq_rev {
                text += &self.eq_json().to_string();
                text.push('\n');
            }
            if client.suggest_rev != self.suggest_rev {
                text += &json!({"type": "suggested", "tracks": tracks_json(&self.suggested)}).to_string();
                text.push('\n');
            }
            text += &self.state().to_string();
            text.push('\n');
            let (queue_rev, fav_rev, history_rev, suggest_rev, eq_rev) =
                (self.queue_rev, self.fav_rev, self.history_rev, self.suggest_rev, self.eq_rev);
            let (settings_rev, playlists_rev, lyrics_rev) = (self.settings_rev, self.playlists_rev, self.lyrics_rev);
            let client = self.clients.get_mut(&id).unwrap();
            client.queue_rev = queue_rev;
            client.fav_rev = fav_rev;
            client.history_rev = history_rev;
            client.suggest_rev = suggest_rev;
            client.eq_rev = eq_rev;
            client.settings_rev = settings_rev;
            client.playlists_rev = playlists_rev;
            client.lyrics_rev = lyrics_rev;
            if client.out.write_all(text.as_bytes()).is_err() {
                self.drop_client(id);
            }
        }
    }

    /// Send the peaks since the last tick to the clients that want them: while there is
    /// sound, and for two seconds of zeros after it stops, for the meters to fall back.
    fn send_levels(&mut self) {
        let (l, r) = self.player.take_peaks();
        if l == 0.0 && r == 0.0 {
            self.quiet_ticks = self.quiet_ticks.saturating_add(1);
            if self.quiet_ticks > 60 {
                return;
            }
        } else {
            self.quiet_ticks = 0;
        }
        let round = |x: f32| (x.min(4.0) * 1000.0).round() / 1000.0;
        let message = json!({"type": "levels", "l": round(l), "r": round(r)});
        for id in self.clients.iter().filter(|(_, c)| c.levels).map(|(id, _)| *id).collect::<Vec<_>>() {
            self.send(id, &message);
        }
    }

    fn send(&mut self, id: u64, message: &Value) {
        let Some(client) = self.clients.get_mut(&id) else { return };
        if client.out.write_all(format!("{message}\n").as_bytes()).is_err() {
            self.drop_client(id);
        }
    }

    fn notify(&mut self, text: &str) {
        self.announce(&json!({"type": "notice", "text": text}));
    }

    fn announce(&mut self, message: &Value) {
        for id in self.clients.keys().copied().collect::<Vec<_>>() {
            self.send(id, message);
        }
    }

    fn drop_client(&mut self, id: u64) {
        if let Some(client) = self.clients.remove(&id) {
            let _ = client.out.shutdown(Shutdown::Both);
        }
    }
}
