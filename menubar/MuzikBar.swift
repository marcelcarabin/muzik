// Menu bar remote for muzik. Talks to the background player (`muzik daemon`)
// over ~/.muzik/sock; the protocol is described in src/daemon.rs.

import Carbon.HIToolbox
import Combine
import Darwin
import MediaPlayer
import SwiftUI
import UserNotifications

struct Track: Identifiable {
    let id = UUID()
    let title: String
    let artist: String
    let duration: Double?
    let kind: String
    /// YouTube video id, radio stream URL or path of a saved file.
    let ref: String

    init?(_ any: Any?) {
        guard let j = any as? [String: Any],
              let title = j["title"] as? String,
              let kind = j["kind"] as? String,
              let ref = j["id"] as? String
        else { return nil }
        self.title = title
        self.artist = j["artist"] as? String ?? ""
        self.duration = j["duration"] as? Double
        self.kind = kind
        self.ref = ref
    }

    var live: Bool { kind == "radio" }

    /// YouTube's thumbnail for a YouTube track, or for a saved file the music
    /// folder's index says came from YouTube; nothing for the others.
    var artURL: URL? {
        let id: String?
        switch kind {
        case "youtube": id = ref
        case "local": id = SavedIndex.youTubeID(forFile: ref)
        default: id = nil
        }
        return id.flatMap { URL(string: "https://i.ytimg.com/vi/\($0)/hqdefault.jpg") }
    }

    var json: [String: Any] {
        ["title": title, "artist": artist, "duration": duration ?? NSNull(), "kind": kind, "id": ref]
    }
}

/// The music folder's `.muzik.json` (YouTube id -> file name), read backwards
/// so a saved file can find the video it came from. Reread when it changes.
enum SavedIndex {
    private static var cache: [String: (stamp: Date, byFile: [String: String])] = [:]

    static func youTubeID(forFile path: String) -> String? {
        let url = URL(fileURLWithPath: path)
        let index = url.deletingLastPathComponent().appendingPathComponent(".muzik.json")
        let stamp = (try? FileManager.default.attributesOfItem(atPath: index.path)[.modificationDate] as? Date) ?? .distantPast
        if cache[index.path]?.stamp != stamp {
            var byFile: [String: String] = [:]
            if let data = try? Data(contentsOf: index),
               let map = try? JSONSerialization.jsonObject(with: data) as? [String: String] {
                for (id, file) in map.sorted(by: { $0.key < $1.key }) where byFile[file] == nil {
                    byFile[file] = id
                }
            }
            cache[index.path] = (stamp, byFile)
        }
        return cache[index.path]?.byFile[url.lastPathComponent]
    }
}

func clock(_ seconds: Double) -> String {
    let s = Int(max(seconds, 0))
    return s >= 3600
        ? String(format: "%d:%02d:%02d", s / 3600, s / 60 % 60, s % 60)
        : String(format: "%d:%02d", s / 60, s % 60)
}

/// Connection to the background player plus the state it reports.
/// Everything here runs on the main thread except the socket read loop.
/// Peak levels of the sound playing, for the cassette deck's meters. Its own object, so
/// thirty updates a second redraw only the meters and not the whole panel.
final class LevelMeter: ObservableObject {
    /// Shown level per channel, in dB below full scale (0 is full scale, -60 is silence).
    @Published private(set) var left = -60.0
    @Published private(set) var right = -60.0

    /// A new pair of peaks (1.0 is full scale): the bars jump up at once and fall back
    /// about 27 dB a second, like a real peak meter.
    func update(_ l: Double, _ r: Double) {
        func db(_ x: Double) -> Double { x > 0 ? max(20 * log10(x), -60) : -60 }
        left = max(db(l), left - 0.9)
        right = max(db(r), right - 0.9)
    }

    func reset() {
        left = -60
        right = -60
    }
}

final class Muzik: ObservableObject {
    /// Peak levels; sent by the player only while `wantLevels` is on.
    let meter = LevelMeter()
    private var levelsWanted = false
    @Published var connected = false
    @Published var now: Track?
    @Published var paused = false
    @Published var loading = false
    @Published var position = 0.0
    @Published var volume = 70.0
    @Published var queueLen = 0
    @Published var queuePos: Int?
    @Published var results: [Track] = [] { didSet { selected = nil } }
    @Published var favorites: [Track] = []
    /// The player's queue, listed under the Playlist source.
    var queue: [Track] = []
    /// What the player would put on after the current song, listed under Suggested.
    var suggested: [Track] = []
    @Published var showingFavorites = false { didSet { selected = nil } }
    /// Row picked with the arrow keys, in whichever list is showing.
    @Published var selected: Int?
    @Published var searching = false
    @Published var notice: String?
    @Published var source = "youtube"
    // View state lives here because `@State` needs Xcode's macro plugin,
    // which the Command Line Tools do not ship.
    @Published var query = "" {
        didSet {
            guard query != oldValue else { return }
            selected = nil
            if !pickingSuggestion { fetchSuggestions() }
        }
    }
    /// Completions for the query being typed, shown in place of the results.
    @Published var suggestions: [String] = []
    /// Suggestion picked with the arrow keys.
    @Published var suggestionSelected: Int?
    @Published var hovered: UUID?
    /// Bumped to move the keyboard into the search field ("/").
    @Published var focusSearch = 0
    /// Where a scroll over the player is heading, shown in place of the position
    /// until the player has caught up.
    @Published var scrub: Double?
    /// The pointer is over the now-playing block, where scrolling seeks.
    var overPlayer = false
    // The equalizer, as the player reports it. Gains and preamp are in dB.
    @Published var eqOn = false
    @Published var eqPreamp = 0.0
    @Published var eqGains = [Double](repeating: 0, count: 10)
    @Published var eqPreset: String?
    @Published var eqPresets: [String] = []
    @Published var showEQ = false
    @Published var showPresets = false
    // Playback modes and settings, as the player reports them.
    @Published var shuffle = false
    /// "off", "all" or "one".
    @Published var repeatMode = "off"
    @Published var normalize = true
    /// Largest the music folder may grow, in GB; 0 for no limit.
    @Published var capGB = 0.0
    /// Last.fm user scrobbled to, if an account is set up.
    @Published var lastfmUser: String?
    /// Speaker correction: wanted, and active now (sound is on the built-in speakers).
    @Published var speakerFix = true
    @Published var eqSpeakers = false
    /// Pick the equalizer preset from each song's genre, and the genre it went by.
    @Published var autoEQ = false
    @Published var eqGenre: String?
    /// Sleep timer: seconds left, -1 for "end of song", nil when off.
    @Published var sleep: Int?
    /// Lyrics of the song playing: timed lines, or plain text when there are none.
    @Published var lyricsSynced: [(time: Double, text: String)] = []
    @Published var lyricsPlain = ""
    @Published var lyricsLoading = false
    @Published var playlists: [(name: String, tracks: [Track])] = []
    @Published var showLyrics = UserDefaults.standard.bool(forKey: "showLyrics") {
        didSet { UserDefaults.standard.set(showLyrics, forKey: "showLyrics") }
    }
    /// Post a notification when the song changes.
    @Published var notify = UserDefaults.standard.bool(forKey: "notify") {
        didSet {
            UserDefaults.standard.set(notify, forKey: "notify")
            if notify { UNUserNotificationCenter.current().requestAuthorization(options: [.alert]) { _, _ in } }
        }
    }
    /// Set once the first state has arrived, so launching does not notify.
    private var sawState = false
    /// Look of the panel: "default" (plain macOS) or "retro". Kept across launches.
    @Published var skin = UserDefaults.standard.string(forKey: "skin") ?? "retro" {
        didSet { UserDefaults.standard.set(skin, forKey: "skin") }
    }
    static let skins = [("default", "Default"), ("retro", "Retro"), ("cassette", "Cassette")]
    private var eqTouched = Date.distantPast
    private var scrubID = 0

    private var fd: Int32 = -1
    private var searchID = 0
    private var suggestID = 0
    private var suggestWork: DispatchWorkItem?
    private var pickingSuggestion = false
    /// No cookies or cache: suggestion requests carry nothing but the query.
    private let suggestSession = URLSession(configuration: .ephemeral)
    private var lastLaunch = Date.distantPast
    private var volumeTouched = Date.distantPast
    private var noticeID = 0
    private var quitting = false

    static let socketPath = NSHomeDirectory() + "/.muzik/sock"

    /// The muzik command line binary, which is also the background player.
    static let binary: String? = [
        NSHomeDirectory() + "/.cargo/bin/muzik",
        "/opt/homebrew/bin/muzik",
        "/usr/local/bin/muzik",
        NSHomeDirectory() + "/.local/bin/muzik",
    ].first { FileManager.default.isExecutableFile(atPath: $0) }

    init() {
        connect()
    }

    var menuTitle: String {
        guard let now else { return "♪" }
        // Kept short: a wide item gets pushed off a notched menu bar.
        let title = now.title.count > 35 ? String(now.title.prefix(34)) + "…" : now.title
        return (paused ? "❙❙ " : "♪ ") + title
    }

    // MARK: Connection

    private func connect() {
        guard fd < 0, !quitting else { return }
        if let socket = Muzik.openSocket() {
            fd = socket
            connected = true
            readLoop(socket)
            if levelsWanted { send(["cmd": "levels", "on": true]) }
            return
        }
        if Date().timeIntervalSince(lastLaunch) > 5 {
            lastLaunch = Date()
            launchDaemon()
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { [weak self] in self?.connect() }
    }

    private static func openSocket() -> Int32? {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return nil }
        var on: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let path = Array(socketPath.utf8)
        guard path.count < MemoryLayout.size(ofValue: addr.sun_path) else {
            close(fd)
            return nil
        }
        withUnsafeMutableBytes(of: &addr.sun_path) { $0.copyBytes(from: path) }
        let ok = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard ok == 0 else {
            close(fd)
            return nil
        }
        return fd
    }

    private func launchDaemon() {
        guard let binary = Muzik.binary else {
            say("muzik is not installed (looked in ~/.cargo/bin)")
            return
        }
        let daemon = Process()
        daemon.executableURL = URL(fileURLWithPath: binary)
        daemon.arguments = ["daemon"]
        daemon.standardInput = FileHandle.nullDevice
        daemon.standardOutput = FileHandle.nullDevice
        daemon.standardError = FileHandle.nullDevice
        try? daemon.run()
    }

    private func readLoop(_ socket: Int32) {
        Thread.detachNewThread { [weak self] in
            var pending = Data()
            var chunk = [UInt8](repeating: 0, count: 65536)
            while true {
                let n = read(socket, &chunk, chunk.count)
                if n <= 0 { break }
                pending.append(chunk, count: n)
                while let newline = pending.firstIndex(of: 0x0A) {
                    let line = pending.subdata(in: pending.startIndex..<newline)
                    pending.removeSubrange(pending.startIndex...newline)
                    guard let message = try? JSONSerialization.jsonObject(with: line) as? [String: Any] else { continue }
                    DispatchQueue.main.async { self?.handle(message) }
                }
            }
            DispatchQueue.main.async { self?.lost(socket) }
        }
    }

    private func lost(_ socket: Int32) {
        guard socket == fd else { return }
        close(fd)
        fd = -1
        connected = false
        now = nil
        searching = false
        DispatchQueue.main.asyncAfter(deadline: .now() + 1) { [weak self] in self?.connect() }
    }

    private func send(_ message: [String: Any]) {
        guard fd >= 0, var data = try? JSONSerialization.data(withJSONObject: message) else { return }
        data.append(0x0A)
        data.withUnsafeBytes { _ = write(fd, $0.baseAddress, $0.count) }
    }

    private func handle(_ m: [String: Any]) {
        switch m["type"] as? String {
        case "levels":
            meter.update(m["l"] as? Double ?? 0, m["r"] as? Double ?? 0)
        case "state":
            let track = Track(m["now"])
            if track?.ref != now?.ref || track?.title != now?.title {
                if notify, sawState, let track, track.ref != now?.ref { announce(track) }
                now = track
                // A pending scroll target belongs to the old track.
                scrubID += 1
                if scrub != nil { scrub = nil }
            }
            let isPaused = m["paused"] as? Bool ?? false
            if isPaused != paused { paused = isPaused }
            let isLoading = m["loading"] as? Bool ?? false
            if isLoading != loading { loading = isLoading }
            let p = m["position"] as? Double ?? 0
            if abs(p - position) >= 0.2 || (p == 0 && position != 0) { position = p }
            // Do not fight the slider while the user drags it.
            if Date().timeIntervalSince(volumeTouched) > 1, let v = m["volume"] as? Double, v != volume {
                volume = v
            }
            sawState = true
            let left = m["sleep"] as? Int
            if left != sleep { sleep = left }
            let len = m["queue_len"] as? Int ?? 0
            if len != queueLen { queueLen = len }
            let pos = m["queue_pos"] as? Int
            if pos != queuePos { queuePos = pos }
        case "queue":
            queue = (m["tracks"] as? [Any] ?? []).compactMap { Track($0) }
            if source == "queue" { results = queue }
        case "settings":
            shuffle = m["shuffle"] as? Bool ?? false
            repeatMode = m["repeat"] as? String ?? "off"
            normalize = m["normalize"] as? Bool ?? true
            capGB = m["cap_gb"] as? Double ?? 0
            lastfmUser = m["lastfm"] as? String
            speakerFix = m["speaker_fix"] as? Bool ?? true
            autoEQ = m["auto_eq"] as? Bool ?? false
        case "lyrics":
            lyricsLoading = m["loading"] as? Bool ?? false
            lyricsPlain = m["plain"] as? String ?? ""
            lyricsSynced = (m["synced"] as? [[Any]] ?? []).compactMap { line in
                guard line.count == 2, let t = line[0] as? Double, let text = line[1] as? String else { return nil }
                return (t, text)
            }
        case "playlists":
            playlists = (m["lists"] as? [[String: Any]] ?? []).compactMap { list in
                guard let name = list["name"] as? String else { return nil }
                return (name, (list["tracks"] as? [Any] ?? []).compactMap { Track($0) })
            }
        case "eq":
            eqOn = m["on"] as? Bool ?? false
            eqSpeakers = m["speakers"] as? Bool ?? false
            eqGenre = m["genre"] as? String
            eqPreset = m["preset"] as? String
            eqPresets = m["presets"] as? [String] ?? []
            // Do not fight a slider while the user drags it.
            guard Date().timeIntervalSince(eqTouched) > 1 else { break }
            eqPreamp = m["preamp"] as? Double ?? 0
            if let gains = m["gains"] as? [Double], gains.count == eqGains.count { eqGains = gains }
        case "suggested":
            suggested = (m["tracks"] as? [Any] ?? []).compactMap { Track($0) }
            if source == "suggested" { results = suggested }
        case "favorites":
            favorites = (m["tracks"] as? [Any] ?? []).compactMap { Track($0) }
        case "results":
            guard m["id"] as? Int == searchID else { return }
            searching = false
            if let error = m["error"] as? String {
                say("Search failed: \(error)")
            } else {
                results = (m["tracks"] as? [Any] ?? []).compactMap { Track($0) }
                if source == "local" { measureFolder() }
                if results.isEmpty { say("No results") }
            }
        case "notice":
            if let text = m["text"] as? String { say(text) }
        case "finished":
            // A song ended: the search is done with, unless a new one is under way.
            guard source == "youtube", !searching, suggestions.isEmpty else { return }
            if !query.isEmpty { query = "" }
            if !results.isEmpty { results = [] }
        default:
            break
        }
    }

    private func say(_ text: String) {
        notice = text
        noticeID += 1
        let id = noticeID
        DispatchQueue.main.asyncAfter(deadline: .now() + 6) { [weak self] in
            if self?.noticeID == id { self?.notice = nil }
        }
    }

    // MARK: Commands

    /// Jump within the current song, in seconds.

    func seek(by delta: Double) {
        send(["cmd": "seek", "delta": delta])
    }

