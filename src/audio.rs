//! Audio engine: ffmpeg decodes any URL to raw PCM on a pipe, cpal plays it.

use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::daemon::Event;
use crate::Kind;

/// Centre frequencies of the equalizer bands, in Hz.
pub const EQ_BANDS: [f32; 10] = [60.0, 170.0, 310.0, 600.0, 1000.0, 3000.0, 6000.0, 12000.0, 14000.0, 16000.0];
/// Furthest a band or the preamp can be pushed, in dB either way.
pub const EQ_MAX_DB: f32 = 12.0;
/// Named band settings, in dB.
pub const EQ_PRESETS: [(&str, [f32; 10]); 11] = [
    ("Flat", [0.0; 10]),
    ("Rock", [5.0, 4.0, 2.0, -1.0, -2.0, 0.0, 2.0, 4.0, 5.0, 5.0]),
    ("Pop", [-1.0, 1.0, 3.0, 4.0, 3.0, 1.0, 0.0, -1.0, -1.0, -1.0]),
    ("Jazz", [3.0, 2.0, 1.0, 2.0, -1.0, -1.0, 0.0, 1.0, 2.0, 3.0]),
    ("Classical", [3.0, 2.0, 1.0, 0.0, 0.0, 0.0, -1.0, -2.0, -2.0, -3.0]),
    ("Dance", [6.0, 5.0, 2.0, 0.0, 0.0, -2.0, -1.0, 1.0, 3.0, 3.0]),
    ("Vocal", [-3.0, -2.0, 0.0, 2.0, 4.0, 4.0, 3.0, 1.0, 0.0, -1.0]),
    ("Bass", [7.0, 6.0, 5.0, 3.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    ("Treble", [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 3.0, 5.0, 6.0, 7.0]),
    ("Loudness", [6.0, 4.0, 0.0, 0.0, -1.0, 0.0, 0.0, 1.0, 4.0, 5.0]),
    ("Soft", [2.0, 1.0, 0.0, -1.0, -1.0, 0.0, 1.0, 2.0, 3.0, 3.0]),
];

/// Correction for the MacBook Pro's built-in speakers, layered under the
/// listener's own settings: spare the woofers the deep bass they cannot play,
/// add warmth above it, take out the boxy low mids and open up the top.
/// Tuned by reasoning about small laptop drivers, not measured.
pub const EQ_SPEAKERS: [f32; 10] = [-3.0, 2.0, 1.0, -1.5, 0.0, -1.0, 1.0, 1.5, 1.5, 1.0];
/// Headroom for the speaker correction's boosts, in dB.
const EQ_SPEAKERS_PREAMP: f32 = -2.5;

/// What the equalizer is set to. Gains and preamp are in dB.
#[derive(Clone, Copy, PartialEq)]
pub struct EqSettings {
    pub on: bool,
    pub preamp: f32,
    pub gains: [f32; 10],
    /// Add the built-in speaker correction (set while those speakers play).
    pub speakers: bool,
}

impl Default for EqSettings {
    fn default() -> Self {
        Self { on: false, preamp: 0.0, gains: [0.0; 10], speakers: false }
    }
}

/// The equalizer as it runs in the output callback: one peaking filter per
/// band that is not flat, applied to the samples on their way to the speakers,
/// so a change is heard at once instead of after the decoded-ahead buffer.
struct Filters {
    rate: f32,
    on: bool,
    pre: f32,
    /// b0, b1, b2, a1, a2 of each active band.
    coef: Vec<[f32; 5]>,
    /// Filter memory of each active band, per channel.
    z: Vec<[[f32; 2]; 2]>,
}

impl Filters {
    fn new(rate: f32) -> Self {
        Self { rate, on: false, pre: 1.0, coef: Vec::new(), z: Vec::new() }
    }

    fn set(&mut self, eq: EqSettings) {
        self.on = eq.on || eq.speakers;
        // The listener's curve and the speaker correction add up, band by band.
        let mut gains = if eq.on { eq.gains } else { [0.0; 10] };
        let mut preamp = if eq.on { eq.preamp } else { 0.0 };
        if eq.speakers {
            for (g, s) in gains.iter_mut().zip(EQ_SPEAKERS) {
                *g += s;
            }
            preamp += EQ_SPEAKERS_PREAMP;
        }
        self.pre = 10f32.powf(preamp / 20.0);
        self.coef.clear();
        for (&hz, &db) in EQ_BANDS.iter().zip(&gains) {
            // A band at or past the top of what the device plays has nothing to filter.
            if db == 0.0 || hz >= self.rate * 0.45 {
                continue;
            }
            let a = 10f32.powf(db / 40.0);
            let w = std::f32::consts::TAU * hz / self.rate;
            let alpha = w.sin() / (2.0 * 1.2);
            let a0 = 1.0 + alpha / a;
            self.coef.push([
                (1.0 + alpha * a) / a0,
                -2.0 * w.cos() / a0,
                (1.0 - alpha * a) / a0,
                -2.0 * w.cos() / a0,
                (1.0 - alpha / a) / a0,
            ]);
        }
        if self.z.len() != self.coef.len() {
            self.z = vec![[[0.0; 2]; 2]; self.coef.len()];
        }
    }

    fn run(&mut self, l: f32, r: f32) -> (f32, f32) {
        if !self.on {
            return (l, r);
        }
        let mut x = [l * self.pre, r * self.pre];
        for (c, z) in self.coef.iter().zip(&mut self.z) {
            for (x, z) in x.iter_mut().zip(z.iter_mut()) {
                let y = c[0] * *x + z[0];
                z[0] = c[1] * *x - c[3] * y + z[1];
                z[1] = c[2] * *x - c[4] * y;
                *x = y;
            }
        }
        (x[0].clamp(-1.0, 1.0), x[1].clamp(-1.0, 1.0))
    }
}

struct Shared {
    /// Interleaved stereo samples waiting to be played.
    buf: Mutex<VecDeque<f32>>,
    paused: AtomicBool,
    volume: AtomicU32,
    played: AtomicU64,
    /// Bumped on every play/stop; stale decoder threads see it and exit.
    gen: AtomicU64,
    eof: AtomicBool,
    started: AtomicBool,
    /// Running yt-dlp / ffmpeg processes for the current track.
    children: Mutex<Vec<Child>>,
    eq: Mutex<EqSettings>,
    /// Bumped when `eq` changes; the output callback then rebuilds its filters.
    eq_rev: AtomicU64,
    /// Level out loud and quiet recordings; takes effect from the next track or seek.
    normalize: AtomicBool,
    /// Loudest left and right sample played since the last `take_peaks`, as f32 bits:
    /// after the equalizer, before the volume. Bits of non-negative floats order like
    /// the floats, so `fetch_max` on them keeps the larger value.
    peak_l: AtomicU32,
    peak_r: AtomicU32,
}

pub struct Player {
    shared: Arc<Shared>,
    stream: cpal::Stream,
    rate: u32,
    /// Name of the output device the stream was opened on.
    device: String,
    /// False while the output stream is paused to let the audio device idle.
    active: bool,
    tx: Sender<Event>,
    base: f64,
}

fn default_device() -> Option<(cpal::Device, String)> {
    let device = cpal::default_host().default_output_device()?;
    let name = device.name().unwrap_or_default();
    Some((device, name))
}

/// Open a running output stream on the current default device.
fn open(shared: &Arc<Shared>) -> Result<(cpal::Stream, u32, String), String> {
    let (device, name) = default_device().ok_or("no audio output device")?;
    let config = device
        .default_output_config()
        .map_err(|e| format!("audio config: {e}"))?;
    if config.sample_format() != cpal::SampleFormat::F32 {
        return Err(format!(
            "unsupported output sample format {:?}",
            config.sample_format()
        ));
    }
    let rate = config.sample_rate().0;
    let channels = config.channels() as usize;

    let s = shared.clone();
    let mut filters = Filters::new(rate as f32);
    let mut eq_seen = u64::MAX;
    let stream = device
        .build_output_stream(
            &config.into(),
            move |data: &mut [f32], _| {
                if s.paused.load(Relaxed) {
                    data.fill(0.0);
                    return;
                }
                let v = s.volume.load(Relaxed) as f32 / 100.0;
                let gain = v * v;
                let eq_rev = s.eq_rev.load(Relaxed);
                if eq_rev != eq_seen {
                    eq_seen = eq_rev;
                    filters.set(*s.eq.lock().unwrap_or_else(|e| e.into_inner()));
                }
                let mut buf = s.buf.lock().unwrap_or_else(|e| e.into_inner());
                let mut frames = 0u64;
                let (mut peak_l, mut peak_r) = (0f32, 0f32);
                for frame in data.chunks_mut(channels) {
                    let (l, r) = match (buf.len() >= 2).then(|| (buf.pop_front(), buf.pop_front())) {
                        Some((Some(l), Some(r))) => {
                            frames += 1;
                            (l, r)
                        }
                        _ => (0.0, 0.0),
                    };
                    let (l, r) = filters.run(l, r);
                    peak_l = peak_l.max(l.abs());
                    peak_r = peak_r.max(r.abs());
                    if channels == 1 {
                        frame[0] = (l + r) * 0.5 * gain;
                    } else {
                        frame[0] = l * gain;
                        frame[1] = r * gain;
                        for x in &mut frame[2..] {
                            *x = 0.0;
                        }
                    }
                }
                s.played.fetch_add(frames, Relaxed);
                if peak_l.is_finite() && peak_r.is_finite() {
                    s.peak_l.fetch_max(peak_l.to_bits(), Relaxed);
                    s.peak_r.fetch_max(peak_r.to_bits(), Relaxed);
                }
            },
            |_| {},
            None,
        )
        .map_err(|e| format!("audio stream: {e}"))?;
    stream.play().map_err(|e| format!("audio start: {e}"))?;
    Ok((stream, rate, name))
}

impl Player {
    pub fn new(tx: Sender<Event>) -> Result<Self, String> {
        let shared = Arc::new(Shared {
            buf: Mutex::new(VecDeque::new()),
            paused: AtomicBool::new(false),
            volume: AtomicU32::new(70),
            played: AtomicU64::new(0),
            gen: AtomicU64::new(0),
            eof: AtomicBool::new(false),
            started: AtomicBool::new(false),
            children: Mutex::new(Vec::new()),
            eq: Mutex::new(EqSettings::default()),
            eq_rev: AtomicU64::new(0),
            normalize: AtomicBool::new(false),
            peak_l: AtomicU32::new(0),
            peak_r: AtomicU32::new(0),
        });

        let (stream, rate, device) = open(&shared)?;
        Ok(Self {
            shared,
            stream,
            rate,
            device,
            active: true,
            tx,
            base: 0.0,
        })
    }

    /// Run or pause the output stream. A paused stream lets the audio device
    /// (and the Mac) go idle while nothing is playing.
    pub fn set_active(&mut self, on: bool) {
        if on == self.active {
            return;
        }
        let done = if on { self.stream.play().is_ok() } else { self.stream.pause().is_ok() };
        if done {
            self.active = on;
        }
    }

    /// Follow the system default output (headphones plugged in, etc.).
    /// Only called between tracks, because the sample rate may change.
    fn follow_default_device(&mut self) {
        match default_device() {
            Some((_, name)) if name != self.device => {}
            _ => return,
        }
        if let Ok((stream, rate, device)) = open(&self.shared) {
            self.stream = stream;
            self.rate = rate;
            self.device = device;
            self.active = true;
        }
    }

    /// Stop whatever is decoding and reset counters. Returns the new generation.
    fn halt(&self) -> u64 {
        let gen = self.shared.gen.fetch_add(1, Relaxed) + 1;
        reap(&mut self.shared.children.lock().unwrap_or_else(|e| e.into_inner()), true);
        self.shared.buf.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.shared.eof.store(false, Relaxed);
        self.shared.started.store(false, Relaxed);
        self.shared.played.store(0, Relaxed);
        gen
    }

    pub fn play(&mut self, kind: &Kind, start: f64) -> u64 {
        let gen = self.halt();
        self.follow_default_device();
        self.base = start;
        self.shared.paused.store(false, Relaxed);
        let (shared, tx, rate, kind) = (self.shared.clone(), self.tx.clone(), self.rate, kind.clone());
        thread::spawn(move || {
            if let Err(e) = decode(&shared, gen, &kind, start, rate) {
                if shared.gen.load(Relaxed) == gen {
                    let _ = tx.send(Event::PlayerError(gen, e));
                }
            }
        });
        gen
    }

    pub fn stop(&mut self) {
        self.halt();
        self.base = 0.0;
    }

    /// Stop decoding but stay "paused" (used for live streams).
    pub fn stop_paused(&mut self) {
        self.stop();
        self.shared.paused.store(true, Relaxed);
    }

    pub fn toggle_pause(&self) {
        self.shared.paused.fetch_xor(true, Relaxed);
    }

    pub fn paused(&self) -> bool {
        self.shared.paused.load(Relaxed)
    }

    pub fn gen(&self) -> u64 {
        self.shared.gen.load(Relaxed)
    }

    /// True once audio has actually begun arriving for the current track.
    pub fn started(&self) -> bool {
        self.shared.started.load(Relaxed)
    }

    /// True when the decoder hit end of stream and everything was played.
    pub fn finished(&self) -> bool {
        self.shared.eof.load(Relaxed) && self.shared.buf.lock().unwrap_or_else(|e| e.into_inner()).len() < 2
    }

    pub fn position(&self) -> f64 {
        self.base + self.shared.played.load(Relaxed) as f64 / self.rate as f64
    }

    /// Loudest left and right sample since the last call (1.0 is full scale), and reset.
    pub fn take_peaks(&self) -> (f32, f32) {
        let l = f32::from_bits(self.shared.peak_l.swap(0, Relaxed));
        let r = f32::from_bits(self.shared.peak_r.swap(0, Relaxed));
        (l, r)
    }

    pub fn volume(&self) -> u32 {
        self.shared.volume.load(Relaxed)
    }

    pub fn set_volume(&self, volume: i64) {
        self.shared.volume.store(volume.clamp(0, 100) as u32, Relaxed);
    }

    /// True while sound goes to a Mac's built-in speakers ("MacBook Pro Speakers").
    pub fn on_builtin_speakers(&self) -> bool {
        self.device.ends_with("Speakers") && ["MacBook", "iMac", "Mac mini", "Mac Studio"].iter().any(|m| self.device.contains(m))
    }

    pub fn set_normalize(&self, on: bool) {
        self.shared.normalize.store(on, Relaxed);
    }

    pub fn set_eq(&self, eq: EqSettings) {
        *self.shared.eq.lock().unwrap_or_else(|e| e.into_inner()) = eq;
        self.shared.eq_rev.fetch_add(1, Relaxed);
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.halt();
    }
}

fn reap(children: &mut Vec<Child>, kill: bool) {
    for mut child in children.drain(..) {
        if kill {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
}

/// Collect a child's stderr on a thread so the pipe never fills up.
fn drain_stderr(child: &mut Child) -> (Arc<Mutex<String>>, thread::JoinHandle<()>) {
    let mut stderr = child.stderr.take().unwrap();
    let text = Arc::new(Mutex::new(String::new()));
    let sink = text.clone();
    let handle = thread::spawn(move || {
        let mut all = String::new();
        let _ = stderr.read_to_string(&mut all);
        *sink.lock().unwrap_or_else(|e| e.into_inner()) = all;
    });
    (text, handle)
}

fn decode(shared: &Arc<Shared>, gen: u64, kind: &Kind, start: f64, rate: u32) -> Result<(), String> {
    let mut children = Vec::new();
    let mut drains = Vec::new();
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg.args(["-loglevel", "error"]);
    if start > 0.0 {
        ffmpeg.args(["-ss", &format!("{start:.2}")]);
    }
    match kind {
        Kind::Radio(url) => {
            ffmpeg
                .args(["-reconnect", "1", "-reconnect_streamed", "1", "-reconnect_delay_max", "5"])
                .args(["-i", url])
                .stdin(Stdio::null());
        }
        Kind::Local(path) => {
            ffmpeg.arg("-i").arg(path).stdin(Stdio::null());
        }
        Kind::YouTube(id) => {
            if let Some(path) = crate::cached_audio(id) {
                // Already saved: play the local file, no network needed.
                ffmpeg.arg("-i").arg(&path).stdin(Stdio::null());
            } else {
                // Save a copy for next time, then stream now.
                // YouTube rejects plain HTTP clients, so yt-dlp downloads and ffmpeg reads its pipe.
                crate::cache_download(id);
                let mut ytdlp = Command::new("yt-dlp")
                    .args(["-q", "--no-warnings", "--no-playlist", "-f", "bestaudio/best", "-o", "-"])
                    .arg(format!("https://www.youtube.com/watch?v={id}"))
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| format!("yt-dlp: {e}"))?;
                ffmpeg.args(["-i", "pipe:0"]).stdin(Stdio::from(ytdlp.stdout.take().unwrap()));
                drains.push(drain_stderr(&mut ytdlp));
                children.push(ytdlp);
            }
        }
    }
    if shared.normalize.load(Relaxed) {
        // One-pass EBU R128 leveling: every song lands near the same loudness.
        ffmpeg.args(["-af", "loudnorm=I=-16:TP=-1.5:LRA=11"]);
    }
    ffmpeg
        .args(["-vn", "-f", "f32le", "-ac", "2", "-ar", &rate.to_string(), "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match ffmpeg.spawn() {
        Ok(child) => child,
        Err(e) => {
            reap(&mut children, true);
            return Err(format!("ffmpeg: {e}"));
        }
    };
    let mut stdout = child.stdout.take().unwrap();
    drains.push(drain_stderr(&mut child));
    children.push(child);

    {
        let mut slot = shared.children.lock().unwrap_or_else(|e| e.into_inner());
        if shared.gen.load(Relaxed) != gen {
            reap(&mut children, true);
            return Ok(());
        }
        slot.append(&mut children);
    }

    let cap = rate as usize * 2 * 3; // keep about 3 s decoded ahead
    let mut chunk = [0u8; 16384];
    let mut pending: Vec<u8> = Vec::new();
    let mut total = 0usize;
    'read: loop {
        let n = match stdout.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        total += n;
        pending.extend_from_slice(&chunk[..n]);
        let whole = pending.len() / 4 * 4;
        loop {
            if shared.gen.load(Relaxed) != gen {
                break 'read;
            }
            if shared.buf.lock().unwrap_or_else(|e| e.into_inner()).len() < cap {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        {
            let mut buf = shared.buf.lock().unwrap_or_else(|e| e.into_inner());
            if shared.gen.load(Relaxed) != gen {
                break;
            }
            buf.extend(
                pending[..whole]
                    .chunks_exact(4)
                    .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
            );
            shared.started.store(true, Relaxed);
        }
        pending.drain(..whole);
    }

    {
        let mut slot = shared.children.lock().unwrap_or_else(|e| e.into_inner());
        if shared.gen.load(Relaxed) != gen {
            return Ok(());
        }
        reap(&mut slot, false);
    }
    if total == 0 {
        // The first process in the chain has the most useful error.
        for (text, handle) in drains {
            let _ = handle.join();
            let text = text.lock().unwrap_or_else(|e| e.into_inner());
            if !text.trim().is_empty() {
                return Err(last_line(&text, ""));
            }
        }
        return Err("stream produced no audio".into());
    }
    shared.eof.store(true, Relaxed);
    Ok(())
}

fn last_line(text: &str, fallback: &str) -> String {
    text.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(fallback)
        .trim()
        .trim_start_matches("Error opening input files: ")
        .trim_start_matches("ERROR: ")
        .to_string()
}

#[cfg(test)]
mod eq_tests {
    use super::*;

    /// Peak level of a sine at `hz` after the equalizer has settled.
    fn level(eq: EqSettings, hz: f32) -> f32 {
        let rate = 48000.0;
        let mut filters = Filters::new(rate);
        filters.set(eq);
        (0..48000)
            .map(|i| filters.run(0.1 * (std::f32::consts::TAU * hz * i as f32 / rate).sin(), 0.0).0)
            .skip(24000)
            .fold(0.0f32, |peak, x| peak.max(x.abs()))
    }

    #[test]
    fn band_boosts_its_own_frequency() {
        let mut eq = EqSettings { on: true, ..EqSettings::default() };
        assert!((level(eq, 1000.0) - 0.1).abs() < 1e-4, "flat passes through");
        eq.gains[4] = 12.0;
        let db = |x: f32| 20.0 * (x / 0.1).log10();
        assert!((db(level(eq, 1000.0)) - 12.0).abs() < 0.5, "1 kHz up 12 dB");
        assert!(db(level(eq, 60.0)).abs() < 1.0, "60 Hz left alone");
        eq.on = false;
        assert!((level(eq, 1000.0) - 0.1).abs() < 1e-4, "off passes through");
        // Speaker correction alone: 60 Hz is cut by about its 3 dB plus the 2.5 dB of headroom.
        eq.speakers = true;
        assert!((db(level(eq, 60.0)) + 5.5).abs() < 1.0, "speaker correction cuts deep bass");
    }
}
