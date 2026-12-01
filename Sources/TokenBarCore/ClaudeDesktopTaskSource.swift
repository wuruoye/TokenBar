import Foundation

enum ClaudeShownSession: Equatable, Sendable {
    case unknown
    case none
    case session(String)
}

struct ClaudeSessionSnapshot: Equatable, Sendable {
    let completedTurns: Int
    let lastFocusedAt: Int64
    let isArchived: Bool
    let modifiedAt: Date
    let title: String?
    let workspacePath: String?
    let cliSessionID: String?
    let lastActivityAt: Date?
    /// When the session last started or finished a turn.
    let lastTurnEdgeAt: Date?
    /// Claude is still setting up a new session, such as creating its
    /// worktree, and has not started its first turn or written a transcript.
    var startingSince: Date? = nil
}

extension DesktopUnreadTaskReader {
    private struct ClaudeSessionRecord: Decodable {
        struct PendingStart: Decodable {
            let since: Int64?
        }

        let completedTurns: Int?
        let lastFocusedAt: Int64?
        let lastActivityAt: Int64?
        let lastTurnEdgeAt: Int64?
        let isArchived: Bool?
        let title: String?
        let cwd: String?
        let cliSessionId: String?
        let pendingFirstStart: PendingStart?
    }

    private var claudeLocalStorageDirectory: URL {
        self.claudeSupportDirectory
            .appendingPathComponent("Local Storage", isDirectory: true)
            .appendingPathComponent("leveldb", isDirectory: true)
    }

    /// Claude Desktop keeps its sidebar unread state in the claude.ai renderer's
    /// localStorage entry `epitaxy-unread-v1`. Chromium commits localStorage to disk
    /// in batches, so this set can trail the app by more than a minute.
    func claudeUnreadStore() -> Set<String> {
        let storageKey = Array("_https://claude.ai".utf8) + [0, 1] + Array("epitaxy-unread-v1".utf8)
        guard let raw = LevelDBSnapshotReader.latestValue(
            forKey: storageKey,
            in: self.claudeLocalStorageDirectory),
              let json = Self.chromiumLocalStorageString(raw),
              let object = try? JSONSerialization.jsonObject(with: Data(json.utf8)) as? [String: Any],
              let state = object["state"] as? [String: Any]
        else {
            return []
        }

        var sessionIDs = Set<String>()
        for field in ["unreadIds", "explicitUnreadIds"] {
            for case let id as String in state[field] as? [Any] ?? [] {
                sessionIDs.insert(id)
            }
        }
        return sessionIDs
    }

    /// When Chromium last committed localStorage. Each commit appends every
    /// change the renderer made so far to the LevelDB write-ahead log, while
    /// compactions only write tables, and claude.ai is the only origin there.
    func claudeStoreCommittedAt() -> Date {
        let logs = (try? FileManager.default.contentsOfDirectory(
            at: self.claudeLocalStorageDirectory,
            includingPropertiesForKeys: [.contentModificationDateKey],
            options: [.skipsHiddenFiles])) ?? []
        return logs
            .filter { $0.pathExtension == "log" }
            .compactMap { try? $0.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate }
            .max() ?? .distantPast
    }

    /// Claude Desktop logs the session its window shows, or `null` while it
    /// shows something else, such as a new session or Settings. The sidebar
    /// keeps a session read when a turn finishes there.
    func claudeShownSession() -> ClaudeShownSession {
        let marker = Data("LocalSessions.setFocusedSession: sessionId=".utf8)
        guard let handle = try? FileHandle(forReadingFrom: self.claudeMainLog) else { return .unknown }
        defer { try? handle.close() }
        guard let end = try? handle.seekToEnd() else { return .unknown }
        let tailLength: UInt64 = 256 << 10
        guard (try? handle.seek(toOffset: end > tailLength ? end - tailLength : 0)) != nil,
              let tail = try? handle.readToEnd(),
              let range = tail.range(of: marker, options: .backwards)
        else {
            return .unknown
        }
        let value = tail[range.upperBound...].prefix { byte in
            byte != 0x0A && byte != 0x0D && byte != 0x20 && byte != 0x2C
        }
        guard let id = String(data: Data(value), encoding: .utf8), !id.isEmpty else { return .unknown }
        return id == "null" ? .none : .session(id)
    }