    /// Clicking or dragging on the progress bar: the target follows the pointer
    /// and the player seeks once, when the button comes up.
    func drag(to fraction: Double, done: Bool) {
        guard let now, !now.live, let duration = now.duration, duration > 1 else { return }
        let target = min(max(fraction * duration, 0), duration - 1)
        scrub = target
        scrubID += 1
        guard done else { return }
        let id = scrubID
        send(["cmd": "seek_to", "position": target])
        // Hold the target on screen until the player reports from there.
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.0) { [weak self] in
            guard let self, self.scrubID == id else { return }
            self.scrub = nil
        }
    }

    /// Position to show: the scroll target while one is pending.
    var shownPosition: Double { scrub ?? position }

    /// Scrolling moves a target and seeks once the scroll pauses: every seek
    /// restarts the stream, so one per wheel event would stutter.
    func scrub(by seconds: Double) {
        guard let now, !now.live, let duration = now.duration, duration > 1 else { return }
        let target = min(max((scrub ?? position) + seconds, 0), duration - 1)
        scrub = target
        scrubID += 1
        let id = scrubID
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.2) { [weak self] in
            guard let self, self.scrubID == id else { return }
            self.send(["cmd": "seek_to", "position": target])
            // Hold the target on screen until the player reports from there.
            DispatchQueue.main.asyncAfter(deadline: .now() + 1.0) { [weak self] in
                guard let self, self.scrubID == id else { return }
                self.scrub = nil
            }
        }
    }

    /// Ask the player for peak levels, while the meters are on screen.
    func wantLevels(_ on: Bool) {
        guard on != levelsWanted else { return }
        levelsWanted = on
        send(["cmd": "levels", "on": on])
        if !on { meter.reset() }
    }

    func command(_ name: String) {
        send(["cmd": name])
    }

    func setVolume(_ value: Double) {
        volume = value
        volumeTouched = Date()
        send(["cmd": "set_volume", "value": value.rounded()])
    }

    // MARK: Modes, sleep timer, playlists

    func setShuffle(_ on: Bool) { send(["cmd": "settings", "shuffle": on]) }

    /// Off, then all, then one, then off again.
    func cycleRepeat() {
        let next = ["off": "all", "all": "one"][repeatMode] ?? "off"
        repeatMode = next
        send(["cmd": "settings", "repeat": next])
    }

    func setRepeat(_ mode: String) { send(["cmd": "settings", "repeat": mode]) }
    func setAutoEQ(_ on: Bool) { send(["cmd": "settings", "auto_eq": on]) }

    /// What the equalizer is doing, for its heading: preset, why, speaker tuning.
    var eqStatus: String {
        var text = eqOn ? (eqPreset ?? "Custom") : "Off"
        if autoEQ, let eqGenre { text += " (auto: \(eqGenre))" } else if autoEQ { text += " (auto)" }
        if eqSpeakers { text += " + speakers" }
        return text
    }

    func setSpeakerFix(_ on: Bool) { send(["cmd": "settings", "speaker_fix": on]) }
    func setNormalize(_ on: Bool) { send(["cmd": "settings", "normalize": on]) }
    func setCap(_ gb: Double) { send(["cmd": "settings", "cap_gb": gb]) }

    /// Minutes until the music pauses; 0 turns the timer off, -1 stops at the end of the song.
    func sleep(minutes: Double) { send(["cmd": "sleep", "minutes": minutes]) }

    var sleepLabel: String? {
        guard let sleep else { return nil }
        return sleep < 0 ? "Sleep: end of song" : "Sleep: \((sleep + 59) / 60) min"
    }

    func seek(to seconds: Double) { send(["cmd": "seek_to", "position": seconds]) }

    func moveQueue(from: Int, to: Int) {
        guard from != to, queue.indices.contains(from), queue.indices.contains(to) else { return }
        // Move it here at once; the player's queue message confirms it.
        queue.insert(queue.remove(at: from), at: to)
        if source == "queue" { results = queue }
        send(["cmd": "move", "from": from, "to": to])
    }

    func savePlaylist(_ name: String) { send(["cmd": "playlist_save", "name": name]) }
    func addToPlaylist(_ name: String, _ track: Track) { send(["cmd": "playlist_add", "name": name, "track": track.json]) }
    func deletePlaylist(_ name: String) { send(["cmd": "playlist_delete", "name": name]) }
    func playPlaylist(_ name: String) { send(["cmd": "playlist_play", "name": name]) }

    /// Ask for a playlist name. Nil when cancelled.
    func askName(_ title: String, initial: String = "") -> String? {
        let alert = NSAlert()
        alert.messageText = title
        alert.addButton(withTitle: "Save")
        alert.addButton(withTitle: "Cancel")
        let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 220, height: 24))
        field.stringValue = initial
        alert.accessoryView = field
        alert.window.initialFirstResponder = field
        NSApp.activate(ignoringOtherApps: true)
        guard alert.runModal() == .alertFirstButtonReturn else { return nil }
        let name = field.stringValue.trimmingCharacters(in: .whitespaces)
        return name.isEmpty ? nil : name
    }

    /// The lyrics line playing now, by index.
    var lyricsLine: Int? { lyricsSynced.lastIndex { $0.time <= shownPosition } }

    private func announce(_ track: Track) {
        let content = UNMutableNotificationContent()
        content.title = track.title
        content.body = track.artist
        UNUserNotificationCenter.current().add(
            UNNotificationRequest(identifier: "muzik.song", content: content, trigger: nil))
    }

    func setEQ(on: Bool) {
        eqOn = on
        send(["cmd": "eq", "on": on])
    }

    func setPreamp(_ value: Double) {
        guard value != eqPreamp else { return }
        eqPreamp = value
        eqTouched = Date()
        send(["cmd": "eq", "preamp": value])
    }

    func setGain(_ band: Int, _ value: Double) {
        guard eqGains.indices.contains(band), eqGains[band] != value else { return }
        eqGains[band] = value
        eqPreset = nil
        if autoEQ { setAutoEQ(false) }
        eqTouched = Date()
        send(["cmd": "eq", "gains": eqGains])
    }

    func setPreset(_ name: String) {
        // Picking a preset by hand ends the automatic choice.
        if autoEQ { setAutoEQ(false) }
        eqTouched = .distantPast
        send(["cmd": "eq", "preset": name])
    }

    func clearSuggestions() {
        suggestWork?.cancel()
        suggestID += 1  // drops any answer still on its way
        suggestionSelected = nil
        if !suggestions.isEmpty { suggestions = [] }
    }

    /// Ask YouTube's suggest service to complete the query, once typing pauses.
    private func fetchSuggestions() {
        clearSuggestions()
        let text = query.trimmingCharacters(in: .whitespaces)
        guard source == "youtube", text.count >= 2 else { return }
        let id = suggestID
        let work = DispatchWorkItem { [weak self] in
            var parts = URLComponents(string: "https://suggestqueries.google.com/complete/search")!
            parts.queryItems = [
                URLQueryItem(name: "client", value: "firefox"),
                URLQueryItem(name: "ds", value: "yt"),
                URLQueryItem(name: "ie", value: "utf-8"),
                URLQueryItem(name: "oe", value: "utf-8"),
                URLQueryItem(name: "q", value: text),
            ]
            guard let self, let url = parts.url else { return }
            var request = URLRequest(url: url)
            request.timeoutInterval = 4
            self.suggestSession.dataTask(with: request) { data, _, _ in
                // The answer is ["query", ["completion", …], …].
                guard let data,
                      let answer = try? JSONSerialization.jsonObject(with: data) as? [Any],
                      answer.count > 1, let list = answer[1] as? [String]
                else { return }
                DispatchQueue.main.async {
                    guard id == self.suggestID else { return }
                    self.suggestions = Array(list.filter { $0 != text }.prefix(8))
                }
            }.resume()
        }
        suggestWork = work
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.15, execute: work)
    }

    /// Move the arrow-key selection through the suggestions. Up from the first
    /// one returns to the typed query.
    func moveSuggestion(_ delta: Int) {
        guard let current = suggestionSelected else {
            if delta > 0 { suggestionSelected = 0 }
            return
        }
        let next = current + delta
        suggestionSelected = next < 0 ? nil : min(next, suggestions.count - 1)
    }

    /// Search for a suggestion, putting it in the search field.
    func pickSuggestion(_ index: Int) {
        guard suggestions.indices.contains(index) else { return }
        let text = suggestions[index]
        pickingSuggestion = true
        query = text
        pickingSuggestion = false
        showingFavorites = false
        search(text)
    }

    func search(_ query: String) {
        clearSuggestions()
        let query = query.trimmingCharacters(in: .whitespaces)
        // The playlist is the player's queue: there is nothing to search.
        guard source != "queue", source != "suggested" else { return }
        // An empty search lists the most popular stations, or every saved song.
        guard connected, !query.isEmpty || source == "radio" || source == "local" else { return }
        searchID += 1
        searching = true
        send(["cmd": "search", "id": searchID, "source": source, "query": query])
    }

    /// Play a search result. A YouTube result plays alone; the player queues similar songs behind it.
    func play(_ index: Int) {
        guard results.indices.contains(index) else { return }
        let track = results[index]
        if source == "queue" {
            send(["cmd": "play_index", "index": index])
        } else if track.live {
            send(["cmd": "play_track", "track": track.json])
        } else if track.kind == "local" || source == "suggested" {
            // The saved songs and the suggestions play as one playlist, from the chosen song on.
            send(["cmd": "play_list", "tracks": results.map(\.json), "index": index])
        } else {
            send(["cmd": "play_list", "tracks": [track.json], "index": 0])
        }
    }

    /// Move the arrow-key selection. Returns false when there is nothing to move to,
    /// so the key press goes on to the text field.
    func moveSelection(_ delta: Int) -> Bool {
        let count = showingFavorites ? favorites.count : results.count
        guard count > 0 else { return false }
        guard let current = selected, current < count else {
            guard delta > 0 else { return false }
            selected = 0
            return true
        }
        let next = current + delta
        // Up from the first row hands the keyboard back to the search field.
        selected = next < 0 ? nil : min(next, count - 1)
        return true
    }

    /// Play the selected row. Returns false when no row is selected.
    func playSelection() -> Bool {
        guard let index = selected else { return false }
        if showingFavorites { playFavorite(index) } else { play(index) }
        return true
    }

    /// Bytes the saved songs take, and the disk they sit on (size, free).
    @Published var folderUsed: Int64 = 0
    @Published var diskTotal: Int64 = 0
    @Published var diskFree: Int64 = 0

    func measureFolder() {
        let dir = URL(fileURLWithPath: NSHomeDirectory()).appendingPathComponent("Downloads/music")
        DispatchQueue.global(qos: .utility).async {
            let files = (try? FileManager.default.contentsOfDirectory(
                at: dir, includingPropertiesForKeys: [.totalFileAllocatedSizeKey, .isRegularFileKey])) ?? []
            let used = files.reduce(Int64(0)) { sum, url in
                let v = try? url.resourceValues(forKeys: [.totalFileAllocatedSizeKey, .isRegularFileKey])
                return sum + (v?.isRegularFile == true ? Int64(v?.totalFileAllocatedSize ?? 0) : 0)
            }
            let disk = try? dir.resourceValues(forKeys: [.volumeTotalCapacityKey, .volumeAvailableCapacityForImportantUsageKey])
            DispatchQueue.main.async {
                self.folderUsed = used
                self.diskTotal = Int64(disk?.volumeTotalCapacity ?? 0)
                self.diskFree = disk?.volumeAvailableCapacityForImportantUsage ?? 0
            }
        }
    }

    /// Move a saved song to the Trash and forget which video it came from,
    /// so a later play downloads it again. Skips ahead when it is playing.
    func trashLocal(_ track: Track) {
        guard track.kind == "local" else { return }
        let url = URL(fileURLWithPath: track.ref)
        do {
            try FileManager.default.trashItem(at: url, resultingItemURL: nil)
        } catch {
            say("Could not delete: \(error.localizedDescription)")
            return
        }
        let index = url.deletingLastPathComponent().appendingPathComponent(".muzik.json")
        if let data = try? Data(contentsOf: index),
           var map = try? JSONSerialization.jsonObject(with: data) as? [String: String] {
            map = map.filter { $0.value != url.lastPathComponent }
            if let out = try? JSONSerialization.data(withJSONObject: map, options: [.prettyPrinted, .sortedKeys]) {
                try? out.write(to: index, options: .atomic)
            }
        }
        if now?.kind == "local", now?.ref == track.ref { send(["cmd": "next"]) }
        results.removeAll { $0.kind == "local" && $0.ref == track.ref }
        selected = nil
        say("Moved to Trash: \(track.title)")
        measureFolder()
    }

    func enqueue(_ track: Track) {
        send(["cmd": "enqueue", "track": track.json])
        say("Queued: \(track.title)")
    }

    func isFavorite(_ track: Track) -> Bool {
        favorites.contains { $0.kind == track.kind && $0.ref == track.ref }
    }

    /// Toggle a favorite. The background player saves the list to disk.
    func toggleFavorite(_ track: Track) {
        send(["cmd": "favorite", "track": track.json])
    }

    /// Play a favorite. YouTube favorites queue up together; a radio favorite plays alone.
    func playFavorite(_ index: Int) {
        guard favorites.indices.contains(index) else { return }
        let track = favorites[index]
        if track.live {
            send(["cmd": "play_track", "track": track.json])
        } else {
            let list = favorites.filter { !$0.live }
            let start = list.firstIndex { $0.ref == track.ref && $0.kind == track.kind } ?? 0
            send(["cmd": "play_list", "tracks": list.map(\.json), "index": start])
        }
    }

    func openTerminal() {
        guard let binary = Muzik.binary else { return }
        let open = Process()
        open.executableURL = URL(fileURLWithPath: "/usr/bin/open")
        open.arguments = ["-a", "Terminal", binary]
        try? open.run()
    }

    /// Show the folder where played YouTube tracks are saved (~/Downloads/music).
    func openMusicFolder() {
        let dir = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Downloads/music", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        NSWorkspace.shared.open(dir)
    }

    /// Stop the music, the background player and this app.
    func quit() {
        quitting = true
        command("shutdown")
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.2) { NSApp.terminate(nil) }
    }
}

/// The retro skin: gunmetal frame, black readouts, green text, beveled grey buttons.
enum Skin {
    static func rgb(_ r: Double, _ g: Double, _ b: Double) -> Color { Color(red: r / 255, green: g / 255, blue: b / 255) }
    static let frameTop = rgb(72, 72, 100)
    static let frameBottom = rgb(34, 34, 54)
    static let buttonTop = rgb(214, 218, 230)
    static let buttonBottom = rgb(132, 138, 166)
    static let ink = rgb(22, 22, 40)
    static let light = Color.white.opacity(0.8)
    static let shadow = Color.black.opacity(0.75)
    static let green = rgb(0, 232, 0)
    static let dim = rgb(0, 150, 0)
    static let selection = rgb(0, 0, 198)
    static let gold = rgb(206, 186, 110)
    static let title = rgb(216, 216, 232)
    static var frame: LinearGradient {
        LinearGradient(colors: [frameTop, frameBottom], startPoint: .top, endPoint: .bottom)
    }
    static var button: LinearGradient {
        LinearGradient(colors: [buttonTop, buttonBottom], startPoint: .top, endPoint: .bottom)
    }
}

/// A one-point bevel: lit from the top left, or sunken when pressed.
struct BevelEdge: View {
    var pressed = false

    var body: some View {
        GeometryReader { geo in
            let (w, h) = (geo.size.width, geo.size.height)
            Path { p in
                p.move(to: CGPoint(x: 0.5, y: h))
                p.addLine(to: CGPoint(x: 0.5, y: 0.5))
                p.addLine(to: CGPoint(x: w, y: 0.5))
            }
            .stroke(pressed ? Skin.shadow : Skin.light, lineWidth: 1)
            Path { p in
                p.move(to: CGPoint(x: w - 0.5, y: 0))
                p.addLine(to: CGPoint(x: w - 0.5, y: h - 0.5))
                p.addLine(to: CGPoint(x: 0, y: h - 0.5))
            }
            .stroke(pressed ? Skin.light : Skin.shadow, lineWidth: 1)
        }
        .allowsHitTesting(false)
    }
}

/// A raised grey button; `on` keeps it pushed in, as for the open tab.
struct SkinButton: ButtonStyle {
    var on = false

    func makeBody(configuration: Configuration) -> some View {
        let down = configuration.isPressed || on
        configuration.label
            .font(.system(size: 9, weight: .heavy))
            .lineLimit(1)
            .foregroundStyle(Skin.ink)
            .padding(.horizontal, 6)
            .padding(.vertical, 4)
            .background(Rectangle().fill(Skin.button).opacity(down ? 0.75 : 1))
            .overlay(BevelEdge(pressed: down))
            .contentShape(Rectangle())
    }
}

/// A black, sunken readout.
struct Readout: ViewModifier {
    func body(content: Content) -> some View {
        content.background(Color.black).overlay(BevelEdge(pressed: true))
    }
}

/// Section heading: a name between two pairs of gold lines.
struct TitleBar: View {
    let text: String

    var body: some View {
        HStack(spacing: 6) {
            lines
            Text(text).font(.system(size: 9, weight: .heavy)).kerning(1.5).foregroundStyle(Skin.title)
            lines
        }
        .frame(height: 10)
    }

    private var lines: some View {
        VStack(spacing: 2) {
            Rectangle().fill(Skin.gold).frame(height: 1.5)
            Rectangle().fill(Skin.gold).frame(height: 1.5)
        }
        .frame(maxWidth: .infinity)
    }
}

/// A groove with a beveled knob. Reports 0...1 while dragging and once more on release.
struct SkinSlider: View {
    let fraction: Double
    var fill: Color?
    let onDrag: (Double, Bool) -> Void

