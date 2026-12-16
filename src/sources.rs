//! Where music comes from: YouTube search (via yt-dlp), the Radio Browser directory
//! and the songs already saved in the music folder.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use crate::{Kind, Track};

pub fn search_youtube(query: &str) -> Result<Vec<Track>, String> {
    youtube_list(&format!("ytsearch30:{query}"))
}

/// Songs longer than this are albums and compilations, not what a mix should play.
const MIX_MAX_SECS: f64 = 900.0;

/// Songs like this one: YouTube's own "Mix" radio playlist seeded by the video.
/// The seed itself is left out.
pub fn youtube_mix(id: &str) -> Result<Vec<Track>, String> {
    let mut tracks = youtube_list(&format!("https://www.youtube.com/watch?v={id}&list=RD{id}"))?;
    tracks.retain(|t| t.kind != Kind::YouTube(id.to_string()) && t.duration.is_some_and(|d| d <= MIX_MAX_SECS));
    Ok(tracks)
}

/// How many songs the Suggested tab lists.
const SUGGESTED: usize = 10;

/// What YouTube would play after this track: the head of its mix. A track that
/// is not from YouTube is looked up there first.
pub fn suggested(track: &Track) -> Vec<Track> {
    let id = match &track.kind {
        Kind::YouTube(id) => Some(id.clone()),
        _ => {
            let query = format!("{} {}", track.artist, track.title);
            search_youtube(query.trim()).ok().and_then(|found| {
                found.into_iter().find_map(|t| match t.kind {
                    Kind::YouTube(id) => Some(id),
                    _ => None,
                })
            })
        }
    };
    let Some(id) = id else { return Vec::new() };
    let mut tracks = youtube_mix(&id).unwrap_or_default();
    // No mix for this video: more from the same artist is the next best thing.
    if tracks.is_empty() && !track.artist.is_empty() {
        tracks = search_youtube(&track.artist).unwrap_or_default();
        tracks.retain(|t| t.kind != Kind::YouTube(id.clone()) && t.duration.is_some_and(|d| d <= MIX_MAX_SECS));
    }
    tracks.truncate(SUGGESTED);
    tracks
}

/// The videos of a yt-dlp search or playlist, without resolving each one.
fn youtube_list(target: &str) -> Result<Vec<Track>, String> {
    let out = Command::new("yt-dlp")
        .args(["--flat-playlist", "--no-warnings", "--socket-timeout", "10", "--playlist-end", "30", "--print"])
        .arg("%(id)s\t%(duration)s\t%(channel,uploader)s\t%(title)s")
        .arg(target)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("yt-dlp: {e}"))?;
    let tracks: Vec<Track> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(4, '\t');
            let (id, duration, channel, title) =
                (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
            Some(Track {
                title: title.to_string(),
                artist: if channel == "NA" { String::new() } else { channel.to_string() },
                duration: duration.parse().ok(),
                kind: Kind::YouTube(id.to_string()),
            })
        })
        .collect();
    if tracks.is_empty() && !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err.lines().last().unwrap_or("yt-dlp search failed").to_string());
    }
    Ok(tracks)
}

const AUDIO_EXTS: [&str; 10] = ["webm", "m4a", "mp3", "opus", "ogg", "flac", "wav", "aac", "mp4", "mka"];

/// What ffprobe says about a saved file: its length and any tags it carries.
#[derive(Clone, Default)]
struct Meta {
    duration: Option<f64>,
    artist: String,
    title: String,
    album: String,
    track: u32,
}

/// Files already probed, so only new files cost an ffprobe run.
static PROBED: Mutex<Option<HashMap<PathBuf, Meta>>> = Mutex::new(None);