    /// The sessions Claude Desktop's window showed, oldest first, from the end
    /// of its log, which notes each change to the second.
    func claudeFocusChanges() -> [DesktopFocusChange]? {
        let marker = Data("LocalSessions.setFocusedSession: sessionId=".utf8)
        guard let handle = try? FileHandle(forReadingFrom: self.claudeMainLog) else { return nil }
        defer { try? handle.close() }
        guard let end = try? handle.seekToEnd() else { return nil }
        let tailLength: UInt64 = 256 << 10
        guard (try? handle.seek(toOffset: end > tailLength ? end - tailLength : 0)) != nil,
              let tail = try? handle.readToEnd()
        else {
            return nil
        }
        return tail.split(separator: 0x0A).compactMap { line -> DesktopFocusChange? in
            guard let range = line.range(of: marker),
                  let at = Self.claudeLogDate(line.prefix(19))
            else {
                return nil
            }
            let value = line[range.upperBound...].prefix { byte in
                byte != 0x0D && byte != 0x20 && byte != 0x2C
            }
            guard let id = String(data: Data(value), encoding: .utf8), !id.isEmpty else { return nil }
            return DesktopFocusChange(sessionID: id == "null" ? nil : id, at: at)
        }
    }

    /// `yyyy-MM-dd HH:mm:ss` in local time.
    private static func claudeLogDate(_ text: Data.SubSequence) -> Date? {
        let fields = String(decoding: text, as: UTF8.self)
            .split(whereSeparator: { $0 == "-" || $0 == " " || $0 == ":" })
            .compactMap { Int($0) }
        guard fields.count == 6 else { return nil }
        return Calendar.current.date(from: DateComponents(
            year: fields[0], month: fields[1], day: fields[2],
            hour: fields[3], minute: fields[4], second: fields[5]))
    }

    /// Chromium prefixes localStorage values with 0 for UTF-16LE or 1 for Latin-1.
    private static func chromiumLocalStorageString(_ raw: [UInt8]) -> String? {
        guard let format = raw.first else { return nil }
        let payload = Data(raw.dropFirst())
        switch format {
        case 0:
            return String(data: payload, encoding: .utf16LittleEndian)
        case 1:
            return String(data: payload, encoding: .isoLatin1)
        default:
            return nil
        }
    }

    /// Claude Desktop rewrites a session record as soon as a turn finishes or the
    /// session is shown. Only records whose modification date changed are decoded.
    func claudeSessions(
        reusing known: [String: ClaudeSessionSnapshot]) -> [String: ClaudeSessionSnapshot]
    {
        let root = self.claudeSupportDirectory
            .appendingPathComponent("claude-code-sessions", isDirectory: true)
        var sessions: [String: ClaudeSessionSnapshot] = [:]
        for directory in Self.subdirectories(of: root).flatMap({ Self.subdirectories(of: $0) }) {
            let files = (try? FileManager.default.contentsOfDirectory(
                at: directory,
                includingPropertiesForKeys: [.contentModificationDateKey],
                options: [.skipsHiddenFiles])) ?? []
            for file in files where file.pathExtension == "json" {
                let id = file.deletingPathExtension().lastPathComponent
                guard let modifiedAt = try? file.resourceValues(
                    forKeys: [.contentModificationDateKey]).contentModificationDate
                else {
                    continue
                }
                if let existing = sessions[id], existing.modifiedAt >= modifiedAt {
                    continue
                }
                if let cached = known[id], cached.modifiedAt == modifiedAt {
                    sessions[id] = cached
                } else if let data = try? Data(contentsOf: file),
                          let record = try? JSONDecoder().decode(ClaudeSessionRecord.self, from: data)
                {
                    sessions[id] = ClaudeSessionSnapshot(
                        completedTurns: record.completedTurns ?? 0,
                        lastFocusedAt: record.lastFocusedAt ?? 0,
                        isArchived: record.isArchived == true,
                        modifiedAt: modifiedAt,
                        title: record.title.flatMap(DesktopUnreadTurnReader.flattened),
                        workspacePath: record.cwd,
                        cliSessionID: record.cliSessionId,
                        lastActivityAt: record.lastActivityAt.map {
                            Date(timeIntervalSince1970: TimeInterval($0) / 1000)
                        },
                        lastTurnEdgeAt: record.lastTurnEdgeAt.map {
                            Date(timeIntervalSince1970: TimeInterval($0) / 1000)
                        },
                        startingSince: record.pendingFirstStart.map {
                            $0.since.map { Date(timeIntervalSince1970: TimeInterval($0) / 1000) } ?? modifiedAt
                        })
                }
            }
        }
        return sessions
    }