    var body: some View {
        GeometryReader { geo in
            let knob = 24.0
            let span = max(geo.size.width - knob, 1)
            let at = min(max(fraction, 0), 1) * span
            let value = { (x: Double) in min(max((x - knob / 2) / span, 0), 1) }
            ZStack(alignment: .leading) {
                Color.black.frame(height: 6).overlay(BevelEdge(pressed: true))
                if let fill {
                    fill.frame(width: at + knob / 2, height: 4).padding(.leading, 1)
                }
                Skin.button
                    .frame(width: knob, height: 11)
                    .overlay(BevelEdge())
                    .overlay(Text("|||").font(.system(size: 6, weight: .heavy)).foregroundStyle(Skin.ink))
                    .offset(x: at)
            }
            .frame(maxHeight: .infinity)
            .contentShape(Rectangle())
            .gesture(
                DragGesture(minimumDistance: 0)
                    .onChanged { onDrag(value($0.location.x), false) }
                    .onEnded { onDrag(value($0.location.x), true) }
            )
        }
        .frame(height: 14)
    }
}

/// An upright groove with a beveled knob, for one equalizer band: -12...12 dB, whole steps.
struct SkinVSlider: View {
    let value: Double
    let onDrag: (Double) -> Void

    var body: some View {
        GeometryReader { geo in
            let knob = 9.0
            let span = max(geo.size.height - knob, 1)
            let at = (1 - (min(max(value, -12), 12) + 12) / 24) * span
            ZStack(alignment: .top) {
                Color.black.frame(width: 7).overlay(BevelEdge(pressed: true))
                Skin.gold.frame(width: 2).padding(.vertical, 2)
                Rectangle().fill(Skin.button)
                    .frame(width: 15, height: knob)
                    .overlay(BevelEdge())
                    .offset(y: at)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
            .contentShape(Rectangle())
            .gesture(
                DragGesture(minimumDistance: 0).onChanged {
                    let down = min(max(($0.location.y - knob / 2) / span, 0), 1)
                    onDrag(((1 - down) * 24 - 12).rounded())
                }
            )
        }
    }
}

/// One line of a list: number, name, length.
struct RetroRow: View {
    @EnvironmentObject var muzik: Muzik
    let index: Int
    let track: Track
    let selected: Bool
    let onPlay: () -> Void

    /// "artist - title", unless the title already names the artist.
    private var name: String {
        track.artist.isEmpty || track.title.contains(" - ") ? track.title : "\(track.artist) - \(track.title)"
    }

    var body: some View {
        let playing = track.ref == muzik.now?.ref
        let hovered = muzik.hovered == track.id
        let favorite = muzik.isFavorite(track)
        let color = playing ? Color.white : Skin.green
        HStack(spacing: 6) {
            Text("\(index + 1). \(name)").lineLimit(1).foregroundStyle(color)
            Spacer(minLength: 4)
            if favorite || hovered {
                Button {
                    muzik.toggleFavorite(track)
                } label: {
                    Image(systemName: favorite ? "heart.fill" : "heart")
                }
                .buttonStyle(.borderless)
                .foregroundStyle(favorite ? Color.pink : Skin.dim)
                .help(favorite ? "Remove favorite" : "Add favorite")
            }
            if hovered, !track.live {
                Button {
                    muzik.enqueue(track)
                } label: {
                    Image(systemName: "plus")
                }
                .buttonStyle(.borderless)
                .foregroundStyle(Skin.dim)
                .help("Add to queue")
            }
            Text(track.live ? "LIVE" : track.duration.map(clock) ?? "")
                .monospacedDigit()
                .foregroundStyle(color)
        }
        .font(.system(size: 12))
        .padding(.horizontal, 6)
        .frame(height: 19)
        .background(selected ? Skin.selection : hovered ? Skin.selection.opacity(0.45) : Color.clear)
        .contentShape(Rectangle())
        .onHover { inside in
            if inside {
                muzik.hovered = track.id
            } else if muzik.hovered == track.id {
                muzik.hovered = nil
            }
        }
        .onTapGesture { onPlay() }
    }
}

/// The panel in the retro skin, or with `cassette`, the cassette skin: the same
/// panel with a tape deck and piano keys in place of the readouts and buttons.
struct RetroPanel: View {
    var cassette = false
    @EnvironmentObject var muzik: Muzik
    @FocusState private var searchFocused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 7) {
            TitleBar(text: "MUZIK")
            if cassette {
                CassetteDeck()
            } else {
                nowPlaying
            }
            controls
            if muzik.showEQ {
                TitleBar(text: "MUZIK EQUALIZER")
                equalizer
            }
            if muzik.showLyrics {
                TitleBar(text: "MUZIK LYRICS")
                LyricsView(retro: true)
            }
            TitleBar(text: "MUZIK LIBRARY")
            search
            if muzik.source == "local", !muzik.showingFavorites { LocalSpace() }
            listSection
            if let notice = muzik.notice {
                Text(notice).font(.system(size: 10)).foregroundStyle(.orange).lineLimit(2)
            }
            footer
        }
        .padding(8)
        .frame(width: 380)
        .background(cassette
            ? LinearGradient(colors: [Skin.rgb(48, 48, 51), Skin.rgb(26, 26, 28)], startPoint: .top, endPoint: .bottom)
            : Skin.frame)
    }

    private var subtitle: String {
        if !muzik.connected { return "Starting player…" }
        guard let now = muzik.now else { return "Search below to play something" }
        return muzik.loading ? "Loading…" : now.artist
    }

    /// The readout's play-state mark.
    private var stateMark: String {
        muzik.now == nil ? "stop.fill" : muzik.paused ? "pause.fill" : "play.fill"
    }

    private var nowPlaying: some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(alignment: .top, spacing: 6) {
                if muzik.now?.artURL != nil {
                    Artwork(track: muzik.now, size: 116).overlay(BevelEdge(pressed: true))
                }
                VStack(spacing: 2) {
                    HStack(alignment: .firstTextBaseline, spacing: 4) {
                        Image(systemName: stateMark).font(.system(size: 8)).foregroundStyle(Skin.green)
                        Spacer(minLength: 0)
                        Text(muzik.now == nil ? "-:--" : clock(muzik.shownPosition))
                            .font(.system(size: 22, weight: .bold, design: .monospaced))
                            .foregroundStyle(Skin.green)
                    }
                    Spacer(minLength: 0)
                }
                .padding(5)
                .frame(width: 124, height: 64)
                .modifier(Readout())
                VStack(alignment: .leading, spacing: 5) {
                    HStack(spacing: 4) {
                        Text(muzik.now.map { now in
                            let length = now.live ? "LIVE" : now.duration.map(clock) ?? "-:--"
                            return "\(now.title) (\(length))"
                        } ?? "Nothing playing")
                            .font(.system(size: 11))
                            .lineLimit(1)
                            .foregroundStyle(Skin.green)
                        Spacer(minLength: 0)
                        if let current = muzik.now {
                            Button { muzik.toggleFavorite(current) } label: {
                                Image(systemName: muzik.isFavorite(current) ? "heart.fill" : "heart")
                                    .font(.system(size: 10))
                            }
                            .buttonStyle(.borderless)
                            .foregroundStyle(muzik.isFavorite(current) ? Color.pink : Skin.dim)
                            .help(muzik.isFavorite(current) ? "Remove from favorites" : "Add to favorites")
                        }
                    }
                    .padding(.horizontal, 5)
                    .frame(height: 20)
                    .modifier(Readout())
                    Text(subtitle).font(.system(size: 10)).foregroundStyle(Skin.title).lineLimit(1)
                    HStack(spacing: 6) {
                        Text("VOL").font(.system(size: 8, weight: .heavy)).foregroundStyle(Skin.title)
                        SkinSlider(fraction: muzik.volume / 100, fill: Skin.rgb(226, 150, 40)) { value, _ in
                            muzik.setVolume(value * 100)
                        }
                    }
                }
            }
            if let now = muzik.now, !now.live {
                // Click or drag to seek: the player seeks once, on release.
                SkinSlider(fraction: muzik.shownPosition / max(now.duration ?? 0, 1)) { value, done in
                    muzik.drag(to: value, done: done)
                }
            }
        }
        // Scrolling here seeks: see the scroll monitor in AppDelegate.
        .contentShape(Rectangle())
        .onHover { muzik.overPlayer = $0 }
        .help("Click, drag or scroll to seek")
    }

    private var controls: some View {
        HStack(spacing: 3) {
            // The cassette deck has its own transport keys.
            if !cassette {
                transport("backward.end.fill", "Previous") { muzik.command("prev") }
                transport(muzik.paused || muzik.now == nil ? "play.fill" : "pause.fill", "Play / pause") {
                    muzik.command("toggle")
                }
                transport("stop.fill", "Stop") { muzik.command("stop") }
                transport("forward.end.fill", "Next") { muzik.command("next") }
            }
            Button("EQ") { muzik.showEQ.toggle() }
                .buttonStyle(SkinButton(on: muzik.showEQ))
                .padding(.leading, cassette ? 0 : 6)
                .help("Equalizer")
            Button("SHUF") { muzik.setShuffle(!muzik.shuffle) }
                .buttonStyle(SkinButton(on: muzik.shuffle))
                .help("Shuffle")
            Button(muzik.repeatMode == "one" ? "REP 1" : "REP") { muzik.cycleRepeat() }
                .buttonStyle(SkinButton(on: muzik.repeatMode != "off"))
                .help("Repeat: off, all, one song")
            Spacer()
            Text((muzik.sleepLabel.map { "ZZ " + $0.dropFirst(7) } ?? queueLine).uppercased())
                .font(.system(size: 9, weight: .heavy))
                .lineLimit(1)
                .foregroundStyle(Skin.title)
        }
        .disabled(!muzik.connected)
    }

    private var equalizer: some View {
        VStack(spacing: 5) {
            HStack(spacing: 3) {
                Button("ON") { muzik.setEQ(on: !muzik.eqOn) }
                    .buttonStyle(SkinButton(on: muzik.eqOn))
                Text(muzik.eqStatus.uppercased())
                    .lineLimit(1)
                    .font(.system(size: 9, weight: .heavy))
                    .foregroundStyle(muzik.eqOn ? Skin.green : Skin.title)
                    .padding(.leading, 6)
                Spacer()
                Button("PRESETS") { muzik.showPresets.toggle() }
                    .buttonStyle(SkinButton(on: muzik.showPresets))
            }
            if muzik.showPresets {
                LazyVGrid(columns: Array(repeating: GridItem(.flexible(), spacing: 3), count: 4), spacing: 3) {
                    Button { muzik.setAutoEQ(true) } label: {
                        Text("AUTO").frame(maxWidth: .infinity)
                    }
                    .buttonStyle(SkinButton(on: muzik.autoEQ))
                    .help("Pick the preset from each song's genre")
                    ForEach(muzik.eqPresets, id: \.self) { name in
                        Button { muzik.setPreset(name) } label: {
                            Text(name.uppercased()).frame(maxWidth: .infinity)
                        }
                        .buttonStyle(SkinButton(on: !muzik.autoEQ && muzik.eqPreset == name))
                    }
                }
            }
            HStack(alignment: .top, spacing: 0) {
                band("PRE", muzik.eqPreamp) { muzik.setPreamp($0) }
                VStack {
                    Text("+12")
                    Spacer()
                    Text("0")
                    Spacer()
                    Text("-12")
                }
                .font(.system(size: 7, weight: .heavy))
                .foregroundStyle(Skin.title)
                .frame(width: 22, height: 62)
                ForEach(0..<10, id: \.self) { i in
                    band(["60", "170", "310", "600", "1K", "3K", "6K", "12K", "14K", "16K"][i], muzik.eqGains[i]) {
                        muzik.setGain(i, $0)
                    }
                }
            }
        }
    }

    private func band(_ label: String, _ value: Double, onDrag: @escaping (Double) -> Void) -> some View {
        VStack(spacing: 2) {
            SkinVSlider(value: value, onDrag: onDrag).frame(height: 62)
            Text(label).font(.system(size: 7, weight: .heavy)).foregroundStyle(Skin.title)
        }
        .frame(maxWidth: .infinity)
        .help("\(label): \(Int(value)) dB")
    }

    @ViewBuilder
    private func transport(_ symbol: String, _ help: String, action: @escaping () -> Void) -> some View {
        if cassette {
            // Play stays latched down while a song plays, like on a real deck.
            let names = ["backward.end.fill": "rew", "play.fill": "play", "pause.fill": "pause",
                         "stop.fill": "stop", "forward.end.fill": "ff"]
            Button(action: action) { Image(systemName: symbol) }
                .buttonStyle(PianoKey(latched: symbol == "pause.fill", name: names[symbol] ?? ""))
                .help(help)
        } else {
            Button(action: action) {
                Image(systemName: symbol).font(.system(size: 10)).frame(width: 22, height: 10)
            }
            .buttonStyle(SkinButton())
            .help(help)
        }
    }

    private var search: some View {
        VStack(spacing: 6) {
            HStack(spacing: 3) {
                ForEach([("Web", "youtube"), ("Radio", "radio"), ("Local", "local"),
                         ("Playlist", "queue"), ("Suggested", "suggested")], id: \.1) { name, tag in
                    Button { muzik.source = tag } label: {
                        Text(name.uppercased()).frame(maxWidth: .infinity)
                    }
                    .buttonStyle(SkinButton(on: muzik.source == tag))
                }
            }
            .onChange(of: muzik.source) {
                muzik.results = []
                muzik.clearSuggestions()
                muzik.query = ""
                muzik.showingFavorites = false
                switch muzik.source {
                case "radio", "local": muzik.search("")
                case "queue": muzik.results = muzik.queue
                case "suggested": muzik.results = muzik.suggested
                default: break
                }
            }
            HStack(spacing: 6) {
                Text("SEARCH:").font(.system(size: 9, weight: .heavy)).foregroundStyle(Skin.title)
                TextField(
                    ["radio": "Station name, or empty for popular", "local": "Filter saved songs",
                     "queue": "Queued songs", "suggested": "Up next after this song"][muzik.source] ?? "Song, artist, album",
                    text: $muzik.query
                )
                .disabled(muzik.source == "queue" || muzik.source == "suggested")
                .textFieldStyle(.plain)
                .font(.system(size: 12))
                .foregroundStyle(Skin.green)
                .padding(.horizontal, 5)
                .frame(height: 20)
                .modifier(Readout())
                .focused($searchFocused)
                .onChange(of: muzik.focusSearch) { searchFocused = true }
                .onSubmit {
                    muzik.showingFavorites = false
                    muzik.search(muzik.query)
                }
                if muzik.searching {
                    ProgressView().controlSize(.small)
                }
                Button {
                    muzik.clearSuggestions()
                    muzik.showingFavorites.toggle()
                } label: {
                    Image(systemName: muzik.showingFavorites ? "heart.fill" : "heart").font(.system(size: 10))
                }
                .buttonStyle(SkinButton(on: muzik.showingFavorites))
                .help("Show favorites")
            }
        }
    }

    private var suggestionList: some View {
        VStack(spacing: 0) {
            ForEach(Array(muzik.suggestions.enumerated()), id: \.offset) { index, text in
                HStack(spacing: 6) {
                    Image(systemName: "magnifyingglass").font(.system(size: 9)).foregroundStyle(Skin.dim)
                    Text(text).lineLimit(1).foregroundStyle(Skin.green)
                    Spacer(minLength: 0)
                }
                .font(.system(size: 12))
                .padding(.horizontal, 6)
                .frame(height: 19)
                .background(muzik.suggestionSelected == index ? Skin.selection : Color.clear)
                .contentShape(Rectangle())
                .onHover { inside in
                    if inside { muzik.suggestionSelected = index }
                }
                .onTapGesture { muzik.pickSuggestion(index) }
            }
        }
        .padding(.vertical, 3)
        .modifier(Readout())
    }

    private func emptyList(_ text: String) -> some View {
        Text(text)
            .font(.system(size: 11))
            .foregroundStyle(Skin.dim)
            .multilineTextAlignment(.center)
            .frame(maxWidth: .infinity)
            .frame(height: 260)
            .modifier(Readout())
    }

    @ViewBuilder private var listSection: some View {
        if !muzik.suggestions.isEmpty {
            suggestionList
        } else if muzik.showingFavorites {
            favoritesList
        } else if muzik.source == "queue" {
            PlaylistBar(retro: true).buttonStyle(SkinButton())
            if muzik.results.isEmpty { emptyList("Nothing queued.") } else { resultsList }
        } else if !muzik.results.isEmpty {
            resultsList
        } else if muzik.searching {
            emptyList("Searching…")
        } else {
            emptyList(
                ["queue": "Nothing queued.", "suggested": "No suggestions yet. Play a song.",
                 "local": "No saved songs.", "radio": "No stations."][muzik.source] ?? "Search for something to play.")
        }
    }

    private var resultsList: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(spacing: 0) {
                    ForEach(Array(muzik.results.enumerated()), id: \.element.id) { index, track in
                        RetroRow(index: index, track: track, selected: muzik.selected == index) { muzik.play(index) }
                            .modifier(RowExtras(track: track, index: index, inQueue: muzik.source == "queue"))
                    }
                }
                .padding(.vertical, 3)
            }
            .onChange(of: muzik.selected) {
                if let index = muzik.selected, muzik.results.indices.contains(index) {
                    proxy.scrollTo(muzik.results[index].id)
                }
            }
        }
        .frame(height: 260)
        .modifier(Readout())
    }

    @ViewBuilder private var favoritesList: some View {
        if muzik.favorites.isEmpty {
            emptyList("No favorites yet. Tap the heart on a track to save it.")
        } else {
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(spacing: 0) {
                        ForEach(Array(muzik.favorites.enumerated()), id: \.element.id) { index, track in
                            RetroRow(index: index, track: track, selected: muzik.selected == index) {
                                muzik.playFavorite(index)
                            }
                            .modifier(RowExtras(track: track, index: index, inQueue: false))
                        }
                    }
                    .padding(.vertical, 3)
                }
                .onChange(of: muzik.selected) {
                    if let index = muzik.selected, muzik.favorites.indices.contains(index) {
                        proxy.scrollTo(muzik.favorites[index].id)
                    }
                }
            }
            .frame(height: 260)
            .modifier(Readout())
        }
    }

    private var queueLine: String {
        guard muzik.queueLen > 0 else { return "Queue empty" }
        if let pos = muzik.queuePos { return "Queue: \(pos + 1) of \(muzik.queueLen)" }
        return "Queue: \(muzik.queueLen) tracks"
    }

    private var footer: some View {
        HStack(spacing: 3) {
            Button("MUSIC FOLDER") { muzik.openMusicFolder() }
                .help("Open ~/Downloads/music in Finder")
            Button("TERMINAL") { muzik.openTerminal() }
                .help("Open in Terminal")
            Spacer()
            Button("OPTIONS") { OptionsPopup.show(muzik) }
            Button("QUIT") { muzik.quit() }
                .help("Stop the music and quit muzik")
        }
        .buttonStyle(SkinButton())
    }
}

