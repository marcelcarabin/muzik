# muzik

Muzik is a terminal music player written in Rust, with an optional macOS menu bar app. It searches YouTube and internet radio stations, plays local files, and keeps playing in the background after the terminal UI is closed.

Playback runs in a background daemon that the terminal UI and the menu bar app both control over a Unix socket (`~/.muzik/sock`, one JSON object per line; the protocol is documented at the top of `src/daemon.rs`). Audio is decoded by `ffmpeg` and played through `cpal`.

## Features

- Tabs: Search (YouTube), Radio (stations from the radio-browser directory, or a pasted stream URL), Local (saved tracks in `~/Downloads/music`), Queue, Favorites, History, Suggested, Lyrics (from lrclib.net) and Playlists.
- Queue with reordering, shuffle, repeat (off, all, one) and a sleep timer (15, 30, 60 minutes or end of song). When the queue ends, similar songs are appended.
- Played YouTube tracks are saved to `~/Downloads/music` and reused, so a song downloads once. A size cap for that folder can be set. `muzik tidy` renames saved files to artist-song.
- Equalizer with presets and a volume normalizer.
- Cover art from YouTube thumbnails, and genre lookup through the iTunes catalog.
- Optional Last.fm scrobbling.
- Mouse wheel support in the terminal UI.
- Menu bar app (macOS 14 or later): a panel for search, queue and playback, Now Playing and media key integration, a global shortcut (Control-Option-M) and a double-tap-M shortcut that opens or closes the panel.

## Requirements

- macOS. The player uses macOS paths (`~/.Trash`) and the menu bar app is macOS only.
- Rust toolchain with Cargo (edition 2021).
- `ffmpeg` and `yt-dlp` on `PATH`. `ffprobe` (part of ffmpeg) is used to read local file metadata.
  ```sh
  brew install ffmpeg yt-dlp
  ```
- For the menu bar app: macOS 14 or later and `swiftc`.

`muzik` also searches `/opt/homebrew/bin`, `/usr/local/bin` and `~/.local/bin` for these tools.

## Build and install

```sh
cargo install --path .          # installs ~/.cargo/bin/muzik
```

Or build only: `cargo build --release` (binary at `target/release/muzik`).

Menu bar app:

```sh
menubar/build.sh                # builds ~/Applications/Muzik.app
menubar/build.sh /path/to/Muzik.app
```

The menu bar app starts the player by running a `muzik` binary found in `~/.cargo/bin`, `/opt/homebrew/bin`, `/usr/local/bin` or `~/.local/bin`, so install the Rust binary first. The build script signs with the first Apple Development or Developer ID identity in the keychain, or ad hoc if there is none. An ad hoc signature works, but macOS asks for the Accessibility permission (needed for double-tap M) again after every rebuild.

## Usage

```
muzik            open the player (starts the background player if needed)
muzik daemon     run the background player in the foreground
muzik quit       stop the background player
muzik tidy       rename saved tracks to artist-song
muzik lastfm-login   connect a Last.fm account
```

Leaving the UI with `q` keeps the music playing; `muzik` reopens it.

### Keys

| Key | Action |
| --- | --- |
| `1` to `9` | Search, Radio, Local, Queue, Favorites, History, Suggested, Lyrics, Playlists |
| `Tab` | Next tab |
| `/` or `i` | Edit the query (Search, Radio). `Enter` runs it, `Esc` or `Down` leaves it |
| `j`/`k` or Down/Up | Move selection |
| `g`/`G` or Home/End | First / last |
| `Enter` | Play the selected item |
| `a` | Add to queue |
| `f` | Toggle favorite |
| `Space` | Pause or resume |
| `n` / `p` | Next / previous |
| `s` | Stop |
| `l`/`h` or Right/Left | Seek +10 s / -10 s |
| `+` / `-` | Volume +5 / -5 |
| `z` | Toggle shuffle |
| `r` | Cycle repeat |
| `t` | Cycle sleep timer |
| `e` / `E` | Next equalizer preset / equalizer on or off |
| `d` | Remove from queue, favorites or playlists, or move a saved song to the Trash (Local) |
| `c` | Clear queue or history |
| `J` / `K` | Move queue entry down / up |
| `w` | Save the queue as a playlist |
| `q` | Close the UI, keep playing |
| `Q` | Stop the player and quit |

## Files

- `~/.muzik/` holds the socket and the player's state: `settings.json`, `favorites.json`, `history.json`, `playlists.json`, `eq.json` and, after `muzik lastfm-login`, `lastfm.json` (mode 0600).
- `~/Downloads/music/` holds saved tracks and the index `.muzik.json` (YouTube id to file name).

## Last.fm

Run `muzik lastfm-login`. It asks for the API key and shared secret of a Last.fm API account that you create at <https://www.last.fm/api/account/create>, then walks through authorization. Nothing is sent to Last.fm before you do this. The key, secret and session key are stored unencrypted in `~/.muzik/lastfm.json`, which is created with mode 0600.

## Network use

Searches and downloads go through `yt-dlp` (YouTube). The player also contacts i.ytimg.com (thumbnails), the radio-browser directory, itunes.apple.com (metadata), lrclib.net (lyrics) and, if configured, ws.audioscrobbler.com (Last.fm).

## License

MIT. See `LICENSE`.