    private static func subdirectories(of url: URL) -> [URL] {
        let children = (try? FileManager.default.contentsOfDirectory(
            at: url,
            includingPropertiesForKeys: [.isDirectoryKey],
            options: [.skipsHiddenFiles])) ?? []
        return children.filter {
            (try? $0.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) == true
        }
    }
}

/// Combines Claude's lagging unread store with the session records the app writes
/// immediately. Like the Claude sidebar, a finished turn in a session other than
/// the one the window shows counts as unread, and showing a session counts as
/// read. Each guess lasts until the store agrees, Chromium commits the store after
/// the event, or it expires.
struct ClaudeUnreadTracker {
    struct Override: Codable, Equatable {
        var isUnread: Bool
        var since: Date
        /// For a turn the transcript shows ended: the turns Claude had recorded
        /// then. Claude records the turn and updates its store only after the
        /// session's stop hooks run, so until then the store cannot overrule it.
        var recordedTurns: Int?
        /// The turn ended in the session Claude's window showed while another
        /// app was in front. Claude counts that as read, so the session stays
        /// unread until Claude comes to the front on it or the user opens it.
        var untilSeen: Bool?
    }

    /// The parts of a session record whose changes are read or unread events.
    struct Progress: Codable, Equatable {
        var completedTurns: Int
        var lastFocusedAt: Int64
    }

    /// Kept across launches, so a guess the store has not caught up with and a
    /// turn that finished while TokenBar was not running still count.
    struct State: Codable, Equatable {
        var progress: [String: Progress] = [:]
        var overrides: [String: Override] = [:]
    }

    /// A commit this long after an event already includes it.
    static let storeCommitMargin: TimeInterval = 2
    /// Chromium can hold localStorage commits back for over a minute; this only
    /// bounds a guess the store never confirms or replaces.
    static let overrideLifetime: TimeInterval = 600

    private(set) var sessions: [String: ClaudeSessionSnapshot] = [:]
    private(set) var state: State
    private var hasBaseline: Bool
    /// Sessions whose turn waits for the user. Claude neither records such a
    /// turn nor marks the session unread, so a guess about one holds while it
    /// waits.
    private var waiting: Set<String> = []

    init(restoring state: State? = nil) {
        self.state = state ?? State()
        self.hasBaseline = state != nil
    }

    var nextExpiry: Date? {
        self.state.overrides
            .filter { !self.waiting.contains($0.key) && $0.value.untilSeen != true }
            .values.map { $0.since.addingTimeInterval(Self.overrideLifetime) }.min()
    }

    mutating func update(
        store: Set<String>,
        storeCommittedAt: Date,
        sessions: [String: ClaudeSessionSnapshot],
        finishedTurns: Set<String> = [],
        waiting: Set<String> = [],
        isClaudeActive: Bool = true,
        shownSession: () -> ClaudeShownSession,
        now: Date) -> Set<String>
    {
        if self.hasBaseline {
            self.recordEvents(
                in: sessions,
                finishedTurns: finishedTurns,
                isClaudeActive: isClaudeActive,
                shownSession: shownSession,
                now: now)
        }
        if isClaudeActive,
           self.state.overrides.values.contains(where: { $0.untilSeen == true }),
           case let .session(id) = shownSession(),
           self.state.overrides[id]?.untilSeen == true
        {
            self.state.overrides[id] = Override(isUnread: false, since: now)
        }
        self.sessions = sessions
        self.state.progress = sessions.mapValues {
            Progress(completedTurns: $0.completedTurns, lastFocusedAt: $0.lastFocusedAt)
        }
        self.hasBaseline = true
        self.waiting = waiting

        let overrides = self.state.overrides.filter { id, override in
            if override.untilSeen == true {
                return sessions[id] != nil
            }
            guard override.isUnread != store.contains(id) else { return false }
            if waiting.contains(id) {
                return true
            }
            guard now < override.since.addingTimeInterval(Self.overrideLifetime) else { return false }
            if let recordedTurns = override.recordedTurns,
               (sessions[id]?.completedTurns ?? .max) <= recordedTurns
            {
                return true
            }
            return storeCommittedAt <= override.since.addingTimeInterval(Self.storeCommitMargin)
        }
        self.state.overrides = overrides
        return store.union(overrides.keys).union(waiting).filter { id in
            guard let session = sessions[id], !session.isArchived else { return false }
            if waiting.contains(id) {
                return true
            }
            return overrides[id]?.isUnread ?? store.contains(id)
        }
    }

