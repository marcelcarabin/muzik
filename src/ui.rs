use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Cell, Padding, Paragraph, Row, Table, TableState};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::{App, Tab, Track};

const TEXT: Color = Color::Rgb(226, 229, 245);
const MUTED: Color = Color::Rgb(128, 134, 164);
const FAINT: Color = Color::Rgb(66, 70, 96);
const PINK: Color = Color::Rgb(255, 95, 162);
const VIOLET: Color = Color::Rgb(167, 119, 255);
const CYAN: Color = Color::Rgb(80, 220, 235);
const SELECT_BG: Color = Color::Rgb(44, 40, 72);
const WARN: Color = Color::Rgb(255, 184, 108);

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Pink to violet to cyan, t in 0..=1.
fn gradient(t: f32) -> Color {
    let stops = [(255.0, 95.0, 162.0), (167.0, 119.0, 255.0), (80.0, 220.0, 235.0)];
    let t = t.clamp(0.0, 1.0) * 2.0;
    let (a, b, f) = if t < 1.0 { (stops[0], stops[1], t) } else { (stops[1], stops[2], t - 1.0) };
    let mix = |x: f32, y: f32| (x + (y - x) * f) as u8;
    Color::Rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    let [header, body, playing, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(6),
        Constraint::Length(5),
        Constraint::Length(1),
    ])
    .areas(area);
    app.player_top = playing.y;

    draw_header(f, app, header);
    match app.tab {
        Tab::Search => draw_browser(f, app, body),
        Tab::Radio => draw_browser(f, app, body),
        Tab::Local => {
            let now = app.now.clone();
            let (used, disk, free) = app.space;
            let room = if app.cap_gb > 0.0 {
                format!("{} / {} limit", crate::human_size(used), crate::human_size((app.cap_gb * 1e9) as u64))
            } else {
                format!("{} / {} disk · {} free", crate::human_size(used), crate::human_size(disk), crate::human_size(free))
            };
            let title = format!(" Local · {} · {room} ", app.local.len());
            draw_tracks(
                f,
                body,
                &title,
                &app.local,
                &mut app.local_state,
                |_, t| now.as_ref().is_some_and(|n| n.kind == t.kind),
                &app.favorites,
                if app.local_loading { "Reading the music folder…" } else { "No saved songs yet. Songs played from Search are kept in ~/Downloads/music." },
            );
        }
        Tab::Queue => {
            let now = app.now.clone();
            let pos = app.queue_pos;
            let title = format!(" Queue · {} ", app.queue.len());
            draw_tracks(
                f,
                body,
                &title,
                &app.queue,
                &mut app.queue_state,
                |i, t| pos == Some(i) && now.as_ref().is_some_and(|n| n.kind == t.kind),
                &app.favorites,
                "Queue is empty. Play something from Search, or press a to add a track.",
            );
        }
        Tab::Favorites => {
            let now = app.now.clone();
            let title = format!(" Favorites · {} ", app.favorites.len());
            draw_tracks(
                f,
                body,
                &title,
                &app.favorites,
                &mut app.favorites_state,
                |_, t| now.as_ref().is_some_and(|n| n.kind == t.kind),
                &app.favorites,
                "No favorites yet. Press f on a song or station to keep it here.",
            );
        }
        Tab::History => {
            let now = app.now.clone();
            let title = format!(" History · {} ", app.history.len());
            draw_tracks(
                f,
                body,
                &title,
                &app.history,
                &mut app.history_state,
                |_, t| now.as_ref().is_some_and(|n| n.kind == t.kind),
                &app.favorites,
                "Nothing played yet.",
            );
        }
        Tab::Lyrics => draw_lyrics(f, app, body),
        Tab::Playlists => {
            let lists: Vec<Track> = app
                .playlists
                .iter()
                .map(|(name, tracks)| Track {
                    title: name.clone(),
                    artist: format!("{} songs", tracks.len()),
                    duration: Some(tracks.iter().filter_map(|t| t.duration).sum()),
                    kind: crate::Kind::Local(format!("playlist:{name}")),
                })
                .collect();
            let title = format!(" Playlists · {} ", lists.len());
            draw_tracks(
                f,
                body,
                &title,
                &lists,
                &mut app.playlists_state,
                |_, _| false,
                &[],
                "No saved playlists. Press w in the Queue tab to save the queue.",
            );
        }
        Tab::Suggested => {
            let now = app.now.clone();
            let title = format!(" Suggested · {} ", app.suggested.len());
            draw_tracks(
                f,
                body,
                &title,
                &app.suggested,
                &mut app.suggested_state,
                |_, t| now.as_ref().is_some_and(|n| n.kind == t.kind),
                &app.favorites,
                "Play a song: the songs that would follow it show up here.",
            );
        }
    }
    // Cover art left of the player, two pixels per cell (half blocks).
    let playing = match &app.art {
        Some((_, pixels)) if area.width >= 80 => {
            let rows = playing.height;
            let side = rows * 2;
            let art = Rect { x: playing.x, y: playing.y, width: side, height: rows };
            draw_art(f, pixels, art);
            let shift = side + 1;
            Rect { x: playing.x + shift, width: playing.width.saturating_sub(shift), ..playing }
        }
        _ => playing,
    };
    draw_playing(f, app, playing);
    draw_footer(f, app, footer);
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let mut spans = vec![
        Span::styled(" ♫ ", Style::new().fg(PINK)),
        Span::styled("muzik", Style::new().fg(TEXT).add_modifier(Modifier::BOLD)),
        Span::raw("   "),
    ];
    let tabs = [
        (Tab::Search, "Web"),
        (Tab::Radio, "Radio"),
        (Tab::Local, "Local"),
        (Tab::Queue, "Queue"),
        (Tab::Favorites, "Favorites"),
        (Tab::History, "History"),
        (Tab::Suggested, "Suggested"),
        (Tab::Lyrics, "Lyrics"),
        (Tab::Playlists, "Playlists"),
    ];
    for (i, (tab, name)) in tabs.into_iter().enumerate() {
        let label = format!(" {} {name} ", i + 1);
        spans.push(if tab == app.tab {
            Span::styled(label, Style::new().fg(Color::Black).bg(VIOLET).add_modifier(Modifier::BOLD))
        } else {
            Span::styled(label, Style::new().fg(MUTED))
        });
        spans.push(Span::raw(" "));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);

    if let Some((text, _)) = &app.status {
        let line = Line::from(Span::styled(format!("{text} "), Style::new().fg(WARN)));
        let width = (area.width / 2).max(10);
        let right = Rect { x: area.right().saturating_sub(width), width: width.min(area.width), ..area };
        f.render_widget(Paragraph::new(line).alignment(Alignment::Right), right);
    }
}