/// The skins to pick from. A Picker, because macOS menus show its choice with a
/// check mark; an icon in a menu button's label is not drawn.
struct SkinMenu: View {
    @EnvironmentObject var muzik: Muzik

    var body: some View {
        Picker("Skin", selection: $muzik.skin) {
            ForEach(Muzik.skins, id: \.0) { id, name in Text(name).tag(id) }
        }
        .pickerStyle(.inline)
    }
}

/// Everything that is not a button on the panel: skin, modes, sleep timer, settings.
/// On/off items are Toggles and choices are Pickers: in a macOS menu both show a
/// check mark next to what is on.
struct OptionsMenu: View {
    @EnvironmentObject var muzik: Muzik

    private func toggle(_ name: String, _ get: @escaping () -> Bool, _ set: @escaping (Bool) -> Void) -> some View {
        Toggle(name, isOn: Binding(get: get, set: set))
    }

    var body: some View {
        Menu("Skin") { SkinMenu() }
        Divider()
        toggle("Shuffle", { muzik.shuffle }) { muzik.setShuffle($0) }
        Menu("Repeat: " + (["all": "All", "one": "One Song"][muzik.repeatMode] ?? "Off")) {
            Picker("Repeat", selection: Binding(get: { muzik.repeatMode }, set: { muzik.setRepeat($0) })) {
                Text("Off").tag("off")
                Text("All").tag("all")
                Text("One Song").tag("one")
            }
            .pickerStyle(.inline)
        }
        Menu(muzik.sleepLabel ?? "Sleep Timer: Off") {
            ForEach([15.0, 30, 45, 60, 90], id: \.self) { minutes in
                Button("\(Int(minutes)) minutes") { muzik.sleep(minutes: minutes) }
            }
            Button("End of Song") { muzik.sleep(minutes: -1) }
            if muzik.sleep != nil {
                Divider()
                Button("Turn Off") { muzik.sleep(minutes: 0) }
            }
        }
        Divider()
        toggle("Show Lyrics", { muzik.showLyrics }) { muzik.showLyrics = $0 }
        toggle("Even Out Volume", { muzik.normalize }) { muzik.setNormalize($0) }
        toggle("Tune for MacBook Speakers", { muzik.speakerFix }) { muzik.setSpeakerFix($0) }
        toggle("Set EQ Preset from Song Genre", { muzik.autoEQ }) { muzik.setAutoEQ($0) }
        toggle("Notify on Song Change", { muzik.notify }) { muzik.notify = $0 }
        Menu("Music Folder Limit: " + (muzik.capGB == 0 ? "None" : "\(Int(muzik.capGB)) GB")) {
            Picker("Limit", selection: Binding(get: { muzik.capGB }, set: { muzik.setCap($0) })) {
                ForEach([0.0, 2, 5, 10, 20, 50, 125], id: \.self) { gb in
                    Text(gb == 0 ? "No Limit" : "\(Int(gb)) GB").tag(gb)
                }
            }
            .pickerStyle(.inline)
        }
        Divider()
        if let user = muzik.lastfmUser {
            Text("Scrobbling to Last.fm as \(user)")
        } else {
            Text("Last.fm: run \"muzik lastfm-login\" in Terminal")
        }
    }
}

/// The Options menu as a plain AppKit menu, built when clicked. A SwiftUI Menu
/// is rebuilt every time the player publishes (position), and that
/// closes its submenus the moment they open.
enum OptionsPopup {
    private final class Item: NSMenuItem {
        var run: () -> Void = {}
        @objc func fire() { run() }
    }

    private static func item(_ title: String, on: Bool = false, _ run: @escaping () -> Void) -> NSMenuItem {
        let item = Item(title: title, action: #selector(Item.fire), keyEquivalent: "")
        item.target = item
        item.run = run
        item.state = on ? .on : .off
        return item
    }

    private static func submenu(_ title: String, _ items: [NSMenuItem]) -> NSMenuItem {
        let parent = NSMenuItem(title: title, action: nil, keyEquivalent: "")
        let menu = NSMenu(title: title)
        items.forEach(menu.addItem)
        parent.submenu = menu
        return parent
    }

    static func show(_ muzik: Muzik) {
        let menu = NSMenu()
        menu.autoenablesItems = false
        menu.addItem(submenu("Skin", Muzik.skins.map { id, name in
            item(name, on: muzik.skin == id) { muzik.skin = id }
        }))
        menu.addItem(.separator())
        menu.addItem(item("Shuffle", on: muzik.shuffle) { muzik.setShuffle(!muzik.shuffle) })
        let repeats = [("off", "Off"), ("all", "All"), ("one", "One Song")]
        menu.addItem(submenu("Repeat: " + (repeats.first { $0.0 == muzik.repeatMode }?.1 ?? "Off"),
            repeats.map { id, name in item(name, on: muzik.repeatMode == id) { muzik.setRepeat(id) } }))
        var sleeps = [15.0, 30, 45, 60, 90].map { minutes in
            item("\(Int(minutes)) minutes") { muzik.sleep(minutes: minutes) }
        }
        sleeps.append(item("End of Song") { muzik.sleep(minutes: -1) })
        if muzik.sleep != nil {
            sleeps.append(.separator())
            sleeps.append(item("Turn Off") { muzik.sleep(minutes: 0) })
        }
        menu.addItem(submenu(muzik.sleepLabel ?? "Sleep Timer: Off", sleeps))
        menu.addItem(.separator())
        menu.addItem(item("Show Lyrics", on: muzik.showLyrics) { muzik.showLyrics.toggle() })
        menu.addItem(item("Even Out Volume", on: muzik.normalize) { muzik.setNormalize(!muzik.normalize) })
        menu.addItem(item("Tune for MacBook Speakers", on: muzik.speakerFix) { muzik.setSpeakerFix(!muzik.speakerFix) })
        menu.addItem(item("Set EQ Preset from Song Genre", on: muzik.autoEQ) { muzik.setAutoEQ(!muzik.autoEQ) })
        menu.addItem(item("Notify on Song Change", on: muzik.notify) { muzik.notify.toggle() })
        menu.addItem(submenu("Music Folder Limit: " + (muzik.capGB == 0 ? "None" : "\(Int(muzik.capGB)) GB"),
            [0.0, 2, 5, 10, 20, 50, 125].map { gb in
                item(gb == 0 ? "No Limit" : "\(Int(gb)) GB", on: muzik.capGB == gb) { muzik.setCap(gb) }
            }))
        menu.addItem(.separator())
        let lastfm = NSMenuItem(title: muzik.lastfmUser.map { "Scrobbling to Last.fm as \($0)" }
            ?? "Last.fm: run \"muzik lastfm-login\" in Terminal", action: nil, keyEquivalent: "")
        lastfm.isEnabled = false
        menu.addItem(lastfm)
        menu.popUp(positioning: nil, at: NSEvent.mouseLocation, in: nil)
    }
}

/// Lyrics that follow the song. Synced lyrics light and center the line being
/// sung; plain lyrics have no timing, so they scroll at the song's pace instead.
struct LyricsView: View {
    @EnvironmentObject var muzik: Muzik
    let retro: Bool

    /// Plain lyrics, one entry per line.
    private var plainLines: [String] { muzik.lyricsPlain.components(separatedBy: "\n") }

    /// For plain lyrics: the line about where the song is, by its share of the length.
    private var paceLine: Int? {
        guard let duration = muzik.now?.duration, duration > 0, !plainLines.isEmpty else { return nil }
        let share = min(max(muzik.shownPosition / duration, 0), 1)
        return min(Int(share * Double(plainLines.count)), plainLines.count - 1)
    }

    var body: some View {
        let lit = retro ? Color.white : Color.primary
        let dim = retro ? Skin.green : Color.secondary
        Group {
            if muzik.now == nil {
                note("Nothing playing.")
            } else if !muzik.lyricsSynced.isEmpty {
                follow(line: muzik.lyricsLine, key: muzik.lyricsSynced.count) {
                    ForEach(Array(muzik.lyricsSynced.enumerated()), id: \.offset) { i, line in
                        Text(line.text.isEmpty ? "♪" : line.text)
                            .font(.system(size: 12, weight: i == muzik.lyricsLine ? .bold : .regular))
                            .foregroundStyle(i == muzik.lyricsLine ? lit : dim)
                            .multilineTextAlignment(.center)
                            .frame(maxWidth: .infinity)
                            .id(i)
                    }
                }
            } else if !muzik.lyricsPlain.isEmpty {
                follow(line: paceLine, key: plainLines.count) {
                    ForEach(Array(plainLines.enumerated()), id: \.offset) { i, line in
                        Text(line.isEmpty ? " " : line)
                            .font(.system(size: 11))
                            .foregroundStyle(dim)
                            .multilineTextAlignment(.center)
                            .frame(maxWidth: .infinity)
                            .id(i)
                    }
                }
            } else {
                note(muzik.lyricsLoading ? "Looking for lyrics…" : "No lyrics found for this song.")
            }
        }
        .frame(height: 110)
        .background(retro ? Color.black : Color.secondary.opacity(0.08))
        .overlay { if retro { BevelEdge(pressed: true) } }
    }

    /// A list kept scrolled so the given line sits in the middle: on opening,
    /// when new lyrics arrive (the key changes), and as the song moves on.
    private func follow<Rows: View>(line: Int?, key: Int, @ViewBuilder rows: () -> Rows) -> some View {
        let content = rows()
        return ScrollViewReader { proxy in
            ScrollView(showsIndicators: false) {
                VStack(spacing: 3) { content }
                    // Room above the first line and below the last, so both can reach the middle.
                    .padding(.vertical, 50)
            }
            .onAppear { center(proxy, line, animated: false) }
            .onChange(of: key) { center(proxy, line, animated: false) }
            .onChange(of: line) { center(proxy, line, animated: true) }
        }
    }

    private func center(_ proxy: ScrollViewProxy, _ line: Int?, animated: Bool) {
        guard let line else { return }
        // After layout, or the first scroll lands before the rows exist.
        DispatchQueue.main.async {
            if animated {
                withAnimation(.easeInOut(duration: 0.35)) { proxy.scrollTo(line, anchor: .center) }
            } else {
                proxy.scrollTo(line, anchor: .center)
            }
        }
    }

    private func note(_ text: String) -> some View {
        Text(text).font(.system(size: 11)).foregroundStyle(retro ? Skin.dim : Color.secondary)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}

/// Above the queue: save it as a playlist, or play a saved one.
struct PlaylistBar: View {
    @EnvironmentObject var muzik: Muzik
    let retro: Bool

    var body: some View {
        HStack(spacing: 6) {
            Button(retro ? "SAVE AS…" : "Save as Playlist…") {
                if let name = muzik.askName("Save the queue as a playlist named:") { muzik.savePlaylist(name) }
            }
            .disabled(muzik.queue.isEmpty)
            Menu {
                if muzik.playlists.isEmpty { Text("No saved playlists") }
                ForEach(muzik.playlists, id: \.name) { list in
                    Menu("\(list.name) (\(list.tracks.count))") {
                        Button("Play") { muzik.playPlaylist(list.name) }
                        Button("Delete") { muzik.deletePlaylist(list.name) }
                    }
                }
            } label: {
                Text(retro ? "PLAYLISTS" : "Playlists")
            }
            .menuStyle(.button)
            .menuIndicator(retro ? .hidden : .visible)
            .fixedSize()
            Spacer()
            Text(retro ? "DRAG TO REORDER" : "Drag to reorder")
                .font(.system(size: retro ? 8 : 10, weight: retro ? .heavy : .regular))
                .foregroundStyle(retro ? Skin.title : Color.secondary)
        }
        .controlSize(.small)
    }
}

/// Right-click a song to add it to a playlist; in the queue, drag it to move it.
struct RowExtras: ViewModifier {
    @EnvironmentObject var muzik: Muzik
    let track: Track
    let index: Int
    let inQueue: Bool

    func body(content: Content) -> some View {
        let menu = content.contextMenu {
            if !track.live {
                Menu("Add to Playlist") {
                    ForEach(muzik.playlists, id: \.name) { list in
                        Button(list.name) { muzik.addToPlaylist(list.name, track) }
                    }
                    if !muzik.playlists.isEmpty { Divider() }
                    Button("New Playlist…") {
                        if let name = muzik.askName("New playlist named:") { muzik.addToPlaylist(name, track) }
                    }
                }
                Button("Add to Queue") { muzik.enqueue(track) }
            }
            if track.kind == "local" {
                Divider()
                Button("Move to Trash", role: .destructive) { muzik.trashLocal(track) }
            }
        }
        if inQueue {
            menu
                .draggable(String(index))
                .dropDestination(for: String.self) { items, _ in
                    guard let from = items.first.flatMap({ Int($0) }) else { return false }
                    muzik.moveQueue(from: from, to: index)
                    return true
                }
        } else {
            menu
        }
    }
}

/// Space the music folder uses, against its limit or else the whole disk.
struct LocalSpace: View {
    @EnvironmentObject var muzik: Muzik

    private func size(_ bytes: Int64) -> String {
        ByteCountFormatter.string(fromByteCount: bytes, countStyle: .file)
    }

    private var text: String {
        let used = size(muzik.folderUsed)
        if muzik.capGB > 0 {
            return "\(used) / \(size(Int64(muzik.capGB * 1e9))) limit"
        }
        return "\(used) / \(size(muzik.diskTotal)) disk · \(size(muzik.diskFree)) free"
    }

    private var fraction: Double {
        let total = muzik.capGB > 0 ? muzik.capGB * 1e9 : Double(muzik.diskTotal)
        return total > 0 ? min(Double(muzik.folderUsed) / total, 1) : 0
    }

    var body: some View {
        let retro = muzik.skin != "default"
        HStack(spacing: 6) {
            Image(systemName: "internaldrive").font(.system(size: 9))
            ProgressView(value: fraction).progressViewStyle(.linear).frame(width: 60)
                .tint(retro ? Skin.green : .accentColor)
            Text(retro ? text.uppercased() : text)
                .font(.system(size: retro ? 8 : 10, weight: retro ? .heavy : .regular, design: retro ? .monospaced : .default))
            Spacer(minLength: 0)
        }
        .foregroundStyle(retro ? Skin.title : Color.secondary)
        .onAppear { muzik.measureFolder() }
    }
}

/// Cover art for the song playing, when it has some.
struct Artwork: View {
    let track: Track?
    let size: Double

    var body: some View {
        if let url = track?.artURL {
            AsyncImage(url: url) { image in
                // hqdefault letterboxes the 16:9 picture in 4:3: zoom past the black bars.
                image.resizable().scaledToFill().scaleEffect(4.0 / 3.0)
            } placeholder: {
                Color.black
            }
            .frame(width: size, height: size)
            .clipped()
        }
    }
}

/// The panel in whichever skin is picked.
struct Panel: View {
    @EnvironmentObject var muzik: Muzik