    private mutating func recordEvents(
        in sessions: [String: ClaudeSessionSnapshot],
        finishedTurns: Set<String>,
        isClaudeActive: Bool,
        shownSession: () -> ClaudeShownSession,
        now: Date)
    {
        let completedTurn = sessions.contains { id, session in
            session.completedTurns > (self.state.progress[id]?.completedTurns ?? .max)
        }
        let shownID: String? = switch completedTurn || !finishedTurns.isEmpty ? shownSession() : .unknown {
        case let .session(id): id
        case .none: nil
        case .unknown:
            sessions
                .filter { !$0.value.isArchived }
                .max { $0.value.lastFocusedAt < $1.value.lastFocusedAt }?
                .key
        }
        for (id, session) in sessions {
            guard let previous = self.state.progress[id] else { continue }
            if session.lastFocusedAt > previous.lastFocusedAt {
                self.state.overrides[id] = Override(
                    isUnread: false,
                    since: Date(timeIntervalSince1970: TimeInterval(session.lastFocusedAt) / 1000))
            }
            let isUnseen = id == shownID && !isClaudeActive
            if session.completedTurns > previous.completedTurns {
                self.state.overrides[id] = Override(
                    isUnread: id != shownID || isUnseen,
                    since: session.modifiedAt,
                    untilSeen: isUnseen ? true : nil)
            } else if finishedTurns.contains(id) {
                self.state.overrides[id] = Override(
                    isUnread: id != shownID || isUnseen,
                    since: now,
                    recordedTurns: session.completedTurns,
                    untilSeen: isUnseen ? true : nil)
            }
        }
    }
}

final class ClaudeDesktopTaskSource: DesktopPlatformTaskSource, @unchecked Sendable {
    let platform = TokenPlatform.claude

    private let queue: DispatchQueue
    private let reader: DesktopUnreadTaskReader
    private let turns: DesktopUnreadTurnReader
    private let stateURL: URL?
    private let publish: DesktopPlatformPublish
    private let publishRunning: DesktopPlatformPublishRunning
    private let publishHiddenFromRecent: DesktopPlatformPublishHidden
    private let publishPinnedAssistant: DesktopPlatformPublishPinnedAssistant
    private let publishAssistantTasks: DesktopPlatformPublishAssistantTasks

    private let backgroundTasks = ClaudeBackgroundTaskReader()
    private let activities = ClaudeActivityReader()
    private var tracker = ClaudeUnreadTracker()
    private var savedTrackerState: ClaudeUnreadTracker.State?
    private var hasRestoredTracker = false
    private var prefixes: [String] = []
    private var assistantStatePrefix: String?
    private var assistantGatePath: String?
    private var assistantCache: AntigravityAssistantStateCache?
    private var activeAssistantID: String?
    private var runningIDs: Set<String> = []
    private var backgroundIDs: Set<String> = []
    private var waiting: [String: String] = [:]
    private var isAppActive = true
    private var launch: DesktopUnreadTaskReader.ClaudeLaunch?

    private var generation: UInt64 = 0
    private var isEnabled = false
    private var appendRecountScheduled = false
    private var rereadScheduled = false
    private var recountScheduledAt: Date?

    private lazy var transcripts = AppendedFileWatcher(queue: self.queue) { [weak self] in
        self?.scheduleAppendRecount()
    }

    init(
        queue: DispatchQueue,
        reader: DesktopUnreadTaskReader,
        turns: DesktopUnreadTurnReader,
        stateURL: URL?,
        publish: @escaping DesktopPlatformPublish,
        publishRunning: @escaping DesktopPlatformPublishRunning,
        publishHiddenFromRecent: @escaping DesktopPlatformPublishHidden = { _, _ in },
        publishPinnedAssistant: @escaping DesktopPlatformPublishPinnedAssistant = { _, _ in },
        publishAssistantTasks: @escaping DesktopPlatformPublishAssistantTasks = { _, _ in })
    {
        self.queue = queue
        self.reader = reader
        self.turns = turns
        self.stateURL = stateURL
        self.publish = publish
        self.publishRunning = publishRunning
        self.publishHiddenFromRecent = publishHiddenFromRecent
        self.publishPinnedAssistant = publishPinnedAssistant
        self.publishAssistantTasks = publishAssistantTasks
    }