/// Search and Radio tabs: an input box above a result list.
fn draw_browser(f: &mut Frame, app: &mut App, area: Rect) {
    let radio = app.tab == Tab::Radio;
    let [input_area, list_area] = Layout::vertical([Constraint::Length(3), Constraint::Min(3)]).areas(area);

    let (input, hint, busy) = if radio {
        (&app.radio_input, "station name, or leave empty for the most popular", app.radio_loading)
    } else {
        (&app.search_input, "song, artist, album…", app.searching)
    };
    let accent = if app.editing { PINK } else { FAINT };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent))
        .title(Span::styled(
            if radio { " Find stations " } else { " Search the web " },
            Style::new().fg(if app.editing { PINK } else { MUTED }),
        ))
        .padding(Padding::horizontal(1));
    let icon = if busy { SPINNER[(app.tick / 2) as usize % SPINNER.len()] } else { "⌕" };
    let mut spans = vec![Span::styled(format!("{icon} "), Style::new().fg(VIOLET))];
    if input.is_empty() && !app.editing {
        spans.push(Span::styled(format!("press / to type: {hint}"), Style::new().fg(FAINT)));
    } else if input.is_empty() {
        spans.push(Span::styled(hint, Style::new().fg(FAINT)));
    } else {
        spans.push(Span::styled(input.clone(), Style::new().fg(TEXT)));
    }
    let cursor_x = input_area.x + 4 + input.width() as u16;
    f.render_widget(Paragraph::new(Line::from(spans)).block(block), input_area);
    if app.editing && cursor_x < input_area.right().saturating_sub(1) {
        f.set_cursor_position((cursor_x, input_area.y + 1));
    }

    let now = app.now.clone();
    let playing = |_: usize, t: &Track| now.as_ref().is_some_and(|n| n.kind == t.kind);
    if radio {
        let title = format!(" Stations · {} ", app.stations.len());
        let empty = if app.radio_loading { "Tuning in to the directory…" } else { "No stations. Press / to search." };
        draw_tracks(f, list_area, &title, &app.stations, &mut app.radio_state, playing, &app.favorites, empty);
    } else {
        let title = format!(" Results · {} ", app.results.len());
        let empty = if app.searching { "Searching…" } else { "Search for something to play." };
        draw_tracks(f, list_area, &title, &app.results, &mut app.search_state, playing, &app.favorites, empty);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_tracks(
    f: &mut Frame,
    area: Rect,
    title: &str,
    tracks: &[Track],
    state: &mut TableState,
    is_playing: impl Fn(usize, &Track) -> bool,
    favorites: &[Track],
    empty: &str,
) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(FAINT))
        .title(Span::styled(title.to_string(), Style::new().fg(MUTED)))
        .padding(Padding::horizontal(1));

    if tracks.is_empty() {
        let inner = block.inner(area);
        f.render_widget(block, area);
        let middle = Rect { y: inner.y + inner.height / 2, height: inner.height.min(1), ..inner };
        f.render_widget(
            Paragraph::new(Span::styled(empty.to_string(), Style::new().fg(MUTED))).alignment(Alignment::Center),
            middle,
        );
        return;
    }

    let rows = tracks.iter().enumerate().map(|(i, t)| {
        let playing = is_playing(i, t);
        let marker = if playing {
            Cell::from(Span::styled(" ♪", Style::new().fg(PINK).add_modifier(Modifier::BOLD)))
        } else {
            Cell::from(Span::styled(format!("{:>2}", i + 1), Style::new().fg(FAINT)))
        };
        let title_style = if playing {
            Style::new().fg(PINK).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(TEXT)
        };
        let heart = if favorites.iter().any(|fav| fav.kind == t.kind) { "♥" } else { "" };
        let tail = if t.live() {
            Span::styled("LIVE", Style::new().fg(FAINT))
        } else {
            Span::styled(t.duration.map(clock).unwrap_or_default(), Style::new().fg(MUTED))
        };
        Row::new([
            marker,
            Cell::from(Span::styled(heart, Style::new().fg(PINK))),
            Cell::from(Span::styled(t.title.clone(), title_style)),
            Cell::from(Span::styled(t.artist.clone(), Style::new().fg(MUTED))),
            Cell::from(Line::from(tail).alignment(Alignment::Right)),
        ])
    });
    let table = Table::new(
        rows,
        [Constraint::Length(3), Constraint::Length(1), Constraint::Fill(3), Constraint::Fill(2), Constraint::Length(8)],
    )
    .column_spacing(2)
    .block(block)
    .row_highlight_style(Style::new().bg(SELECT_BG).add_modifier(Modifier::BOLD))
    .highlight_symbol(Span::styled("▌", Style::new().fg(VIOLET)));
    f.render_stateful_widget(table, area, state);
}