    var body: some View {
        switch muzik.skin {
        case "retro": RetroPanel()
        case "cassette": RetroPanel(cassette: true)
        default: DefaultPanel()
        }
    }
}

/// An upright track with a round knob, for one equalizer band in the default skin.
struct PlainVSlider: View {
    let value: Double
    let onDrag: (Double) -> Void

    var body: some View {
        GeometryReader { geo in
            let knob = 12.0
            let span = max(geo.size.height - knob, 1)
            let at = (1 - (min(max(value, -12), 12) + 12) / 24) * span
            // The fill runs from the 0 dB line to the knob.
            let (zero, center) = (span / 2 + knob / 2, at + knob / 2)
            ZStack(alignment: .top) {
                Capsule().fill(Color.secondary.opacity(0.25)).frame(width: 4)
                Capsule().fill(Color.accentColor)
                    .frame(width: 4, height: abs(center - zero))
                    .offset(y: min(center, zero))
                Circle().fill(Color.white).shadow(radius: 1)
                    .frame(width: knob, height: knob)
                    .offset(y: at)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
            .contentShape(Rectangle())
            .gesture(
                DragGesture(minimumDistance: 0).onChanged {
                    let down = min(max(($0.location.y - knob / 2) / span, 0), 1)
                    onDrag(((1 - down) * 24 - 12).rounded())
                }
            )
        }
    }
}

/// One line of a list in the default skin: title over artist, length, heart, add.
struct DefaultRow: View {
    @EnvironmentObject var muzik: Muzik
    let track: Track
    var selected = false
    let onPlay: () -> Void

    var body: some View {
        let playing = track.ref == muzik.now?.ref
        let hovered = muzik.hovered == track.id
        let favorite = muzik.isFavorite(track)
        HStack(spacing: 8) {
            VStack(alignment: .leading, spacing: 1) {
                Text(track.title)
                    .lineLimit(1)
                    .foregroundStyle(playing ? Color.accentColor : Color.primary)
                    .fontWeight(playing ? .semibold : .regular)
                if !track.artist.isEmpty {
                    Text(track.artist).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                }
            }
            Spacer(minLength: 4)
            Text(track.live ? "LIVE" : track.duration.map(clock) ?? "")
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
            Button {
                muzik.toggleFavorite(track)
            } label: {
                Image(systemName: favorite ? "heart.fill" : "heart")
            }
            .buttonStyle(.borderless)
            .foregroundStyle(favorite ? Color.pink : Color.secondary)
            .help(favorite ? "Remove favorite" : "Add favorite")
            if !track.live {
                Button {
                    muzik.enqueue(track)
                } label: {
                    Image(systemName: "plus")
                }
                .buttonStyle(.borderless)
                .help("Add to queue")
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 4)
        .background(
            selected ? Color.accentColor.opacity(0.3) : hovered ? Color.primary.opacity(0.08) : Color.clear,
            in: RoundedRectangle(cornerRadius: 5))
        .contentShape(Rectangle())
        .onHover { inside in
            if inside {
                muzik.hovered = track.id
            } else if muzik.hovered == track.id {
                muzik.hovered = nil
            }
        }
        .onTapGesture { onPlay() }
    }
}

/// The panel in the default skin: the plain macOS look.
struct DefaultPanel: View {
    @EnvironmentObject var muzik: Muzik
    @FocusState private var searchFocused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            nowPlaying
            controls
            if muzik.showEQ {
                equalizer
            }
            if muzik.showLyrics {
                LyricsView(retro: false)
            }
            Divider()
            search
            if muzik.source == "local", !muzik.showingFavorites { LocalSpace() }
            listSection
            if let notice = muzik.notice {
                Text(notice).font(.caption).foregroundStyle(.orange).lineLimit(2)
            }
            Divider()
            footer
        }
        .padding(12)
        .frame(width: 380)
        .background(Color(nsColor: .windowBackgroundColor))
    }

    private var subtitle: String {
        if !muzik.connected { return "Starting player…" }
        guard let now = muzik.now else { return "Search below to play something" }
        return muzik.loading ? "Loading…" : now.artist
    }

    private var nowPlaying: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 10) {
                if muzik.now?.artURL != nil {
                    Artwork(track: muzik.now, size: 96).clipShape(RoundedRectangle(cornerRadius: 6))
                }
                VStack(alignment: .leading, spacing: 2) {
                    titleRow
                    Text(subtitle).font(.subheadline).foregroundStyle(.secondary).lineLimit(1)
                }
            }
            seekBar
        }
        // Scrolling here seeks: see the scroll monitor in AppDelegate.
        .contentShape(Rectangle())
        .onHover { muzik.overPlayer = $0 }
        .help("Click, drag or scroll to seek")
    }

    private var titleRow: some View {
            HStack {
                Text(muzik.now?.title ?? "Nothing playing").font(.headline).lineLimit(1)
                if let current = muzik.now {
                    Button { muzik.toggleFavorite(current) } label: {
                        Image(systemName: muzik.isFavorite(current) ? "heart.fill" : "heart")
                    }
                    .buttonStyle(.borderless)
                    .foregroundStyle(muzik.isFavorite(current) ? Color.pink : Color.secondary)
                    .help(muzik.isFavorite(current) ? "Remove from favorites" : "Add to favorites")
                }
                Spacer(minLength: 0)
            }
    }

    @ViewBuilder private var seekBar: some View {
            if let now = muzik.now {
                if now.live {
                    Text("LIVE · \(clock(muzik.position))")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                } else {
                    let duration = now.duration ?? 0
                    // Click or drag to seek. A ProgressView takes no clicks.
                    GeometryReader { geo in
                        let fraction = min(max(muzik.shownPosition / max(duration, 1), 0), 1)
                        ZStack(alignment: .leading) {
                            Capsule().fill(Color.secondary.opacity(0.25))
                            Capsule().fill(Color.accentColor).frame(width: geo.size.width * fraction)
                        }
                        .frame(height: 6)
                        .frame(maxHeight: .infinity)
                        .contentShape(Rectangle())
                        .gesture(
                            DragGesture(minimumDistance: 0)
                                .onChanged { muzik.drag(to: $0.location.x / max(geo.size.width, 1), done: false) }
                                .onEnded { muzik.drag(to: $0.location.x / max(geo.size.width, 1), done: true) }
                        )
                    }
                    .frame(height: 14)
                    HStack {
                        Text(clock(muzik.shownPosition))
                        Spacer()
                        Text(duration > 0 ? clock(duration) : "-:--")
                    }
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
                }
            }
    }

    private var controls: some View {
        HStack(spacing: 12) {
            Button { muzik.command("prev") } label: { Image(systemName: "backward.fill") }
                .help("Previous")
            Button { muzik.command("toggle") } label: {
                Image(systemName: muzik.paused || muzik.now == nil ? "play.fill" : "pause.fill")
                    .frame(width: 18)
            }
            .help("Play / pause")
            Button { muzik.command("next") } label: { Image(systemName: "forward.fill") }
                .help("Next")
            Button { muzik.command("stop") } label: { Image(systemName: "stop.fill") }
                .help("Stop")
            Button { muzik.showEQ.toggle() } label: { Image(systemName: "slider.vertical.3") }
                .foregroundStyle(muzik.showEQ ? Color.accentColor : Color.primary)
                .help("Equalizer")
            Button { muzik.setShuffle(!muzik.shuffle) } label: { Image(systemName: "shuffle") }
                .foregroundStyle(muzik.shuffle ? Color.accentColor : Color.primary)
                .help("Shuffle")
            Button { muzik.cycleRepeat() } label: {
                Image(systemName: muzik.repeatMode == "one" ? "repeat.1" : "repeat")
            }
            .foregroundStyle(muzik.repeatMode != "off" ? Color.accentColor : Color.primary)
            .help("Repeat: off, all, one song")
            Spacer()
            Image(systemName: "speaker.wave.2.fill").foregroundStyle(.secondary).font(.caption)
            Slider(value: Binding(get: { muzik.volume }, set: { muzik.setVolume($0) }), in: 0...100)
                .frame(width: 80)
        }
        .buttonStyle(.borderless)
        .font(.title3)
        .disabled(!muzik.connected)
    }

    private var equalizer: some View {
        VStack(spacing: 6) {
            HStack {
                Toggle(isOn: Binding(get: { muzik.eqOn }, set: { muzik.setEQ(on: $0) })) {
                    Text("Equalizer: " + muzik.eqStatus).font(.caption).lineLimit(1)
                }
                .toggleStyle(.switch)
                .controlSize(.mini)
                Spacer()
                Menu(muzik.autoEQ ? "Auto" : muzik.eqOn ? (muzik.eqPreset ?? "Custom") : "Presets") {
                    Picker("Preset", selection: Binding(
                        get: { muzik.autoEQ ? "Auto" : muzik.eqPreset ?? "" },
                        set: { $0 == "Auto" ? muzik.setAutoEQ(true) : muzik.setPreset($0) }
                    )) {
                        Text("Auto (from song genre)").tag("Auto")
                        Divider()
                        ForEach(muzik.eqPresets, id: \.self) { name in Text(name).tag(name) }
                    }
                    .pickerStyle(.inline)
                }
                .controlSize(.small)
                .fixedSize()
            }
            HStack(alignment: .top, spacing: 0) {
                band("Pre", muzik.eqPreamp) { muzik.setPreamp($0) }
                ForEach(0..<10, id: \.self) { i in
                    band(["60", "170", "310", "600", "1K", "3K", "6K", "12K", "14K", "16K"][i], muzik.eqGains[i]) {
                        muzik.setGain(i, $0)
                    }
                }
            }
        }
    }

    private func band(_ label: String, _ value: Double, onDrag: @escaping (Double) -> Void) -> some View {
        VStack(spacing: 2) {
            PlainVSlider(value: value, onDrag: onDrag).frame(height: 62)
            Text(label).font(.system(size: 8)).foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity)
        .help("\(label): \(Int(value)) dB")
    }

    private var search: some View {
        VStack(spacing: 8) {
            // Not a segmented Picker: it sizes every segment to its widest label,
            // and five of them overflow the panel.
            HStack(spacing: 2) {
                ForEach([("Web", "youtube"), ("Radio", "radio"), ("Local", "local"),
                         ("Playlist", "queue"), ("Suggested", "suggested")], id: \.1) { name, tag in
                    Text(name)
                        .font(.callout)
                        .lineLimit(1)
                        .minimumScaleFactor(0.8)
                        .foregroundStyle(muzik.source == tag ? Color.white : Color.primary)
                        .frame(maxWidth: .infinity)
                        .padding(.vertical, 4)
                        .background(
                            RoundedRectangle(cornerRadius: 6)
                                .fill(muzik.source == tag ? Color.accentColor : Color.clear)
                        )
                        .contentShape(Rectangle())
                        .onTapGesture { muzik.source = tag }
                }
            }
            .padding(2)
            .background(RoundedRectangle(cornerRadius: 8).fill(Color.secondary.opacity(0.15)))
            .onChange(of: muzik.source) {
                muzik.results = []
                muzik.clearSuggestions()
                muzik.query = ""
                muzik.showingFavorites = false
                switch muzik.source {
                case "radio", "local": muzik.search("")
                case "queue": muzik.results = muzik.queue
                case "suggested": muzik.results = muzik.suggested
                default: break
                }
            }
            HStack {
                TextField(
                    ["radio": "Station name, or empty for popular", "local": "Filter saved songs",
                     "queue": "Queued songs", "suggested": "Up next after this song"][muzik.source] ?? "Song, artist, album",
                    text: $muzik.query
                )
                .disabled(muzik.source == "queue" || muzik.source == "suggested")
                .textFieldStyle(.roundedBorder)
                .focused($searchFocused)
                .onChange(of: muzik.focusSearch) { searchFocused = true }
                .onSubmit {
                    muzik.showingFavorites = false
                    muzik.search(muzik.query)
                }
                if muzik.searching {
                    ProgressView().controlSize(.small)
                }
                Button {
                    muzik.clearSuggestions()
                    muzik.showingFavorites.toggle()
                } label: {
                    Image(systemName: muzik.showingFavorites ? "heart.fill" : "heart")
                }
                .buttonStyle(.borderless)
                .foregroundStyle(muzik.showingFavorites ? Color.pink : Color.secondary)
                .help("Show favorites")
            }
        }
    }

    private var suggestionList: some View {
        VStack(spacing: 0) {
            ForEach(Array(muzik.suggestions.enumerated()), id: \.offset) { index, text in
                HStack(spacing: 6) {
                    Image(systemName: "magnifyingglass").font(.caption).foregroundStyle(.secondary)
                    Text(text).lineLimit(1)
                    Spacer(minLength: 0)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
                .background(
                    RoundedRectangle(cornerRadius: 5)
                        .fill(muzik.suggestionSelected == index ? Color.accentColor.opacity(0.25) : Color.clear)
                )
                .contentShape(Rectangle())
                .onHover { inside in
                    if inside { muzik.suggestionSelected = index }
                }
                .onTapGesture { muzik.pickSuggestion(index) }
            }
        }
    }

    @ViewBuilder private var listSection: some View {
        if !muzik.suggestions.isEmpty {
            suggestionList
        } else if muzik.showingFavorites {
            favoritesList
        } else if muzik.source == "queue" {
            PlaylistBar(retro: false)
            if muzik.results.isEmpty {
                Text("Nothing queued.").font(.caption).foregroundStyle(.secondary).frame(maxWidth: .infinity)
            } else {
                resultsList
            }
        } else if !muzik.results.isEmpty {
            resultsList
        } else if ["queue", "suggested"].contains(muzik.source) || (muzik.source == "local" && !muzik.searching) {
            Text(["queue": "Nothing queued.", "suggested": "No suggestions yet. Play a song."][muzik.source] ?? "No saved songs.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .frame(maxWidth: .infinity)
        }
    }

    private var resultsList: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(spacing: 0) {
                    ForEach(Array(muzik.results.enumerated()), id: \.element.id) { index, track in
                        DefaultRow(track: track, selected: muzik.selected == index) { muzik.play(index) }
                            .modifier(RowExtras(track: track, index: index, inQueue: muzik.source == "queue"))
                    }
                }
            }
            .onChange(of: muzik.selected) {
                if let index = muzik.selected, muzik.results.indices.contains(index) {
                    proxy.scrollTo(muzik.results[index].id)
                }
            }
        }
        .frame(height: 260)
    }

    @ViewBuilder private var favoritesList: some View {
        if muzik.favorites.isEmpty {
            Text("No favorites yet. Tap the heart on a track to save it.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
                .frame(maxWidth: .infinity)
                .frame(height: 260)
        } else {
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(spacing: 0) {
                        ForEach(Array(muzik.favorites.enumerated()), id: \.element.id) { index, track in
                            DefaultRow(track: track, selected: muzik.selected == index) { muzik.playFavorite(index) }
                                .modifier(RowExtras(track: track, index: index, inQueue: false))
                        }
                    }
                }
                .onChange(of: muzik.selected) {
                    if let index = muzik.selected, muzik.favorites.indices.contains(index) {
                        proxy.scrollTo(muzik.favorites[index].id)
                    }
                }
            }
            .frame(height: 260)
        }
    }

    private var queueLine: String {
        guard muzik.queueLen > 0 else { return "Queue empty" }
        if let pos = muzik.queuePos { return "Queue: \(pos + 1) of \(muzik.queueLen)" }
        return "Queue: \(muzik.queueLen) tracks"
    }

    private var footer: some View {
        HStack {
            Text(muzik.sleepLabel ?? queueLine).font(.caption).foregroundStyle(.secondary).lineLimit(1)
            Spacer()
            Button("Music Folder") { muzik.openMusicFolder() }
                .help("Open ~/Downloads/music in Finder")
            Button("Terminal") { muzik.openTerminal() }
                .help("Open in Terminal")
            Button("Options") { OptionsPopup.show(muzik) }
                .fixedSize()
            Button("Quit") { muzik.quit() }
                .help("Stop the music and quit muzik")
        }
        .controlSize(.small)
    }
}

/// Global shortcut, Control-Option-M, that opens or closes the panel.
/// Carbon hot keys need no Accessibility permission.
enum HotKey {
    static var action: () -> Void = {}

    static func register(_ action: @escaping () -> Void) {
        HotKey.action = action
        var spec = EventTypeSpec(
            eventClass: OSType(kEventClassKeyboard), eventKind: UInt32(kEventHotKeyPressed))
        InstallEventHandler(
            GetApplicationEventTarget(),
            { _, _, _ in
                HotKey.action()
                return noErr
            }, 1, &spec, nil, nil)
        var ref: EventHotKeyRef?
        let id = EventHotKeyID(signature: OSType(0x4D5A_4B31), id: 1)  // "MZK1"
        let status = RegisterEventHotKey(
            UInt32(kVK_ANSI_M), UInt32(controlKey | optionKey), id,
            GetApplicationEventTarget(), 0, &ref)
        if status != noErr { NSLog("muzik: shortcut Control-Option-M not registered (%d)", status) }
    }
}