    func start() {
        self.isEnabled = true
        self.restoreTrackerIfNeeded()
        self.recountFull()
    }

    func stopWatching() {
        self.isEnabled = false
        self.generation &+= 1
        self.appendRecountScheduled = false
        self.rereadScheduled = false
        self.recountScheduledAt = nil
        self.transcripts.watch([])
        self.backgroundTasks.forget(except: [])
        self.activities.forget(except: [])
        self.assistantCache = nil
        self.activeAssistantID = nil
        self.publishPinnedAssistant(.claude, nil)
        self.publishAssistantTasks(.claude, [])
        self.runningIDs = []
        self.backgroundIDs = []
        self.waiting = [:]
    }

    func watchRoots() -> [String] {
        guard let root = DesktopUnreadTaskWatcher.canonicalPath(self.reader.claudeSupportDirectory) else {
            self.prefixes = []
            self.assistantStatePrefix = nil
            self.assistantGatePath = nil
            return []
        }
        self.prefixes = [
            root + "/Local Storage/leveldb/",
            root + "/claude-code-sessions/",
        ]
        var roots = [root]
        let assistantDir = self.reader.assistantStateURL.deletingLastPathComponent()
        if let canonicalAssistantDir = DesktopUnreadTaskWatcher.canonicalPath(assistantDir) {
            self.assistantStatePrefix = canonicalAssistantDir + "/"
            if canonicalAssistantDir != root, !canonicalAssistantDir.hasPrefix(root + "/") {
                roots.append(canonicalAssistantDir)
            }
        } else {
            self.assistantStatePrefix = nil
        }
        let gateDir = self.reader.assistantGateURL.deletingLastPathComponent()
        if let canonicalGateDir = DesktopUnreadTaskWatcher.canonicalPath(gateDir) {
            self.assistantGatePath = canonicalGateDir + "/" + self.reader.assistantGateURL.lastPathComponent
            if canonicalGateDir != root,
               !canonicalGateDir.hasPrefix(root + "/"),
               !roots.contains(canonicalGateDir)
            {
                roots.append(canonicalGateDir)
            }
        } else {
            self.assistantGatePath = nil
        }
        return roots
    }

    func matchEvent(path: String) -> DesktopEventMatch {
        if self.prefixes.contains(where: { path.hasPrefix($0) }) {
            return .full
        }
        if let assistantState = self.assistantStatePrefix,
           path.hasPrefix(assistantState) || path == String(assistantState.dropLast())
        {
            return .full
        }
        if let assistantGate = self.assistantGatePath, path == assistantGate {
            return .full
        }
        return .none
    }

    func handleEvent(_ match: DesktopEventMatch) {
        guard self.isEnabled else { return }
        switch match {
        case .none:
            break
        case .runningOnly:
            self.recountRunning()
        case .full:
            self.recountFull()
            self.scheduleReread()
        }
    }

    func handleExternalBackgroundChange() {
        guard self.isEnabled else { return }
        self.recountRunning()
    }

    func recountFull() {
        guard self.isEnabled else { return }
        self.recount(sessions: self.reader.claudeSessions(reusing: self.tracker.sessions))
    }

    func recountPeriodic() {
        self.recountRunning()
    }

    func setAppActive(_ isActive: Bool) {
        guard isActive != self.isAppActive else { return }
        self.isAppActive = isActive
        if isActive, self.isEnabled {
            self.recountFull()
        }
    }

    func markViewed(id: String, at date: Date) {}

    private func scheduleAppendRecount() {
        guard self.isEnabled, !self.appendRecountScheduled else { return }
        self.appendRecountScheduled = true
        let token = self.generation
        self.queue.asyncAfter(deadline: .now() + DesktopUnreadTaskWatcher.appendCoalescingDelay) { [weak self] in
            guard let self, self.isEnabled, self.generation == token else { return }
            self.appendRecountScheduled = false
            self.recountRunning()
        }
    }

    /// A read can land while Chromium is still writing a LevelDB record and
    /// see the previous value, and the next write may be a minute away.
    private func scheduleReread() {
        guard self.isEnabled, !self.rereadScheduled else { return }
        self.rereadScheduled = true
        let token = self.generation
        self.queue.asyncAfter(deadline: .now() + 2) { [weak self] in
            guard let self, self.isEnabled, self.generation == token else { return }
            self.rereadScheduled = false
            self.recountFull()
        }
    }