/// Lyrics of the song playing, the current line kept in the middle.
fn draw_lyrics(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(FAINT))
        .title(Span::styled(" Lyrics ", Style::new().fg(MUTED)))
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let message = |text: &str| Paragraph::new(Span::styled(text.to_string(), Style::new().fg(MUTED)));
    if app.now.is_none() {
        f.render_widget(message("Nothing playing."), inner);
        return;
    }
    if app.lyrics_synced.is_empty() {
        let text = if app.lyrics_loading {
            "Looking for lyrics…".to_string()
        } else if app.lyrics_plain.is_empty() {
            "No lyrics found for this song.".to_string()
        } else {
            app.lyrics_plain.clone()
        };
        f.render_widget(message(&text).wrap(ratatui::widgets::Wrap { trim: false }), inner);
        return;
    }
    let at = app.shown_position();
    let current = app.lyrics_synced.iter().rposition(|(t, _)| *t <= at);
    let lines: Vec<Line> = app
        .lyrics_synced
        .iter()
        .enumerate()
        .map(|(i, (_, text))| {
            let style = if Some(i) == current {
                Style::new().fg(PINK).add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(MUTED)
            };
            Line::from(Span::styled(if text.is_empty() { "♪".to_string() } else { text.clone() }, style))
        })
        .collect();
    let scroll = current.unwrap_or(0).saturating_sub(inner.height as usize / 2) as u16;
    f.render_widget(Paragraph::new(lines).alignment(Alignment::Center).scroll((scroll, 0)), inner);
}