/// Global shortcut: tap M twice quickly to open or close the panel.
/// Watching other apps' keys needs Accessibility permission. The tap is
/// ignored while a text field has focus, so typing "comment" does not fire it.
enum DoubleTapM {
    private static var lastTap: TimeInterval = 0
    private static var monitor: Any?

    static func register(_ action: @escaping () -> Void) {
        let prompt = kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String
        if !AXIsProcessTrustedWithOptions([prompt: true] as CFDictionary) {
            NSLog("muzik: double-tap M needs Accessibility permission")
        }
        monitor = NSEvent.addGlobalMonitorForEvents(matching: .keyDown) { event in
            guard Int(event.keyCode) == kVK_ANSI_M, !event.isARepeat,
                  event.modifierFlags.intersection([.command, .option, .control, .shift]).isEmpty
            else { lastTap = 0; return }
            if event.timestamp - lastTap < 0.35, !typingInText() {
                lastTap = 0
                DispatchQueue.main.async(execute: action)
            } else {
                lastTap = event.timestamp
            }
        }
    }

    /// True when the focused element in the front app takes text.
    private static func typingInText() -> Bool {
        let system = AXUIElementCreateSystemWide()
        var focused: CFTypeRef?
        guard AXUIElementCopyAttributeValue(system, kAXFocusedUIElementAttribute as CFString, &focused) == .success,
              let element = focused else { return false }
        var role: CFTypeRef?
        AXUIElementCopyAttributeValue(element as! AXUIElement, kAXRoleAttribute as CFString, &role)
        let textRoles: Set<String> = ["AXTextField", "AXTextArea", "AXComboBox", "AXSearchField"]
        if let role = role as? String, textRoles.contains(role) { return true }
        var editable: CFTypeRef?
        if AXUIElementCopyAttributeValue(element as! AXUIElement, "AXEditable" as CFString, &editable) == .success,
           (editable as? Bool) == true { return true }
        return false
    }
}

/// Shows the song in Control Center and the Now Playing widget, and takes the
/// media keys, AirPods taps and the widget's buttons.
final class NowPlaying {
    private let muzik: Muzik
    private var watch: AnyCancellable?
    /// What was last told to the system, to skip updates nobody would notice.
    private var told: (ref: String, paused: Bool, position: Double, at: Date, art: Bool)?
    private var artRef: String?
    private var artwork: MPMediaItemArtwork?

    init(_ muzik: Muzik) {
        self.muzik = muzik
        let c = MPRemoteCommandCenter.shared()
        c.playCommand.addTarget { [weak muzik] _ in
            if let muzik, muzik.paused || muzik.now == nil { muzik.command("toggle") }
            return .success
        }
        c.pauseCommand.addTarget { [weak muzik] _ in
            if let muzik, !muzik.paused, muzik.now != nil { muzik.command("toggle") }
            return .success
        }
        c.togglePlayPauseCommand.addTarget { [weak muzik] _ in
            muzik?.command("toggle")
            return .success
        }
        c.nextTrackCommand.addTarget { [weak muzik] _ in
            muzik?.command("next")
            return .success
        }
        c.previousTrackCommand.addTarget { [weak muzik] _ in
            muzik?.command("prev")
            return .success
        }
        c.changePlaybackPositionCommand.addTarget { [weak muzik] event in
            guard let event = event as? MPChangePlaybackPositionCommandEvent else { return .commandFailed }
            muzik?.seek(to: event.positionTime)
            return .success
        }
        // Read the model a turn later: objectWillChange fires before the change.
        watch = muzik.objectWillChange.receive(on: RunLoop.main).sink { [weak self] _ in self?.update() }
    }

    private func update() {
        let center = MPNowPlayingInfoCenter.default()
        guard let now = muzik.now else {
            if told != nil {
                told = nil
                center.nowPlayingInfo = nil
                center.playbackState = .stopped
            }
            return
        }
        let hasArt = artRef == now.ref && artwork != nil
        if let told, told.ref == now.ref, told.paused == muzik.paused, told.art == hasArt {
            let expected = told.paused ? told.position : told.position + Date().timeIntervalSince(told.at)
            if abs(expected - muzik.position) < 2 { return }
        }
        told = (now.ref, muzik.paused, muzik.position, Date(), hasArt)
        var info: [String: Any] = [
            MPMediaItemPropertyTitle: now.title,
            MPMediaItemPropertyArtist: now.artist,
            MPNowPlayingInfoPropertyElapsedPlaybackTime: muzik.position,
            MPNowPlayingInfoPropertyPlaybackRate: muzik.paused ? 0.0 : 1.0,
        ]
        if now.live {
            info[MPNowPlayingInfoPropertyIsLiveStream] = true
        } else if let duration = now.duration {
            info[MPMediaItemPropertyPlaybackDuration] = duration
        }
        if hasArt {
            info[MPMediaItemPropertyArtwork] = artwork
        } else if artRef != now.ref {
            loadArt(now)
        }
        center.nowPlayingInfo = info
        center.playbackState = muzik.paused ? .paused : .playing
    }

    private func loadArt(_ track: Track) {
        artRef = track.ref
        artwork = nil
        guard let url = track.artURL else { return }
        URLSession.shared.dataTask(with: url) { [weak self] data, _, _ in
            guard let data, let image = NSImage(data: data) else { return }
            DispatchQueue.main.async {
                guard let self, self.artRef == track.ref else { return }
                self.artwork = MPMediaItemArtwork(boundsSize: image.size) { _ in image }
                self.update()
            }
        }.resume()
    }
}

/// The menu bar item: a Liquid Glass capsule that scrolls the title of the song
/// playing. The marquee is Core Animation, so it costs no redraws; pausing freezes it.
final class TitleDisplay: NSView {
    /// The glass itself, on macOS 26 and later; older systems get a drawn stand-in.
    private var glass: NSView?
    /// Holds the layers above the glass, which a subview cannot cover otherwise.
    private let overlay = NSView()
    private let stage = CALayer()
    private let screen = CALayer()
    private let textClip = CALayer()
    private let text = CALayer()
    /// Light catching the glass, over the text.
    private let glare = CALayer()
    /// Soft shadow under the capsule, cut away inside it so it never darkens the glass.
    private let drop = CALayer()

    private var title: String?
    private var playing = false
    private var drawnSize = CGSize.zero

    static let screenWidth: CGFloat = 130
    static let width = screenWidth + 4
    /// Marquee speed, points a second.
    private let scrollSpeed: CGFloat = 18

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        if #available(macOS 26, *) {
            let glass = NSGlassEffectView()
            glass.style = .clear
            addSubview(glass)
            self.glass = glass
        }
        overlay.wantsLayer = true
        addSubview(overlay)
        overlay.layer?.addSublayer(stage)
        layer?.insertSublayer(drop, at: 0)
        for l in [screen, textClip, glare] { stage.addSublayer(l) }
        textClip.addSublayer(text)
        textClip.masksToBounds = true
        text.anchorPoint = .zero
        pause()
    }

    required init?(coder: NSCoder) { fatalError() }

    /// Clicks go to the status item button underneath.
    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        needsLayout = true
    }

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        redraw()
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        let scale = window?.backingScaleFactor ?? 2
        for l in [stage, screen, textClip, text, glare, drop] { l.contentsScale = scale }
        redraw()
    }

    func set(title: String, playing: Bool) {
        let title = TitleDisplay.withoutEmoji(title)
        if title != self.title {
            self.title = title
            redraw()
        }
        guard playing != self.playing else { return }
        self.playing = playing
        playing ? resume() : pause()
    }

    /// Drops emoji (and their joiners and variation selectors), then the spaces
    /// they leave doubled. Digits, # and * also count as emoji to Unicode, so only
    /// scalars that are pictures by default, or above the dingbats, go.
    static func withoutEmoji(_ s: String) -> String {
        let kept = s.unicodeScalars.filter { u in
            let p = u.properties
            if u.value == 0x200D || (0xFE00...0xFE0F).contains(u.value) { return false }
            return !(p.isEmojiPresentation || (p.isEmoji && u.value > 0x238C))
        }
        return String(String.UnicodeScalarView(kept))
            .split(separator: " ", omittingEmptySubsequences: true)
            .joined(separator: " ")
    }

    override func layout() {
        super.layout()
        // The button is 22 pt tall but the bar can be taller (33 pt on a notched
        // screen): centre on the bar.
        var midY = bounds.midY
        var height = bounds.height
        if let bar = window?.contentView {
            midY = convert(CGPoint(x: bar.bounds.midX, y: bar.bounds.midY), from: bar).y
            height = bar.bounds.height
        }
        let screenHeight = min(20, height - 4)
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        overlay.frame = bounds
        stage.frame = bounds
        screen.frame = CGRect(x: (bounds.width - TitleDisplay.screenWidth) / 2, y: midY - screenHeight / 2 - 1,
                              width: TitleDisplay.screenWidth, height: screenHeight)
        glare.frame = screen.frame
        drop.frame = screen.frame.insetBy(dx: -4, dy: -4)
        // Keep the text clear of the capsule's round ends.
        textClip.frame = screen.frame.insetBy(dx: screenHeight / 2 - 2, dy: 1)
        CATransaction.commit()
        if let glass {
            glass.frame = screen.frame
            if #available(macOS 26, *) { (glass as? NSGlassEffectView)?.cornerRadius = screenHeight / 2 }
        }
        if screen.frame.size != drawnSize { redraw() }
    }

    private func pause() {
        let now = stage.convertTime(CACurrentMediaTime(), from: nil)
        stage.speed = 0
        stage.timeOffset = now
    }

    private func resume() {
        let paused = stage.timeOffset
        stage.speed = 1
        stage.timeOffset = 0
        stage.beginTime = 0
        stage.beginTime = stage.convertTime(CACurrentMediaTime(), from: nil) - paused
    }

    private func redraw() {
        guard screen.bounds.width > 4 else { return }
        drawnSize = screen.frame.size
        drawScreen()
        drawText()
        drawGlare()
        drawDrop()
    }

    private func image(_ size: CGSize, _ draw: @escaping (CGContext, CGRect) -> Void) -> Any? {
        let image = NSImage(size: size, flipped: false) { rect in
            if let cg = NSGraphicsContext.current?.cgContext { draw(cg, rect) }
            return true
        }
        return image.layerContents(forContentsScale: window?.backingScaleFactor ?? 2)
    }

    private func drawScreen() {
        let real = glass != nil
        let dark = effectiveAppearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua
        screen.contents = image(screen.bounds.size) { _, r in
            let capsule = r.insetBy(dx: 0.5, dy: 0.5)
            let radius = capsule.height / 2
            let path = NSBezierPath(roundedRect: capsule, xRadius: radius, yRadius: radius)
            if !real {
                // Stand-in for the glass: a faint frosted fill.
                NSColor(white: dark ? 1 : 0, alpha: dark ? 0.14 : 0.07).setFill()
                path.fill()
            }
            // Specular rim: bright along the top edge, fading towards the bottom.
            NSGraphicsContext.saveGraphicsState()
            path.lineWidth = 1
            path.setClip()
            let rim = NSBezierPath(roundedRect: capsule, xRadius: radius, yRadius: radius)
            rim.lineWidth = 1
            NSColor(white: 1, alpha: dark ? 0.35 : 0.7).setStroke()
            rim.stroke()
            NSGraphicsContext.restoreGraphicsState()
            // Highlight across the upper half.
            let sheen = NSGradient(starting: NSColor(white: 1, alpha: dark ? 0.12 : 0.25),
                                   ending: NSColor(white: 1, alpha: 0))
            sheen?.draw(in: NSBezierPath(roundedRect: CGRect(x: capsule.minX, y: capsule.midY, width: capsule.width,
                                                             height: capsule.height / 2),
                                         xRadius: radius, yRadius: radius / 2), angle: -90)
        }
    }

    /// The shadow is drawn only outside the capsule, so it never shows through the glass.
    private func drawDrop() {
        drop.contents = image(drop.bounds.size) { cg, r in
            let capsule = r.insetBy(dx: 4, dy: 4)
            let shape = CGPath(roundedRect: capsule, cornerWidth: capsule.height / 2,
                               cornerHeight: capsule.height / 2, transform: nil)
            let outside = CGMutablePath()
            outside.addRect(r)
            outside.addPath(shape)
            cg.addPath(outside)
            cg.clip(using: .evenOdd)
            cg.setShadow(offset: CGSize(width: 0, height: -1), blur: 3,
                         color: NSColor(white: 0, alpha: 0.45).cgColor)
            cg.addPath(shape)
            cg.fillPath()
        }
    }

    /// Two diagonal streaks of light across the glass, as from a window behind
    /// the viewer: a broad soft one left of centre and a thin one beside it.
    private func drawGlare() {
        let dark = effectiveAppearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua
        let strength: CGFloat = dark ? 0.22 : 0.4
        glare.contents = image(glare.bounds.size) { cg, r in
            let capsule = r.insetBy(dx: 0.5, dy: 0.5)
            NSBezierPath(roundedRect: capsule, xRadius: capsule.height / 2, yRadius: capsule.height / 2).setClip()
            func streak(at x: CGFloat, width: CGFloat, alpha: CGFloat) {
                cg.saveGState()
                // Lean the streak 25 degrees from upright.
                cg.translateBy(x: r.minX + x, y: r.midY)
                cg.concatenate(CGAffineTransform(a: 1, b: 0, c: tan(.pi * 25 / 180), d: 1, tx: 0, ty: 0))
                let band = CGRect(x: -width / 2, y: -r.height, width: width, height: r.height * 2)
                let light = NSGradient(colors: [NSColor(white: 1, alpha: 0), NSColor(white: 1, alpha: alpha),
                                                NSColor(white: 1, alpha: 0)])
                light?.draw(in: band, angle: 0)
                cg.restoreGState()
            }
            streak(at: r.width * 0.3, width: 22, alpha: strength)
            streak(at: r.width * 0.3 + 17, width: 5, alpha: strength * 0.8)
        }
    }

    private func drawText() {
        text.removeAnimation(forKey: "scroll")
        let clip = textClip.bounds.size
        let label = (title?.isEmpty == false) ? title! : "Muzik"
        // Condensed and tightly kerned, so more of the title fits on the glass.
        let font = NSFont.systemFont(ofSize: min(12, clip.height - 4), weight: .semibold, width: .condensed)
        // The menu bar's own text colour, with a soft lift off the glass.
        var ink = NSColor.labelColor.cgColor
        effectiveAppearance.performAsCurrentDrawingAppearance { ink = NSColor.labelColor.cgColor }
        let dark = effectiveAppearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua
        let shadow = NSShadow()
        shadow.shadowColor = NSColor(white: dark ? 0 : 1, alpha: 0.35)
        shadow.shadowBlurRadius = 1.5
        shadow.shadowOffset = .zero
        let attrs: [NSAttributedString.Key: Any] = [
            .font: font, .foregroundColor: NSColor(cgColor: ink) ?? .labelColor, .shadow: shadow, .kern: -0.2,
        ]
        let gap = "  ·  "
        let one = (label as NSString).size(withAttributes: attrs).width
        let scrolls = one > clip.width
        let shown = scrolls ? label + gap + label + gap : label
        let lap = scrolls ? ((label + gap) as NSString).size(withAttributes: attrs).width : 0
        let size = CGSize(width: ceil((shown as NSString).size(withAttributes: attrs).width) + 4, height: clip.height)
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        text.bounds = CGRect(origin: .zero, size: size)
        text.position = CGPoint(x: scrolls ? 0 : (clip.width - size.width) / 2, y: 0)
        text.contents = image(size) { _, r in
            // Caps centred on the glass; draw(at:) takes the bottom of the descender.
            let baseline = (r.height - font.capHeight) / 2
            (shown as NSString).draw(at: CGPoint(x: 2, y: baseline + font.descender), withAttributes: attrs)
        }
        CATransaction.commit()
        guard scrolls else { return }
        let scroll = CABasicAnimation(keyPath: "position.x")
        scroll.fromValue = 0
        scroll.toValue = -lap
        scroll.duration = Double(lap / scrollSpeed)
        scroll.repeatCount = .infinity
        scroll.isRemovedOnCompletion = false
        // Start where the stage clock is, so a paused stage shows the title's start.
        scroll.beginTime = text.convertTime(CACurrentMediaTime(), from: nil)
        text.add(scroll, forKey: "scroll")
    }
}

/// A borderless window that still takes the keyboard, for the search field.
final class KeyPanel: NSPanel {
    override var canBecomeKey: Bool { true }
}