    private func scheduleExpiryRecount() {
        guard self.isEnabled,
              let expiry = self.tracker.nextExpiry,
              self.recountScheduledAt.map({ expiry < $0 }) ?? true
        else {
            return
        }
        self.recountScheduledAt = expiry
        let token = self.generation
        self.queue.asyncAfter(deadline: .now() + max(0, expiry.timeIntervalSinceNow) + 0.1) { [weak self] in
            guard let self, self.isEnabled, self.generation == token else { return }
            self.recountScheduledAt = nil
            self.recountFull()
        }
    }

    private static func resolveClaudeSessionID(
        rawID: String,
        hostSessionID: String? = nil,
        sessions: [String: ClaudeSessionSnapshot]) -> String?
    {
        if let hostID = hostSessionID, sessions[hostID] != nil {
            return hostID
        }
        if sessions[rawID] != nil {
            return rawID
        }
        if let matched = sessions
            .filter({ $0.value.cliSessionID == rawID })
            .max(by: { a, b in
                (!a.value.isArchived ? 1 : 0, a.value.completedTurns, a.value.lastActivityAt ?? .distantPast)
                    < (!b.value.isArchived ? 1 : 0, b.value.completedTurns, b.value.lastActivityAt ?? .distantPast)
            })
        {
            return matched.key
        }
        return hostSessionID
    }

    private func recount(sessions: [String: ClaudeSessionSnapshot]) {
        let now = Date()
        let (running, waiting, watchedTranscripts) = self.runningTasks(sessions, now: now)
        let waitingIDs = Set(waiting.keys)
        var ids = self.tracker.update(
            store: self.reader.claudeUnreadStore(),
            storeCommittedAt: self.reader.claudeStoreCommittedAt(),
            sessions: sessions,
            finishedTurns: self.finishedTurns(
                running: running,
                waiting: waitingIDs,
                transcripts: watchedTranscripts),
            waiting: waitingIDs,
            isClaudeActive: self.isAppActive,
            shownSession: self.reader.claudeShownSession,
            now: now)
        let assistantState = self.reader.antigravityAssistantState(reusing: &self.assistantCache, now: now)
        let assistantID: String? = if assistantState.provider == .claude, let rawID = assistantState.sessionID {
            Self.resolveClaudeSessionID(
                rawID: rawID,
                hostSessionID: assistantState.hostSessionID,
                sessions: sessions)
        } else {
            nil
        }
        if assistantID != self.activeAssistantID {
            NSLog(
                "[DesktopTasks] Claude assistant session changed: previous=%@ current=%@",
                self.activeAssistantID ?? "none",
                assistantID ?? "none")
            self.activeAssistantID = assistantID
        }
        if let assistantID {
            ids.remove(assistantID)
        }
        let pinnedAssistant: DesktopPinnedAssistant? = assistantID.map { id in
            let session = sessions[id]
            let runningTask = running.first { $0.id == id }
            let isLive = runningTask != nil && runningTask?.isInterrupted != true
            let lastFocusedDate = session.map {
                Date(timeIntervalSince1970: TimeInterval($0.lastFocusedAt) / 1000.0)
            } ?? .distantPast
            let hasUnseenNotice = if let noticeAt = assistantState.pendingNoticeAt,
                                     assistantState.pendingNoticeTitle != nil
            {
                noticeAt > lastFocusedDate.addingTimeInterval(1)
            } else {
                false
            }
            let noticeDetail: String? = if hasUnseenNotice {
                assistantState.pendingNoticeDetail ?? session?.cliSessionID.flatMap {
                    self.turns.claudeTurn(
                        cliSessionID: $0,
                        workspacePath: session?.workspacePath,
                        activeAt: session?.lastActivityAt,
                        projectsDirectory: self.reader.claudeProjectsDirectory).reply
                }
            } else {
                nil
            }
            return DesktopPinnedAssistant(
                platform: .claude,
                id: id,
                title: assistantState.title ?? session?.title ?? "Claude助手",
                workspacePath: session?.workspacePath,
                isRunning: isLive,
                isInBackground: isLive && runningTask?.isInBackground == true,
                startedAt: isLive ? runningTask?.startedAt : nil,
                activity: isLive ? runningTask?.activity : nil,
                unreadNotice: hasUnseenNotice ? assistantState.pendingNoticeTitle : nil,
                unreadDetail: noticeDetail,
                unreadNoticeAt: hasUnseenNotice ? assistantState.pendingNoticeAt : nil,
                lastPatrolLabel: DesktopUnreadTaskReader.formatPatrolBadge(assistantState.lastPatrolAt, now: now))
        }
        let assistantTasks = assistantID != nil
            ? DesktopUnreadTaskReader.buildAssistantManagedTasks(
                assistantState.tasks,
                sessionHints: assistantState.sessionHints)
            { targetPlatform, originID in
                guard targetPlatform == .claude,
                      let resolvedID = Self.resolveClaudeSessionID(rawID: originID, sessions: sessions),
                      let s = sessions[resolvedID]
                else {
                    return nil
                }
                return (resolvedID, s.title, s.workspacePath)
            }
            : []
        let hiddenIDs: Set<String> = assistantID.map { [$0] } ?? []
        let watchedPaths = Set(watchedTranscripts.values.map(\.path))
        self.transcripts.watch(watchedPaths)
        self.backgroundTasks.forget(except: watchedPaths)
        self.activities.forget(except: watchedPaths)
        self.runningIDs = Set(running.map(\.id))
        self.backgroundIDs = Set(running.filter(\.isInBackground).map(\.id))
        self.waiting = waiting
        self.publishHiddenFromRecent(.claude, hiddenIDs)
        self.publishPinnedAssistant(.claude, pinnedAssistant)
        self.publishAssistantTasks(.claude, assistantTasks)
        self.publish(
            .claude,
            self.unreadTasks(ids, waiting: waiting, sessions: sessions),
            Set(sessions.filter { !$0.value.isArchived && !hiddenIDs.contains($0.key) }.keys),
            nil)
        self.publishRunning(.claude, running.filter { !hiddenIDs.contains($0.id) })
        self.saveTracker()
        self.scheduleExpiryRecount()
    }