fn draw_playing(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(FAINT))
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [title_row, artist_row, bar_row] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Length(1)]).areas(inner);

    let volume = app.remote.volume();
    let steps = (volume as usize + 5) / 10;
    let volume_line = Line::from(vec![
        Span::styled("vol ", Style::new().fg(MUTED)),
        Span::styled("━".repeat(steps), Style::new().fg(CYAN)),
        Span::styled("─".repeat(10 - steps), Style::new().fg(FAINT)),
        Span::styled(format!(" {volume:>3}%"), Style::new().fg(MUTED)),
    ]);
    let volume_width = 19u16.min(title_row.width);
    let volume_area = Rect {
        x: title_row.right() - volume_width,
        width: volume_width,
        ..title_row
    };
    let title_area = Rect { width: title_row.width.saturating_sub(volume_width + 2), ..title_row };
    f.render_widget(Paragraph::new(volume_line).alignment(Alignment::Right), volume_area);

    let Some(track) = &app.now else {
        f.render_widget(
            Paragraph::new(Span::styled("■  Nothing playing", Style::new().fg(MUTED))),
            title_area,
        );
        f.render_widget(
            Paragraph::new(Span::styled("─".repeat(bar_row.width as usize), Style::new().fg(FAINT))),
            bar_row,
        );
        return;
    };

    let loading = app.loading();
    let (icon, icon_color) = if loading {
        (SPINNER[(app.tick / 2) as usize % SPINNER.len()], WARN)
    } else if app.remote.paused() {
        ("⏸", MUTED)
    } else {
        ("▶", PINK)
    };
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(format!("{icon}  "), Style::new().fg(icon_color)),
            Span::styled(track.title.clone(), Style::new().fg(TEXT).add_modifier(Modifier::BOLD)),
            Span::styled(if app.is_favorite(track) { "  ♥" } else { "" }, Style::new().fg(PINK)),
        ])),
        title_area,
    );
    let mut detail = if loading { "loading…".to_string() } else { track.artist.clone() };
    // Modes that change what plays next.
    let mut modes = Vec::new();
    if app.shuffle {
        modes.push("shuffle".to_string());
    }
    if app.repeat != "off" {
        modes.push(format!("repeat {}", app.repeat));
    }
    match app.sleep {
        Some(-1) => modes.push("sleep at end".into()),
        Some(s) => modes.push(format!("sleep {}m", (s + 59) / 60)),
        None => {}
    }
    if !modes.is_empty() {
        detail = format!("{detail}   · {}", modes.join(" · "));
    }
    f.render_widget(
        Paragraph::new(Line::from(vec![Span::raw("   "), Span::styled(detail, Style::new().fg(MUTED))])),
        artist_row,
    );

    let position = app.shown_position();
    if track.live() {
        let on_air = !app.remote.paused() && !loading;
        let pulse = on_air && (app.tick / 15) % 2 == 0;
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("● ", Style::new().fg(if pulse { PINK } else { FAINT })),
                Span::styled("LIVE", Style::new().fg(if on_air { PINK } else { MUTED }).add_modifier(Modifier::BOLD)),
                Span::styled(format!("  {}", clock(position)), Style::new().fg(MUTED)),
            ])),
            bar_row,
        );
        return;
    }

    let duration = track.duration.unwrap_or(0.0);
    let position = if duration > 0.0 { position.min(duration) } else { position };
    let (left, right) = (clock(position), if duration > 0.0 { clock(duration) } else { "-:--".into() });
    let width = (bar_row.width as usize).saturating_sub(left.len() + right.len() + 2);
    let ratio = if duration > 0.0 { (position / duration).clamp(0.0, 1.0) } else { 0.0 };
    let filled = ((width as f64 * ratio) as usize).min(width.saturating_sub(1));
    let mut spans = vec![Span::styled(format!("{left} "), Style::new().fg(TEXT))];
    for i in 0..filled {
        spans.push(Span::styled("━", Style::new().fg(gradient(i as f32 / width.max(2) as f32))));
    }
    if width > 0 {
        spans.push(Span::styled("●", Style::new().fg(gradient(filled as f32 / width.max(2) as f32))));
        spans.push(Span::styled("─".repeat(width - filled - 1), Style::new().fg(FAINT)));
    }
    spans.push(Span::styled(format!(" {right}"), Style::new().fg(MUTED)));
    f.render_widget(Paragraph::new(Line::from(spans)), bar_row);
}