/// The saved songs in the music folder, by file name. A query keeps the songs
/// that contain every one of its words.
pub fn local_tracks(query: &str) -> Vec<Track> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(crate::music_dir())
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    paths.retain(|p| {
        let hidden = p.file_name().and_then(|n| n.to_str()).is_none_or(|n| n.starts_with('.'));
        let audio = p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| AUDIO_EXTS.contains(&e.to_lowercase().as_str()));
        !hidden && audio && p.is_file()
    });
    paths.sort();

    let known = PROBED.lock().ok().and_then(|d| d.clone()).unwrap_or_default();
    let probes: Vec<_> = paths
        .iter()
        .filter(|p| !known.contains_key(*p))
        .map(|p| {
            let p = p.clone();
            thread::spawn(move || {
                let meta = probe(&p);
                (p, meta)
            })
        })
        .collect();
    let mut probed = known;
    for handle in probes {
        if let Ok((path, Some(meta))) = handle.join() {
            probed.insert(path, meta);
        }
    }
    if let Ok(mut cache) = PROBED.lock() {
        *cache = Some(probed.clone());
    }

    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut found: Vec<(Meta, Track)> = paths
        .into_iter()
        .filter_map(|path| {
            let stem = path.file_stem()?.to_str()?.to_string();
            let meta = probed.get(&path).cloned().unwrap_or_default();
            // Tags first; otherwise the file name, which muzik writes as "artist-song" in snake case.
            let (artist, title) = if !meta.title.is_empty() {
                (meta.artist.clone(), meta.title.clone())
            } else {
                match stem.split_once('-') {
                    Some((artist, song)) if !artist.is_empty() && !song.is_empty() => (words_of(artist), words_of(song)),
                    _ => (String::new(), words_of(&stem)),
                }
            };
            let text = format!("{artist} {title} {}", meta.album).to_lowercase();
            if !words.iter().all(|w| text.contains(w)) {
                return None;
            }
            let track = Track { title, artist, duration: meta.duration, kind: Kind::Local(path.to_str()?.to_string()) };
            Some((meta, track))
        })
        .collect();
    // By artist, then album and track number, then title.
    found.sort_by_cached_key(|(meta, t)| (t.artist.to_lowercase(), meta.album.to_lowercase(), meta.track, t.title.to_lowercase()));
    found.into_iter().map(|(_, t)| t).collect()
}

/// "rebel_yell" as "Rebel Yell".
fn words_of(snake: &str) -> String {
    snake
        .split(['_', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            chars.next().map(|c| c.to_uppercase().chain(chars).collect::<String>()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn probe(path: &Path) -> Option<Meta> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration:format_tags:stream_tags", "-of", "json"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    // Tag names differ in case between containers: "artist", "ARTIST", "Artist".
    let mut tags: HashMap<String, String> = HashMap::new();
    let streams = v["streams"].as_array().cloned().unwrap_or_default();
    for source in streams.iter().map(|s| &s["tags"]).chain([&v["format"]["tags"]]) {
        for (k, val) in source.as_object().into_iter().flatten() {
            if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                tags.entry(k.to_lowercase()).or_insert_with(|| s.to_string());
            }
        }
    }
    let tag = |k: &str| tags.get(k).cloned().unwrap_or_default();
    Some(Meta {
        duration: v["format"]["duration"].as_str().and_then(|d| d.parse().ok()).filter(|d: &f64| *d > 0.0),
        artist: tag("artist"),
        title: tag("title"),
        album: tag("album"),
        // "3/12" is track 3 of 12.
        track: tag("track").split('/').next().and_then(|n| n.trim().parse().ok()).unwrap_or(0),
    })
}

/// Artist and song name as a lyrics or scrobbling service would know them,
/// pulled out of titles like "Artist - Song (Official Video) ft. Someone".
pub fn song_names(track: &Track) -> (String, String) {
    let mut title = crate::strip_brackets(&track.title);
    let lower = title.to_lowercase();
    if let Some(at) = [" ft. ", " ft ", " feat. ", " feat ", " featuring "].iter().filter_map(|p| lower.find(p)).min() {
        title.truncate(at);
    }
    let artist = track.artist.trim_end_matches(" - Topic").trim_end_matches("VEVO").trim().to_string();
    for sep in [" - ", " – ", " — ", " | ", " ｜ "] {
        if let Some((left, right)) = title.split_once(sep) {
            let (left, mut right) = (left.trim(), right.trim());
            // "Artist - Artist - Song"
            if let Some(rest) = right.strip_prefix(left).and_then(|r| r.trim_start().strip_prefix('-')) {
                right = rest.trim();
            }
            return (left.to_string(), right.to_string());
        }
    }
    (artist, title.trim().to_string())
}

/// The song's genre as the iTunes catalog lists it ("Rock", "Hip-Hop/Rap"),
/// found by artist and song name. No account or key is needed.
pub fn genre(track: &Track) -> Option<String> {
    let (artist, title) = song_names(track);
    if title.is_empty() {
        return None;
    }
    let url = format!(
        "https://itunes.apple.com/search?media=music&entity=song&limit=5&term={}",
        encode(&format!("{artist} {title}"))
    );
    let v: serde_json::Value = serde_json::from_str(&fetch(&url).ok()?).ok()?;
    let hits = v["results"].as_array()?;
    // Prefer a hit by the same artist; otherwise trust the search's first answer.
    let same = |h: &&serde_json::Value| {
        h["artistName"].as_str().is_some_and(|a| !artist.is_empty() && a.to_lowercase().contains(&artist.to_lowercase()))
    };
    let hit = hits.iter().find(same).or(hits.first())?;
    hit["primaryGenreName"].as_str().map(String::from)
}

/// The equalizer preset that suits a genre, if one does.
pub fn preset_for_genre(genre: &str) -> Option<&'static str> {
    let g = genre.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| g.contains(w));
    Some(if has(&["hip-hop", "rap", "reggae", "trap", "dubstep", "drum"]) {
        "Bass"
    } else if has(&["dance", "electronic", "house", "techno", "trance", "edm", "disco"]) {
        "Dance"
    } else if has(&["metal", "rock", "punk", "grunge", "alternative", "blues", "indie"]) {
        "Rock"
    } else if has(&["jazz"]) {
        "Jazz"
    } else if has(&["classical", "opera", "soundtrack", "score", "instrumental"]) {
        "Classical"
    } else if has(&["singer", "folk", "country", "americana", "r&b", "soul", "gospel", "christian"]) {
        "Vocal"
    } else if has(&["pop", "latin", "k-pop", "world"]) {
        "Pop"
    } else if has(&["easy", "ambient", "new age", "lounge", "chill"]) {
        "Soft"
    } else {
        return None;
    })
}