    private func recountRunning() {
        guard self.isEnabled else { return }
        let sessions = self.tracker.sessions
        if self.activeAssistantID != nil {
            self.recount(sessions: sessions)
            return
        }
        let (running, waiting, watchedTranscripts) = self.runningTasks(sessions, now: Date())
        guard self.finishedTurns(
            running: running,
            waiting: Set(waiting.keys),
            transcripts: watchedTranscripts).isEmpty,
            waiting == self.waiting
        else {
            self.recount(sessions: sessions)
            return
        }
        self.runningIDs = Set(running.map(\.id))
        self.backgroundIDs = Set(running.filter(\.isInBackground).map(\.id))
        self.publishRunning(.claude, running)
    }

    private func finishedTurns(
        running: [DesktopRunningTask],
        waiting: Set<String>,
        transcripts: [String: URL]) -> Set<String>
    {
        self.runningIDs
            .subtracting(running.map(\.id))
            .subtracting(waiting)
            .filter { transcripts[$0] != nil }
    }

    private func runningTasks(
        _ sessions: [String: ClaudeSessionSnapshot],
        now: Date) -> (tasks: [DesktopRunningTask], waiting: [String: String], transcripts: [String: URL])
    {
        var waiting: [String: String] = [:]
        var watchedTranscripts: [String: URL] = [:]
        let externalBackground = ExternalBackgroundTaskReader(directory: self.reader.backgroundTasksDirectory)
            .tasks(platform: TokenPlatform.claude.rawValue, now: now)
        lazy var claudeLaunchedAt: Date? = {
            self.launch = self.reader.claudeLaunch(reusing: self.launch)
            return self.launch?.startedAt
        }()
        let tasks = sessions.compactMap { id, session -> DesktopRunningTask? in
            if let startingSince = session.startingSince {
                guard !session.isArchived, claudeLaunchedAt != nil else { return nil }
                return DesktopRunningTask(
                    platform: .claude,
                    id: id,
                    title: session.title,
                    startedAt: startingSince,
                    activity: "Starting")
            }
            guard !session.isArchived else { return nil }
            let externalTask = externalBackground[id].map { task in
                DesktopRunningTask(
                    platform: .claude,
                    id: id,
                    title: session.title ?? task.name,
                    startedAt: task.startedAt,
                    activity: task.activity,
                    isInBackground: true,
                    isInterrupted: task.isInterrupted)
            }
            guard let edge = session.lastTurnEdgeAt ?? session.lastActivityAt,
                  now.timeIntervalSince(edge) < 6 * 60 * 60 || self.backgroundIDs.contains(id) || externalTask != nil,
                  let transcript = session.cliSessionID.flatMap({
                      self.turns.claudeTranscriptURL(
                          cliSessionID: $0,
                          workspacePath: session.workspacePath,
                          activeAt: session.lastActivityAt,
                          projectsDirectory: self.reader.claudeProjectsDirectory)
                  }),
                  let attributes = try? FileManager.default.attributesOfItem(atPath: transcript.path),
                  let size = (attributes[.size] as? NSNumber)?.uint64Value,
                  let activeAt = attributes[.modificationDate] as? Date,
                  now.timeIntervalSince(activeAt) < DesktopRunningTaskLiveness.quietLimit
                      || self.waiting[id] != nil
                      || self.backgroundIDs.contains(id)
            else {
                return externalTask
            }
            watchedTranscripts[id] = transcript
            switch self.turns.claudeTurnState(transcript: transcript, size: size, modifiedAt: activeAt) {
            case .running:
                return DesktopRunningTask(
                    platform: .claude,
                    id: id,
                    title: session.title,
                    startedAt: session.lastTurnEdgeAt,
                    activity: self.activities.activity(in: transcript, size: size))
            case let .waitingForUser(question):
                waiting[id] = question
                return externalTask
            case .ended:
                if let claudeLaunchedAt,
                   let background = self.backgroundTasks.runningTasks(
                       in: transcript,
                       size: size,
                       after: claudeLaunchedAt)
                {
                    let combinedStartedAt = externalTask?.startedAt.map { min($0, background.startedAt) }
                        ?? background.startedAt
                    let activities = [background.activity, externalTask?.activity].compactMap { $0 }
                    return DesktopRunningTask(
                        platform: .claude,
                        id: id,
                        title: session.title,
                        startedAt: combinedStartedAt,
                        activity: activities.isEmpty ? nil : activities.joined(separator: " · "),
                        isInBackground: true)
                }
                return externalTask
            }
        }.sorted {
            ($0.startedAt ?? .distantPast, $0.id) > ($1.startedAt ?? .distantPast, $1.id)
        }
        return (tasks, waiting, watchedTranscripts)
    }