/// A square picture, ART pixels a side, scaled into `area`: each cell shows
/// two pixels, the top one as the "▀" color and the bottom one as background.
fn draw_art(f: &mut Frame, pixels: &[[u8; 3]], area: Rect) {
    let (w, h) = (area.width as usize, area.height as usize * 2);
    if w == 0 || h == 0 || pixels.len() < crate::ART * crate::ART {
        return;
    }
    let at = |x: usize, y: usize| {
        let p = pixels[(y * crate::ART / h) * crate::ART + x * crate::ART / w];
        Color::Rgb(p[0], p[1], p[2])
    };
    let lines: Vec<Line> = (0..area.height as usize)
        .map(|row| {
            Line::from(
                (0..w).map(|x| Span::styled("▀", Style::new().fg(at(x, row * 2)).bg(at(x, row * 2 + 1)))).collect::<Vec<_>>(),
            )
        })
        .collect();
    f.render_widget(Paragraph::new(lines), area);
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    let keys: &[(&str, &str)] = if app.editing {
        &[("enter", "search"), ("esc", "results"), ("tab", "next tab"), ("ctrl-c", "quit")]
    } else {
        match app.tab {
            Tab::Search => &[
                ("/", "search"), ("enter", "play"), ("a", "queue"), ("f", "favorite"), ("space", "pause"),
                ("n/p", "next/prev"), ("←/→", "seek"), ("+/-", "volume"), ("q/Q", "close/quit"),
            ],
            Tab::Radio => &[
                ("/", "find"), ("enter", "tune in"), ("f", "favorite"), ("space", "pause"), ("s", "stop"),
                ("+/-", "volume"), ("tab", "next tab"), ("q/Q", "close/quit"),
            ],
            Tab::Local => &[
                ("enter", "play all from here"), ("a", "queue"), ("f", "favorite"), ("d", "trash"), ("space", "pause"),
                ("n/p", "next/prev"), ("←/→", "seek"), ("+/-", "volume"), ("q/Q", "close/quit"),
            ],
            Tab::Queue => &[
                ("enter", "play"), ("J/K", "move"), ("w", "save"), ("d", "remove"), ("c", "clear"), ("f", "favorite"), ("space", "pause"),
                ("n/p", "next/prev"), ("←/→", "seek"), ("+/-", "volume"), ("q/Q", "close/quit"),
            ],
            Tab::History => &[
                ("enter", "play"), ("a", "queue"), ("f", "favorite"), ("c", "clear"), ("space", "pause"),
                ("n/p", "next/prev"), ("←/→", "seek"), ("+/-", "volume"), ("q/Q", "close/quit"),
            ],
            Tab::Lyrics => &[
                ("space", "pause"), ("n/p", "next/prev"), ("←/→", "seek"), ("z", "shuffle"), ("r", "repeat"),
                ("t", "sleep"), ("q/Q", "close/quit"),
            ],
            Tab::Playlists => &[
                ("enter", "play"), ("d", "delete"), ("space", "pause"), ("n/p", "next/prev"), ("z", "shuffle"),
                ("r", "repeat"), ("q/Q", "close/quit"),
            ],
            Tab::Suggested => &[
                ("enter", "play all from here"), ("a", "queue"), ("f", "favorite"), ("space", "pause"),
                ("n/p", "next/prev"), ("←/→", "seek"), ("+/-", "volume"), ("q/Q", "close/quit"),
            ],
            Tab::Favorites => &[
                ("enter", "play"), ("a", "queue"), ("f", "unfavorite"), ("space", "pause"),
                ("n/p", "next/prev"), ("←/→", "seek"), ("+/-", "volume"), ("q/Q", "close/quit"),
            ],
        }
    };
    let mut spans = vec![Span::raw(" ")];
    for (key, what) in keys {
        spans.push(Span::styled(*key, Style::new().fg(VIOLET).add_modifier(Modifier::BOLD)));
        spans.push(Span::styled(format!(" {what}   "), Style::new().fg(MUTED)));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}