/// Owns the menu bar item and its panel. The panel is a plain borderless window,
/// not an `NSPopover`: a popover always has rounded corners and an arrow.
final class AppDelegate: NSObject, NSApplicationDelegate, NSWindowDelegate {
    private let muzik = Muzik()
    private let panel = KeyPanel(
        contentRect: .zero, styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: true)
    /// Screen point the panel hangs from: it grows downward when its content does.
    private var anchor = CGPoint.zero
    /// When the panel last closed, so the click that closed it does not reopen it.
    private var closedAt = Date.distantPast
    private var item: NSStatusItem!
    private var titleWatch: AnyCancellable?
    private var nowPlaying: NowPlaying?

    private let display = TitleDisplay()

    /// The menu bar item is a retro LCD: the title scrolls while the song plays
    /// and stops when paused.
    private func showNowPlaying() {
        guard let button = item.button else { return }
        let title = muzik.now?.title ?? ""
        display.set(title: title, playing: muzik.now != nil && !muzik.paused)
        button.toolTip = title.isEmpty ? "Muzik" : (muzik.paused ? "Paused: " : "") + title
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        item = NSStatusBar.system.statusItem(withLength: TitleDisplay.width)
        if let button = item.button {
            display.frame = button.bounds
            display.autoresizingMask = [.width, .height]
            button.addSubview(display)
        }
        showNowPlaying()
        item.button?.target = self
        item.button?.action = #selector(togglePanel)

        let host = NSHostingController(rootView: Panel().environmentObject(muzik))
        host.sizingOptions = .preferredContentSize
        panel.contentViewController = host
        panel.appearance = NSAppearance(named: .darkAqua)
        panel.level = .popUpMenu
        panel.isOpaque = true
        panel.backgroundColor = .black
        panel.hasShadow = true
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        panel.delegate = self

        // `objectWillChange` fires before the change, so read the title a turn later.
        titleWatch = muzik.objectWillChange.receive(on: RunLoop.main).sink { [weak self] _ in
            self?.showNowPlaying()
        }
        HotKey.register { [weak self] in self?.togglePanel() }
        DoubleTapM.register { [weak self] in self?.togglePanel() }
        nowPlaying = NowPlaying(muzik)

        // Arrow keys pick a row and Return plays it. Watched here because the
        // search field keeps the keyboard focus and would swallow them.
        NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] event in
            guard let self, self.panel.isVisible, event.window == self.panel,
                  event.modifierFlags.intersection([.command, .option, .control, .shift]).isEmpty
            else { return event }
            let typing = event.window?.firstResponder is NSTextView
            if !typing, event.charactersIgnoringModifiers == "/" {
                self.muzik.focusSearch += 1
                return nil
            }
            // While suggestions show, the arrows walk them, Return searches the
            // highlighted one and Escape puts them away.
            if typing, !self.muzik.suggestions.isEmpty {
                switch Int(event.keyCode) {
                case kVK_DownArrow: self.muzik.moveSuggestion(1); return nil
                case kVK_UpArrow: self.muzik.moveSuggestion(-1); return nil
                case kVK_Escape: self.muzik.clearSuggestions(); return nil
                case kVK_Return, kVK_ANSI_KeypadEnter:
                    if let index = self.muzik.suggestionSelected {
                        self.muzik.pickSuggestion(index)
                        return nil
                    }
                default: break
                }
            }
            let handled: Bool
            switch Int(event.keyCode) {
            case kVK_DownArrow: handled = self.muzik.moveSelection(1)
            case kVK_UpArrow: handled = self.muzik.moveSelection(-1)
            case kVK_Return, kVK_ANSI_KeypadEnter: handled = self.muzik.playSelection()
            // Space pauses unless it would be typed into a query: the search field
            // is not in use or is empty, or the arrow keys have moved on to a row.
            case kVK_Space where !typing || self.muzik.query.isEmpty || self.muzik.selected != nil:
                self.muzik.command("toggle")
                handled = true
            // Left and right seek, unless they would move the cursor in a query.
            case kVK_LeftArrow where !typing || self.muzik.query.isEmpty:
                self.muzik.seek(by: -10)
                handled = true
            case kVK_RightArrow where !typing || self.muzik.query.isEmpty:
                self.muzik.seek(by: 10)
                handled = true
            default: handled = false
            }
            return handled ? nil : event
        }

        // Scrolling over the now-playing block seeks through the song.
        NSEvent.addLocalMonitorForEvents(matching: .scrollWheel) { [weak self] event in
            guard let self, self.panel.isVisible, self.muzik.overPlayer, event.window == self.panel
            else { return event }
            let (dx, dy) = (event.scrollingDeltaX, event.scrollingDeltaY)
            let delta = abs(dx) > abs(dy) ? dx : dy
            // A trackpad reports points, a wheel reports notches.
            let seconds = delta * (event.hasPreciseScrollingDeltas ? 0.5 : 5)
            if seconds != 0 { self.muzik.scrub(by: seconds) }
            return nil
        }
    }

    @objc func togglePanel() {
        if panel.isVisible {
            closePanel()
            return
        }
        // Clicking the menu bar item while the panel is open closes it first
        // (the panel loses the keyboard) and then lands here: do not reopen.
        guard Date().timeIntervalSince(closedAt) > 0.3 else { return }
        guard let button = item.button, let bar = button.window else { return }
        let under = bar.convertToScreen(button.convert(button.bounds, to: nil))
        // Size it before showing: the first layout otherwise comes too late.
        if let view = panel.contentViewController?.view { panel.setContentSize(view.fittingSize) }
        let width = panel.frame.width
        let screen = (bar.screen ?? NSScreen.main)?.visibleFrame ?? under
        let x = min(max(under.midX - width / 2, screen.minX + 4), screen.maxX - width - 4)
        // Flush against the menu bar.
        anchor = CGPoint(x: x, y: under.minY)
        panel.setFrameTopLeftPoint(anchor)
        NSApp.activate(ignoringOtherApps: true)
        panel.makeKeyAndOrderFront(nil)
        // Open with the keyboard on the controls, not in the search field: "/" searches.
        DispatchQueue.main.async { [weak self] in
            self?.panel.makeFirstResponder(nil)
        }
    }

    private func closePanel() {
        guard panel.isVisible else { return }
        panel.orderOut(nil)
        closedAt = Date()
    }

    /// Clicking anywhere else puts the panel away, like a menu.
    func windowDidResignKey(_ notification: Notification) {
        closePanel()
    }

    /// The content changed height (a list, the equalizer): keep the top edge where it was.
    func windowDidResize(_ notification: Notification) {
        if panel.isVisible { panel.setFrameTopLeftPoint(anchor) }
        panel.invalidateShadow()
    }
}

@main
enum MuzikBarApp {
    static func main() {
        let app = NSApplication.shared
        let delegate = AppDelegate()
        app.delegate = delegate
        app.setActivationPolicy(.accessory)
        app.run()
    }
}

// MARK: - Cassette skin

/// SwiftUI's State by another name: this SDK makes a plain `@State` a macro, whose plugin
/// a bare swiftc build cannot find.
typealias DeckState<T> = SwiftUI.State<T>

/// A flat charcoal key of a tape deck's transport row, its symbol over a small name.
/// Pressed or latched, it sits darker and a red light above it comes on.
struct PianoKey: ButtonStyle {
    var latched = false
    var name = ""

    func makeBody(configuration: Configuration) -> some View {
        let down = configuration.isPressed || latched
        VStack(spacing: 1) {
            Circle()
                .fill(latched ? Color.red : Skin.rgb(70, 30, 30))
                .frame(width: 3, height: 3)
                .shadow(color: latched ? .red : .clear, radius: 2)
            configuration.label.font(.system(size: 8, weight: .bold))
            if !name.isEmpty {
                Text(name).font(.system(size: 6, weight: .semibold)).kerning(0.4)
            }
        }
        .foregroundStyle(Skin.rgb(206, 206, 210))
        .frame(width: 34, height: 25)
        .background(
            LinearGradient(
                colors: down ? [Skin.rgb(30, 30, 32), Skin.rgb(46, 46, 48)]
                    : [Skin.rgb(78, 78, 82), Skin.rgb(44, 44, 47)],
                startPoint: .top, endPoint: .bottom)
        )
        .overlay(BevelEdge(pressed: down).opacity(0.5))
        .offset(y: configuration.isPressed ? 1 : 0)
    }
}

/// How far each reel has turned. Tape runs past the head at a steady speed, so a reel
/// turns faster the less tape it holds; the angles add up frame by frame.
final class ReelSpin {
    private var last: Date?
    private(set) var left = 0.0
    private(set) var right = 0.0

    /// Tape speed, in cassette units (a cassette is 100 wide) per second.
    private let speed = 40.0

    func advance(to date: Date, playing: Bool, leftRadius: Double, rightRadius: Double) {
        if playing, let last {
            let dt = min(max(date.timeIntervalSince(last), 0), 0.1)
            left += dt * speed / leftRadius
            right += dt * speed / rightRadius
        }
        last = date
    }
}

/// The cassette skin's player, a charcoal hi-fi tape deck: power and eject on the left,
/// a door whose narrow window shows the cassette's hubs turning while a song plays,
/// a black display with operation lights, the song, tape counter and peak meters, a
/// big volume knob over a small balance knob and jacks, and a strip of transport keys.
struct CassetteDeck: View {
    @EnvironmentObject var muzik: Muzik
    @DeckState private var spin = ReelSpin()
    /// The volume when a drag on the knob began.
    @DeckState private var knobStart: Double?

    private var playing: Bool { muzik.now != nil && !muzik.paused && !muzik.loading }

    /// How much of the tape has run onto the right reel: the song's progress.
    private var wound: Double {
        guard let now = muzik.now else { return 0 }
        guard !now.live, let duration = now.duration, duration > 0 else { return 0.5 }
        return min(max(muzik.shownPosition / duration, 0), 1)
    }