    private func unreadTasks(
        _ ids: Set<String>,
        waiting: [String: String],
        sessions: [String: ClaudeSessionSnapshot]) -> [DesktopUnreadTask]
    {
        ids.compactMap { id -> DesktopUnreadTask? in
            guard let session = sessions[id] else { return nil }
            let turn = session.cliSessionID.map {
                self.turns.claudeTurn(
                    cliSessionID: $0,
                    workspacePath: session.workspacePath,
                    activeAt: session.lastActivityAt,
                    projectsDirectory: self.reader.claudeProjectsDirectory)
            }
            return DesktopUnreadTask(
                platform: .claude,
                id: id,
                title: session.title,
                prompt: turn?.prompt,
                reply: turn?.reply,
                askQuestion: waiting[id],
                turnDuration: turn?.duration,
                workspacePath: session.workspacePath,
                updatedAt: session.lastActivityAt ?? session.modifiedAt)
        }.sorted {
            ($0.updatedAt ?? .distantPast, $0.id) > ($1.updatedAt ?? .distantPast, $1.id)
        }
    }

    private func restoreTrackerIfNeeded() {
        guard !self.hasRestoredTracker else { return }
        self.hasRestoredTracker = true
        guard let url = self.stateURL,
              let data = try? Data(contentsOf: url),
              let state = try? JSONDecoder().decode(ClaudeUnreadTracker.State.self, from: data)
        else {
            return
        }
        self.tracker = ClaudeUnreadTracker(restoring: state)
        self.savedTrackerState = state
    }

    private func saveTracker() {
        guard let url = self.stateURL,
              self.tracker.state != self.savedTrackerState
        else {
            return
        }
        do {
            try FileManager.default.createDirectory(
                at: url.deletingLastPathComponent(),
                withIntermediateDirectories: true)
            try JSONEncoder().encode(self.tracker.state).write(to: url, options: [.atomic])
            self.savedTrackerState = self.tracker.state
        } catch {
            NSLog("TokenBar could not save the Claude unread state: %@", String(describing: error))
        }
    }
}