/// Lyrics from LRCLIB: lines with the second they start at when synced
/// lyrics exist, otherwise plain text. None when nothing was found.
pub fn lyrics(track: &Track) -> Option<(Vec<(f64, String)>, String)> {
    let (artist, title) = song_names(track);
    if title.is_empty() {
        return None;
    }
    let mut urls = vec![format!("https://lrclib.net/api/search?track_name={}&artist_name={}", encode(&title), encode(&artist))];
    urls.push(format!("https://lrclib.net/api/search?q={}", encode(&format!("{artist} {title}"))));
    for url in urls {
        let Ok(body) = fetch(&url) else { continue };
        let Ok(serde_json::Value::Array(hits)) = serde_json::from_str::<serde_json::Value>(&body) else { continue };
        // Prefer synced lyrics of about the same length as this recording.
        let near = |h: &serde_json::Value| match (h["duration"].as_f64(), track.duration) {
            (Some(a), Some(b)) => (a - b).abs() <= 6.0,
            _ => false,
        };
        let synced = |h: &serde_json::Value| h["syncedLyrics"].as_str().is_some_and(|s| !s.trim().is_empty());
        let plain = |h: &serde_json::Value| h["plainLyrics"].as_str().is_some_and(|s| !s.trim().is_empty());
        let pick = hits
            .iter()
            .find(|h| synced(h) && near(h))
            .or_else(|| hits.iter().find(|h| synced(h)))
            .or_else(|| hits.iter().find(|h| plain(h)));
        if let Some(hit) = pick {
            let lines = hit["syncedLyrics"].as_str().map(parse_lrc).unwrap_or_default();
            let text = hit["plainLyrics"].as_str().unwrap_or("").trim().to_string();
            return Some((lines, text));
        }
    }
    None
}