    private static let print = Skin.rgb(184, 184, 188)
    private static let amber = Skin.rgb(255, 88, 50)
    private static let tiny = Font.system(size: 5.5)

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(alignment: .firstTextBaseline, spacing: 12) {
                Text("MUZIK").font(.system(size: 10, weight: .black)).foregroundStyle(Skin.rgb(240, 240, 244))
                Text("Stereo Cassette Deck   MZ-B90").font(.system(size: 6.5)).foregroundStyle(Self.print)
            }
            HStack(alignment: .top, spacing: 5) {
                powerColumn
                VStack(alignment: .leading, spacing: 5) {
                    HStack(alignment: .top, spacing: 5) {
                        door
                        display
                    }
                    keys
                }
                knobColumn
            }
            if let now = muzik.now, !now.live {
                // Click or drag to seek: the player seeks once, on release.
                SkinSlider(fraction: muzik.shownPosition / max(now.duration ?? 0, 1)) { value, done in
                    muzik.drag(to: value, done: done)
                }
                .padding(.top, 2)
            }
        }
        .padding(.horizontal, 7)
        .padding(.top, 6)
        .padding(.bottom, 7)
        .background(
            LinearGradient(colors: [Skin.rgb(70, 70, 72), Skin.rgb(52, 52, 54), Skin.rgb(44, 44, 46)],
                           startPoint: .top, endPoint: .bottom)
        )
        .overlay(alignment: .top) { Rectangle().fill(.white.opacity(0.22)).frame(height: 1) }
        .overlay(BevelEdge().opacity(0.5))
        .padding(.bottom, 5)
        .overlay(alignment: .bottom) { feet }
        // Scrolling here seeks: see the scroll monitor in AppDelegate.
        .contentShape(Rectangle())
        .onHover { muzik.overPlayer = $0 }
    }

    /// Silver feet under the left and right ends.
    private var feet: some View {
        HStack {
            foot
            Spacer()
            foot
        }
        .padding(.horizontal, 22)
    }

    private var foot: some View {
        RoundedRectangle(cornerRadius: 1.5)
            .fill(LinearGradient(colors: [Skin.rgb(220, 220, 226), Skin.rgb(120, 120, 128), Skin.rgb(190, 190, 196)],
                                 startPoint: .top, endPoint: .bottom))
            .frame(width: 34, height: 5)
    }

    /// Power: a square key that stops the music; eject below it does the same.
    private var powerColumn: some View {
        VStack(spacing: 3) {
            Text("power").font(Self.tiny).foregroundStyle(Self.print)
            Button { muzik.command("stop") } label: {
                Rectangle().fill(Skin.rgb(120, 120, 124)).frame(width: 16, height: 16)
                    .overlay(BevelEdge())
            }
            .buttonStyle(.plain)
            .padding(2)
            .background(Skin.rgb(20, 20, 22))
            .help("Stop")
            Text("▪ off  ▪ on").font(.system(size: 4)).foregroundStyle(Self.print).fixedSize()
            Spacer().frame(height: 6)
            Text("▲ eject").font(Self.tiny).foregroundStyle(Self.print).fixedSize()
            Button { muzik.command("stop") } label: {
                Rectangle().fill(Skin.rgb(40, 40, 42)).frame(width: 24, height: 7).overlay(BevelEdge())
            }
            .buttonStyle(.plain)
            .help("Eject: stop")
            Spacer(minLength: 0)
        }
        .frame(width: 24, height: 130)
    }

    /// The door: dark plastic with a narrow smoked window over the cassette's hubs.
    private var door: some View {
        VStack(alignment: .leading, spacing: 0) {
            TimelineView(.animation(paused: !playing)) { timeline in
                Canvas { context, size in
                    let f = wound
                    // The tape on each reel is a ring; together they hold the same tape.
                    let hub = 5.5, full = 17.0
                    let leftR = (hub * hub + (1 - f) * (full * full - hub * hub)).squareRoot()
                    let rightR = (hub * hub + f * (full * full - hub * hub)).squareRoot()
                    spin.advance(to: timeline.date, playing: playing, leftRadius: leftR, rightRadius: rightR)
                    drawCassette(&context, size: size, leftR: leftR, rightR: rightR)
                }
            }
            // The whole cassette, shifted so the window shows its middle band.
            .frame(width: 140, height: 90)
            .offset(x: -5, y: -25)
            .frame(width: 130, height: 34, alignment: .topLeading)
            .clipped()
            .overlay(glass)
            .overlay(BevelEdge(pressed: true))
            .padding(.top, 9)
            .padding(.horizontal, 5)
            Rectangle().fill(Skin.rgb(150, 120, 70).opacity(0.7)).frame(height: 1.5)
                .padding(.horizontal, 5).padding(.top, 6)
            Spacer(minLength: 0)
            Text("• Microprocessor Logic Control\n• 2-motor Mechanism")
                .font(.system(size: 4.5))
                .foregroundStyle(Self.print.opacity(0.8))
                .padding(.leading, 6)
                .padding(.bottom, 5)
        }
        .frame(width: 140, height: 100)
        .background(LinearGradient(colors: [Skin.rgb(40, 40, 42), Skin.rgb(30, 30, 32)],
                                   startPoint: .top, endPoint: .bottom))
        .overlay(BevelEdge(pressed: true).opacity(0.7))
        .help(muzik.now.map { "\($0.title) — \($0.artist)" } ?? "No tape")
    }

    /// Smoked glass with a streak of light across it.
    private var glass: some View {
        ZStack {
            Color.black.opacity(0.52)
            LinearGradient(
                stops: [.init(color: .clear, location: 0.2), .init(color: .white.opacity(0.12), location: 0.3),
                        .init(color: .clear, location: 0.4), .init(color: .clear, location: 0.6),
                        .init(color: .white.opacity(0.06), location: 0.66), .init(color: .clear, location: 0.72)],
                startPoint: .topLeading, endPoint: .bottomTrailing)
        }
        .allowsHitTesting(false)
    }

    /// The black glass display.
    private var display: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 3) {
                operation("play ▷", lit: playing)
                operation("pause", lit: muzik.now != nil && muzik.paused)
                Spacer(minLength: 0)
                if let current = muzik.now {
                    Button { muzik.toggleFavorite(current) } label: {
                        Image(systemName: muzik.isFavorite(current) ? "heart.fill" : "heart")
                            .font(.system(size: 8))
                    }
                    .buttonStyle(.borderless)
                    .foregroundStyle(muzik.isFavorite(current) ? Color.pink : Self.print.opacity(0.5))
                    .help(muzik.isFavorite(current) ? "Remove from favorites" : "Add to favorites")
                }
            }
            Text("operation").font(.system(size: 4.5)).foregroundStyle(Self.print.opacity(0.7))
            Text(muzik.now.map { "\($0.title) · \($0.artist)" } ?? "NO TAPE")
                .font(.system(size: 7, weight: .medium, design: .monospaced))
                .foregroundStyle(Self.amber.opacity(muzik.now == nil ? 0.35 : 0.95))
                .lineLimit(1)
            HStack(alignment: .lastTextBaseline, spacing: 4) {
                Text("tape\ncounter").font(.system(size: 4.5)).foregroundStyle(Self.print.opacity(0.7))
                Text(muzik.now == nil ? "-:--" : clock(muzik.shownPosition))
                    .font(.system(size: 13, weight: .semibold, design: .monospaced))
                    .foregroundStyle(Self.amber)
                    .shadow(color: Self.amber.opacity(0.5), radius: 2)
                    .lineLimit(1)
                    .minimumScaleFactor(0.6)
            }
            Spacer(minLength: 0)
            meters
        }
        .padding(4)
        .frame(width: 112, height: 100)
        .background(
            LinearGradient(colors: [Skin.rgb(16, 16, 18), Skin.rgb(6, 6, 8)], startPoint: .top, endPoint: .bottom)
        )
        .overlay(
            LinearGradient(stops: [.init(color: .white.opacity(0.07), location: 0), .init(color: .clear, location: 0.45)],
                           startPoint: .top, endPoint: .bottom)
                .allowsHitTesting(false)
        )
        .overlay(BevelEdge(pressed: true))
    }

    private func operation(_ text: String, lit: Bool) -> some View {
        Text(text)
            .font(.system(size: 5.5, weight: .semibold))
            .foregroundStyle(lit ? Self.amber : Self.print.opacity(0.35))
            .shadow(color: lit ? Self.amber.opacity(0.6) : .clear, radius: 2)
            .padding(.horizontal, 3)
            .padding(.vertical, 1)
            .overlay(Rectangle().stroke(Self.print.opacity(0.3), lineWidth: 0.5))
    }

    private var meters: some View {
        PeakMeters(meter: muzik.meter, print: Self.print)
            .onAppear { muzik.wantLevels(true) }
            .onDisappear { muzik.wantLevels(false) }
    }

    /// The transport strip: rew, stop, play, ff, rec, pause, auto rec mute.
    private var keys: some View {
        VStack(spacing: 1) {
            HStack(spacing: 0) {
                key("◀◀", "rew", lit: false, highlight: true) { muzik.command("prev") }
                key("■", "stop", lit: false) { muzik.command("stop") }
                key("▶", "play", lit: playing) {
                    if muzik.now == nil || muzik.paused { muzik.command("toggle") }
                }
                key("▶▶", "ff", lit: false) { muzik.command("next") }
                key("●", "rec", lit: false, action: nil)
                key("❙❙", "pause", lit: muzik.now != nil && muzik.paused) {
                    if muzik.now != nil { muzik.command("toggle") }
                }
                key("○", "auto rec mute", lit: false, action: nil)
            }
            .padding(1.5)
            .background(Skin.rgb(18, 18, 20))
            .overlay(BevelEdge(pressed: true))
            HStack(spacing: 0) {
                Text("└──── cue and review ────┘").font(.system(size: 4)).foregroundStyle(Self.print.opacity(0.8))
                    .frame(width: 130, alignment: .leading)
                Spacer(minLength: 0)
            }
        }
        .frame(width: 257)
        .disabled(!muzik.connected)
    }

    private func key(_ symbol: String, _ name: String, lit: Bool, highlight: Bool = false,
                     action: (() -> Void)?) -> some View {
        Button { action?() } label: {
            VStack(spacing: 0) {
                Text(name).font(.system(size: 4.5)).lineLimit(1).minimumScaleFactor(0.7)
                Text(symbol).font(.system(size: 6.5, weight: .bold))
            }
            .foregroundStyle(lit ? Self.amber : Self.print)
            .frame(maxWidth: .infinity)
            .frame(height: 20)
            .background(
                LinearGradient(
                    colors: highlight ? [Skin.rgb(150, 146, 136), Skin.rgb(104, 100, 94)]
                        : lit ? [Skin.rgb(36, 36, 38), Skin.rgb(52, 52, 54)]
                        : [Skin.rgb(74, 74, 77), Skin.rgb(48, 48, 50)],
                    startPoint: .top, endPoint: .bottom)
            )
            .overlay(Rectangle().stroke(Color.black, lineWidth: 0.5))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(action == nil)
        .help(name)
    }

    /// The big volume knob, the small balance knob under it, and the jacks.
    private var knobColumn: some View {
        let fraction = min(max(muzik.volume / 100, 0), 1)
        return VStack(spacing: 2) {
            Text("volume").font(Self.tiny).foregroundStyle(Self.print).frame(maxWidth: .infinity, alignment: .trailing)
            ZStack {
                ForEach(0..<11) { i in
                    let a = Angle.degrees(-135 + 27 * Double(i))
                    Text("\(i)").font(.system(size: 4)).foregroundStyle(Self.print)
                        .offset(x: 25 * sin(a.radians), y: -25 * cos(a.radians))
                }
                ForEach(0..<41) { i in
                    Rectangle().fill(Self.print.opacity(0.6)).frame(width: 0.4, height: 1.6)
                        .offset(y: -21)
                        .rotationEffect(.degrees(-135 + 6.75 * Double(i)))
                }
                Circle()
                    .fill(RadialGradient(colors: [Skin.rgb(56, 56, 58), Skin.rgb(24, 24, 26)],
                                         center: UnitPoint(x: 0.4, y: 0.35), startRadius: 2, endRadius: 22))
                    .frame(width: 36, height: 36)
                    .overlay(Circle().stroke(.white.opacity(0.12), lineWidth: 0.8))
                    .shadow(color: .black.opacity(0.7), radius: 2, y: 1.5)
                Capsule()
                    .fill(Skin.rgb(210, 210, 216))
                    .frame(width: 1.6, height: 7)
                    .offset(y: -12)
                    .rotationEffect(.degrees(-135 + 270 * fraction))
            }
            .frame(width: 56, height: 58)
            .contentShape(Circle())
            .gesture(
                DragGesture(minimumDistance: 0)
                    .onChanged { drag in
                        let start = knobStart ?? muzik.volume
                        if knobStart == nil { knobStart = start }
                        muzik.setVolume(min(max(start - drag.translation.height * 0.8, 0), 100))
                    }
                    .onEnded { _ in knobStart = nil }
            )
            .help("Volume \(Int(muzik.volume)): drag up or down")
            HStack(alignment: .center, spacing: 3) {
                Text("balance").font(.system(size: 4)).foregroundStyle(Self.print)
                Circle()
                    .fill(RadialGradient(colors: [Skin.rgb(52, 52, 54), Skin.rgb(22, 22, 24)],
                                         center: UnitPoint(x: 0.4, y: 0.35), startRadius: 1, endRadius: 9))
                    .frame(width: 14, height: 14)
                    .overlay(Capsule().fill(Self.print).frame(width: 1, height: 4).offset(y: -4))
            }
            .frame(maxWidth: .infinity, alignment: .trailing)
            Spacer(minLength: 0)
            HStack(spacing: 4) {
                ForEach(["phones", "L", "R"], id: \.self) { name in
                    VStack(spacing: 1) {
                        Circle().fill(Skin.rgb(10, 10, 12)).frame(width: 7, height: 7)
                            .overlay(Circle().stroke(Skin.rgb(170, 170, 176), lineWidth: 1.2))
                        Text(name).font(.system(size: 3.5)).foregroundStyle(Self.print).fixedSize()
                    }
                }
            }
        }
        .frame(width: 56, height: 130)
    }

    /// Draws the cassette in a 100 x 64 frame (a real one is 100.4 x 63.8 mm), centred in the door.
    private func drawCassette(_ context: inout GraphicsContext, size: CGSize, leftR: Double, rightR: Double) {
        // Dark inside of the deck behind the tape.
        context.fill(Path(CGRect(origin: .zero, size: size)), with: .color(Skin.rgb(18, 18, 22)))
        guard muzik.now != nil || muzik.connected else { return }
        let scale = min((size.width - 10) / 100, (size.height - 8) / 64)
        context.translateBy(x: (size.width - 100 * scale) / 2, y: (size.height - 64 * scale) / 2)
        context.scaleBy(x: scale, y: scale)

        let leftHub = CGPoint(x: 30, y: 30), rightHub = CGPoint(x: 70, y: 30)
        func circle(_ c: CGPoint, _ r: Double) -> Path {
            Path(ellipseIn: CGRect(x: c.x - r, y: c.y - r, width: 2 * r, height: 2 * r))
        }

        // Shell.
        let shell = Path(roundedRect: CGRect(x: 0, y: 0, width: 100, height: 64), cornerRadius: 3)
        context.fill(shell, with: .linearGradient(
            Gradient(colors: [Skin.rgb(52, 52, 60), Skin.rgb(28, 28, 34)]),
            startPoint: .zero, endPoint: CGPoint(x: 0, y: 64)))
        context.stroke(shell, with: .color(.white.opacity(0.12)), lineWidth: 0.5)

        // Tape packs, under the label: seen through the window and hub holes.
        let tape = GraphicsContext.Shading.color(Skin.rgb(74, 46, 30))
        context.fill(circle(leftHub, leftR), with: tape)
        context.fill(circle(rightHub, rightR), with: tape)
        // A sheen on each pack that turns with it, so the motion shows.
        for (hub, r, angle) in [(leftHub, leftR, spin.left), (rightHub, rightR, spin.right)] where r > 7 {
            for k in 0..<2 {
                let a = angle + Double(k) * .pi
                var arc = Path()
                arc.addArc(center: hub, radius: r - 1.6, startAngle: .radians(a),
                           endAngle: .radians(a + 0.7), clockwise: false)
                context.stroke(arc, with: .color(.white.opacity(0.13)), lineWidth: 1.2)
            }
        }

        // Tape across the bottom, past the head opening.
        var run = Path()
        run.move(to: CGPoint(x: leftHub.x - leftR * 0.2, y: leftHub.y + leftR))
        run.addLine(to: CGPoint(x: 14, y: 57))
        run.addLine(to: CGPoint(x: 86, y: 57))
        run.addLine(to: CGPoint(x: rightHub.x + rightR * 0.2, y: rightHub.y + rightR))
        context.stroke(run, with: tape, lineWidth: 0.8)

        // Label, with the window and hub holes cut out.
        let window = CGRect(x: 38, y: 22, width: 24, height: 16)
        var label = Path(roundedRect: CGRect(x: 6, y: 4, width: 88, height: 42), cornerRadius: 2)
        label.addPath(Path(roundedRect: window, cornerRadius: 1.5))
        label.addPath(circle(leftHub, 7))
        label.addPath(circle(rightHub, 7))
        context.fill(label, with: .color(Skin.rgb(236, 228, 205)), style: FillStyle(eoFill: true))
        // The label's coloured band and writing lines.
        var band = Path(CGRect(x: 6, y: 39, width: 88, height: 4))
        band = band.subtracting(Path(roundedRect: window, cornerRadius: 1.5))
        context.fill(band, with: .color(Skin.rgb(214, 92, 44)))
        for y in [13.0, 18.0] {
            context.fill(Path(CGRect(x: 10, y: y, width: 80, height: 0.25)), with: .color(Skin.rgb(170, 160, 140)))
        }
        context.draw(Text("A").font(.system(size: 6, weight: .black)).foregroundColor(Skin.rgb(214, 92, 44)),
                     at: CGPoint(x: 11, y: 8.5))
        context.draw(Text("C90").font(.system(size: 3.5, weight: .heavy)).foregroundColor(Skin.rgb(110, 100, 90)),
                     at: CGPoint(x: 88, y: 8))
        if let now = muzik.now {
            let title = now.title.count > 30 ? String(now.title.prefix(29)) + "…" : now.title
            let artist = now.artist.count > 34 ? String(now.artist.prefix(33)) + "…" : now.artist
            let ink = Skin.rgb(30, 40, 110)
            context.draw(Text(title).font(.custom("Marker Felt", size: 5.4)).foregroundColor(ink),
                         at: CGPoint(x: 50, y: 10.2))
            context.draw(Text(artist).font(.custom("Marker Felt", size: 4.2)).foregroundColor(ink),
                         at: CGPoint(x: 50, y: 15.6))
        }

        // Window glass and the clear plastic over the hubs.
        context.fill(Path(roundedRect: window, cornerRadius: 1.5), with: .color(.white.opacity(0.05)))
        context.stroke(Path(roundedRect: window, cornerRadius: 1.5), with: .color(.black.opacity(0.5)), lineWidth: 0.4)

        // Hubs: white rings with six teeth that turn.
        for (hub, angle) in [(leftHub, spin.left), (rightHub, spin.right)] {
            context.fill(circle(hub, 5.4), with: .color(Skin.rgb(232, 232, 236)))
            context.fill(circle(hub, 3.6), with: .color(Skin.rgb(18, 18, 22)))
            for k in 0..<6 {
                let a = angle + Double(k) * .pi / 3
                var tooth = Path(CGRect(x: -0.45, y: 2.2, width: 0.9, height: 1.6))
                tooth = tooth.applying(CGAffineTransform(rotationAngle: a))
                    .applying(CGAffineTransform(translationX: hub.x, y: hub.y))
                context.fill(tooth, with: .color(Skin.rgb(232, 232, 236)))
            }
            context.stroke(circle(hub, 7), with: .color(.black.opacity(0.35)), lineWidth: 0.4)
        }

        // Bottom guide with its head opening, and the screws.
        var guide = Path()
        guide.move(to: CGPoint(x: 18, y: 64))
        guide.addLine(to: CGPoint(x: 22, y: 51))
        guide.addLine(to: CGPoint(x: 78, y: 51))
        guide.addLine(to: CGPoint(x: 82, y: 64))
        context.stroke(guide, with: .color(.white.opacity(0.14)), lineWidth: 0.5)
        for x in [40.0, 50.0, 60.0] {
            context.fill(Path(CGRect(x: x - 2.5, y: 58.5, width: 5, height: 3)), with: .color(.black.opacity(0.6)))
        }
        for c in [CGPoint(x: 3.5, y: 3.5), CGPoint(x: 96.5, y: 3.5), CGPoint(x: 3.5, y: 60.5),
                  CGPoint(x: 96.5, y: 60.5), CGPoint(x: 50, y: 48.5)] {
            context.fill(circle(c, 1.3), with: .color(Skin.rgb(150, 150, 158)))
            var slot = Path()
            slot.move(to: CGPoint(x: c.x - 0.9, y: c.y - 0.9))
            slot.addLine(to: CGPoint(x: c.x + 0.9, y: c.y + 0.9))
            context.stroke(slot, with: .color(.black.opacity(0.6)), lineWidth: 0.35)
        }
    }
}

/// The deck's peak meters: a dB scale over left and right bars, fed by the player's
/// real peak levels. The deck's 0 mark is 6 dB below full scale, so loud music reaches
/// the red bars and only full scale fills them.
struct PeakMeters: View {
    @ObservedObject var meter: LevelMeter
    let print: Color

    /// Where a level (dB below full scale) falls on the bar, 0...1, matching the scale marks.
    static func position(_ dbfs: Double) -> Double {
        let db = dbfs + 6
        let marks: [(Double, Double)] = [(-40, 0), (-20, 0.3), (-10, 0.5), (-5, 0.64), (0, 0.78), (3, 0.89), (6, 1)]
        if db <= marks[0].0 { return 0 }
        for (a, b) in zip(marks, marks.dropFirst()) where db <= b.0 {
            return a.1 + (db - a.0) / (b.0 - a.0) * (b.1 - a.1)
        }
        return 1
    }

    var body: some View {
        let levels = [Self.position(meter.left), Self.position(meter.right)]
        Canvas { context, size in
            let left = 8.0, right = size.width - 2
            let scale: [(String, Double)] = [("-∞", 0), ("-20", 0.3), ("-10", 0.5), ("-5", 0.64),
                                             ("0", 0.78), ("+3", 0.89), ("+6", 1)]
            for (label, at) in scale {
                context.draw(Text(label).font(.system(size: 4)).foregroundColor(print.opacity(0.8)),
                             at: CGPoint(x: left + at * (right - left), y: 2.5))
            }
            let segments = 20
            let gap = 1.0
            let w = (right - left - gap * Double(segments - 1)) / Double(segments)
            for row in 0..<2 {
                let y = 6.5 + Double(row) * 5.5
                context.draw(Text(row == 0 ? "L" : "R").font(.system(size: 4)).foregroundColor(print),
                             at: CGPoint(x: 3, y: y + 1.8))
                for i in 0..<segments {
                    // A segment lights once the level reaches its middle.
                    let lit = (Double(i) + 0.5) / Double(segments) <= levels[row]
                    let hot = Double(i) >= 0.78 * Double(segments)
                    let base = hot ? Skin.rgb(255, 40, 30) : Skin.rgb(255, 120, 70)
                    let rect = CGRect(x: left + Double(i) * (w + gap), y: y, width: w, height: 3.6)
                    context.fill(Path(rect), with: .color(lit ? base : base.opacity(0.1)))
                }
            }
            // The red 0 dB line.
            let zero = left + 0.78 * (right - left) - gap
            context.fill(Path(CGRect(x: zero, y: 5.5, width: 0.6, height: 12)), with: .color(.red.opacity(0.7)))
        }
        .frame(height: 19)
    }
}