/// "[01:02.50] words" lines as (62.5, "words"); a line may carry several stamps.
fn parse_lrc(text: &str) -> Vec<(f64, String)> {
    let mut lines = Vec::new();
    for raw in text.lines() {
        let mut rest = raw.trim();
        let mut stamps = Vec::new();
        while let Some(body) = rest.strip_prefix('[') {
            let Some(end) = body.find(']') else { break };
            let stamp = &body[..end];
            rest = &body[end + 1..];
            if let Some((m, s)) = stamp.split_once(':') {
                if let (Ok(m), Ok(s)) = (m.parse::<f64>(), s.parse::<f64>()) {
                    stamps.push(m * 60.0 + s);
                }
            }
        }
        for t in stamps {
            lines.push((t, rest.trim().to_string()));
        }
    }
    lines.sort_by(|a, b| a.0.total_cmp(&b.0));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yt(title: &str, artist: &str) -> Track {
        Track { title: title.into(), artist: artist.into(), duration: None, kind: Kind::YouTube("x".into()) }
    }

    #[test]
    fn names_from_titles() {
        assert_eq!(song_names(&yt("Johnny Cash - Hurt", "Johnny Cash")), ("Johnny Cash".into(), "Hurt".into()));
        assert_eq!(song_names(&yt("Johnny Cash - Johnny Cash - Rusty Cage", "x")), ("Johnny Cash".into(), "Rusty Cage".into()));
        assert_eq!(song_names(&yt("Rihanna - Stay ft. Mikky Ekko", "x")), ("Rihanna".into(), "Stay".into()));
        assert_eq!(song_names(&yt("Another Love (Official Video)", "Tom Odell - Topic")), ("Tom Odell".into(), "Another Love".into()));
    }

    #[test]
    fn genres() {
        assert_eq!(preset_for_genre("Hip-Hop/Rap"), Some("Bass"));
        assert_eq!(preset_for_genre("Alternative"), Some("Rock"));
        assert_eq!(preset_for_genre("Country"), Some("Vocal"));
        assert_eq!(preset_for_genre("Electronic"), Some("Dance"));
        assert_eq!(preset_for_genre("Comedy"), None);
    }

    #[test]
    fn lrc() {
        let l = parse_lrc("[00:01.50] one
[01:00.00][00:30.00] two
noise");
        assert_eq!(l, vec![(1.5, "one".into()), (30.0, "two".into()), (60.0, "two".into())]);
    }
}

const RADIO_HOSTS: [&str; 3] = [
    "de1.api.radio-browser.info",
    "fi1.api.radio-browser.info",
    "de2.api.radio-browser.info",
];

/// Empty query returns the most popular stations.
pub fn search_radio(query: &str) -> Result<Vec<Track>, String> {
    // A pasted stream URL plays directly, bypassing the directory. This rescues
    // stations whose directory entry points at a dead stream server.
    let q = query.trim();
    if q.starts_with("http://") || q.starts_with("https://") {
        return Ok(vec![Track {
            title: q.to_string(),
            artist: "custom stream".to_string(),
            duration: None,
            kind: Kind::Radio(q.to_string()),
        }]);
    }
    let path = if query.trim().is_empty() {
        "stations/topclick/80?hidebroken=true".to_string()
    } else {
        format!(
            "stations/search?name={}&limit=80&order=clickcount&reverse=true&hidebroken=true",
            encode(query.trim())
        )
    };
    let mut last_err = String::from("radio directory unreachable");
    for host in RADIO_HOSTS {
        match fetch(&format!("https://{host}/json/{path}")) {
            Ok(body) => return parse_stations(&body),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn fetch(url: &str) -> Result<String, String> {
    ureq::get(url)
        .set("User-Agent", "muzik/0.1")
        .timeout(Duration::from_secs(8))
        .call()
        .map_err(|e| e.to_string())?
        .into_string()
        .map_err(|e| e.to_string())
}

fn parse_stations(body: &str) -> Result<Vec<Track>, String> {
    let json: serde_json::Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let text = |v: &serde_json::Value, key: &str| v[key].as_str().unwrap_or("").trim().to_string();
    Ok(json
        .as_array()
        .ok_or("unexpected radio directory response")?
        .iter()
        .filter_map(|s| {
            let url = [text(s, "url_resolved"), text(s, "url")]
                .into_iter()
                .find(|u| u.starts_with("http"))?;
            let name = text(s, "name");
            if name.is_empty() {
                return None;
            }
            let mut info: Vec<String> = Vec::new();
            let country = text(s, "countrycode");
            if !country.is_empty() {
                info.push(country);
            }
            let tags: Vec<&str> = s["tags"].as_str().unwrap_or("").split(',').take(3).collect();
            let tags = tags.join(", ");
            if !tags.trim().is_empty() {
                info.push(tags);
            }
            match (text(s, "codec"), s["bitrate"].as_u64().unwrap_or(0)) {
                (c, 0) if !c.is_empty() => info.push(c),
                (c, b) if b > 0 => info.push(format!("{c} {b}k").trim().to_string()),
                _ => {}
            }
            Some(Track {
                title: name,
                artist: info.join(" · "),
                duration: None,
                kind: Kind::Radio(url),
            })
        })
        .collect())
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}
