import Foundation

/// A local reminder emitted when an unfinished Antigravity conversation with a
/// large prompt cache (`>= 100k` tokens) is approaching its ~1-hour cache expiry.
public struct DesktopCacheExpiryAlert: Equatable, Identifiable, Sendable {
    public let platform: TokenPlatform
    public let id: String
    public let title: String
    public let workspacePath: String?
    public let promptTokens: Int
    public let idleMinutes: Int
    public let approxRemainingMinutes: Int
    public let lastTurnAtMillis: Int64
    public let reasons: [String]

    public init(
        platform: TokenPlatform = .antigravity,
        id: String,
        title: String,
        workspacePath: String?,
        promptTokens: Int,
        idleMinutes: Int,
        approxRemainingMinutes: Int,
        lastTurnAtMillis: Int64,
        reasons: [String])
    {
        self.platform = platform
        self.id = id
        self.title = title
        self.workspacePath = workspacePath
        self.promptTokens = promptTokens
        self.idleMinutes = idleMinutes
        self.approxRemainingMinutes = approxRemainingMinutes
        self.lastTurnAtMillis = lastTurnAtMillis
        self.reasons = reasons
    }
}

typealias DesktopPlatformPublishCacheExpiry = @Sendable ([DesktopCacheExpiryAlert]) -> Void

final class AntigravityCacheExpiryScanner {
    static let minPromptTokens = 100_000
    static let minIdleMinutes = 45
    static let maxIdleMinutes = 58
    static let scanThrottleSeconds: TimeInterval = 55
    static let retentionMillis: Int64 = 7 * 24 * 60 * 60 * 1_000
    private static let maxTailBytes: UInt64 = 512 * 1_024
    private static let activeStartMinutes = 9 * 60 + 30
    private static let activeEndMinutes = 22 * 60 + 30

    private struct PersistedState: Codable {
        var schemaVersion = 1
        var notified: [String: Int64] = [:]
    }

    struct TranscriptSignals: Equatable {
        let size: UInt64
        let transcriptModifiedAt: Date
        let lastTurnAt: Date?
        let lastPromptTokens: Int
        let humanTurnCount: Int
        let lastHumanInput: String?
        let waitingQuestion: Bool
        let editedSinceCommit: Bool
        let lastTurnRanGitPush: Bool
        let touchedFiles: [String]
    }

    private let stateURL: URL?
    private let antigravityHome: URL
    private let brainRootPath: String
    private var hasLoadedState = false
    private var notified: [String: Int64] = [:]
    private var inFlight: [String: (turnMillis: Int64, sentAt: Date)] = [:]
    private var signalCache: [String: TranscriptSignals] = [:]
    private var lastScanAt: Date?

    init(stateURL: URL?, antigravityHome: URL) {
        self.stateURL = stateURL
        self.antigravityHome = antigravityHome
        let rawBrain = antigravityHome.appendingPathComponent("brain", isDirectory: true)
        self.brainRootPath = Self.normalizedPath(rawBrain.path)
    }

    func resetThrottle() {
        self.lastScanAt = nil
    }

    func markNotified(id: String, lastTurnAtMillis: Int64, now: Date = Date()) {
        self.loadStateIfNeeded()
        self.inFlight.removeValue(forKey: id)
        let previous = self.notified[id] ?? 0
        guard lastTurnAtMillis > previous else { return }
        self.notified[id] = lastTurnAtMillis
        self.saveState(now: now)
        NSLog(
            "[CacheExpiry] Recorded notified turn: session=%@ turnMillis=%lld",
            id,
            lastTurnAtMillis)
    }

    func clearInFlight(id: String) {
        self.inFlight.removeValue(forKey: id)
    }

    static func isWithinActiveWindow(_ date: Date, calendar: Calendar = .current) -> Bool {
        let parts = calendar.dateComponents([.hour, .minute], from: date)
        let hour = parts.hour ?? 0
        let minute = parts.minute ?? 0
        let total = hour * 60 + minute
        return total >= Self.activeStartMinutes && total < Self.activeEndMinutes
    }

    func scanIfDue(
        sessions: [String: AntigravitySessionSnapshot],
        activeRunningIDs: Set<String>,
        unreadIDs: Set<String>,
        waitingIDs: Set<String>,
        shownSessionID: String?,
        isAppActive: Bool,
        assistantID: String?,
        liveAssistantTasks: [AntigravityRawAssistantTask],
        sessionHints: [String: String],
        watchedOrQueuedIDs: Set<String>,
        archiveOnStopIDs: Set<String>,
        legacyNotified: [String: Int64],
        now: Date,
        force: Bool = false) -> [DesktopCacheExpiryAlert]
    {
        if !force, let last = self.lastScanAt, now.timeIntervalSince(last) < Self.scanThrottleSeconds {
            return []
        }
        self.lastScanAt = now
        guard Self.isWithinActiveWindow(now) else { return [] }
        self.loadStateIfNeeded()
        self.expireStaleInFlight(now: now)

        let runningBgOrigins = Set(
            liveAssistantTasks
                .filter { $0.provider == "antigravity" }
                .compactMap(\.originSessionID))
        var repoDirtyCache: [String: Set<String>?] = [:]
        var keepCachedIDs = Set<String>()
        var alerts: [DesktopCacheExpiryAlert] = []

        for (id, session) in sessions {
            guard Self.isCandidateSessionEligible(
                id: id,
                session: session,
                activeRunningIDs: activeRunningIDs,
                shownSessionID: shownSessionID,
                isAppActive: isAppActive,
                assistantID: assistantID,
                runningBgOrigins: runningBgOrigins,
                archiveOnStopIDs: archiveOnStopIDs,
                now: now)
            else {
                continue
            }
            guard let signals = self.transcriptSignals(conversationID: id, now: now) else {
                continue
            }
            keepCachedIDs.insert(id)

            let lastTurnAt = signals.lastTurnAt ?? session.lastModifiedAt ?? signals.transcriptModifiedAt
            let idleMinutes = max(0, Int(floor(now.timeIntervalSince(lastTurnAt) / 60)))
            guard signals.lastPromptTokens >= Self.minPromptTokens,
                  (Self.minIdleMinutes ... Self.maxIdleMinutes).contains(idleMinutes)
            else {
                continue
            }

            let lastTurnMillis = Int64((lastTurnAt.timeIntervalSince1970 * 1_000).rounded())
            let inFlightMillis = self.inFlight[id]?.turnMillis ?? 0
            let notifiedMillis = max(self.notified[id] ?? 0, legacyNotified[id] ?? 0, inFlightMillis)
            guard notifiedMillis < lastTurnMillis else { continue }

            let reasons = Self.classifyUnfinishedReasons(
                id: id,
                signals: signals,
                unreadIDs: unreadIDs,
                waitingIDs: waitingIDs,
                watchedOrQueuedIDs: watchedOrQueuedIDs,
                repoDirtyCache: &repoDirtyCache)
            guard !reasons.isEmpty else { continue }

            let fallbackHint = sessionHints["antigravity/\(id)"]
            let title = Self.resolvedTitle(
                session: session,
                fallbackHint: fallbackHint,
                lastHumanInput: signals.lastHumanInput,
                id: id)
            self.inFlight[id] = (lastTurnMillis, now)
            NSLog(
                "[CacheExpiry] Eligible session detected: session=%@ tokens=%d idle=%dm reasons=%@",
                id,
                signals.lastPromptTokens,
                idleMinutes,
                reasons.joined(separator: ","))
            alerts.append(DesktopCacheExpiryAlert(
                platform: .antigravity,
                id: id,
                title: title,
                workspacePath: session.workspacePath,
                promptTokens: signals.lastPromptTokens,
                idleMinutes: idleMinutes,
                approxRemainingMinutes: max(1, 60 - idleMinutes),
                lastTurnAtMillis: lastTurnMillis,
                reasons: reasons))
        }

        if self.signalCache.count > 64 {
            self.signalCache = self.signalCache.filter { keepCachedIDs.contains($0.key) }
        }
        return alerts.sorted { ($0.idleMinutes, $0.promptTokens) > ($1.idleMinutes, $1.promptTokens) }
    }

    private static func isCandidateSessionEligible(
        id: String,
        session: AntigravitySessionSnapshot,
        activeRunningIDs: Set<String>,
        shownSessionID: String?,
        isAppActive: Bool,
        assistantID: String?,
        runningBgOrigins: Set<String>,
        archiveOnStopIDs: Set<String>,
        now: Date) -> Bool
    {
        guard !session.isArchived, !session.isKilled else { return false }
        guard session.parentConversationID == nil else { return false }
        guard id != assistantID else { return false }
        guard !activeRunningIDs.contains(id) else { return false }
        guard !runningBgOrigins.contains(id), !archiveOnStopIDs.contains(id) else { return false }
        if isAppActive, shownSessionID == id {
            return false
        }
        if let modifiedAt = session.lastModifiedAt, now.timeIntervalSince(modifiedAt) > 4 * 60 * 60 {
            return false
        }
        return true
    }

    private static func resolvedTitle(
        session: AntigravitySessionSnapshot,
        fallbackHint: String?,
        lastHumanInput: String?,
        id: String) -> String
    {
        for candidate in [session.title, fallbackHint, session.preview, lastHumanInput] {
            if let text = candidate?.trimmingCharacters(in: .whitespacesAndNewlines), !text.isEmpty {
                return text
            }
        }
        return String(id.prefix(8))
    }

    private static func classifyUnfinishedReasons(
        id: String,
        signals: TranscriptSignals,
        unreadIDs: Set<String>,
        waitingIDs: Set<String>,
        watchedOrQueuedIDs: Set<String>,
        repoDirtyCache: inout [String: Set<String>?]) -> [String]
    {
        var reasons: [String] = []
        if unreadIDs.contains(id) {
            reasons.append("unread")
        }
        if signals.waitingQuestion || waitingIDs.contains(id) {
            reasons.append("waiting_question")
        }
        if watchedOrQueuedIDs.contains(id) {
            reasons.append("watched_or_queued")
        }
        if signals.editedSinceCommit,
           Self.hasDirtyTouchedFiles(signals.touchedFiles, repoDirtyCache: &repoDirtyCache)
        {
            reasons.append("uncommitted_changes")
        }
        if signals.humanTurnCount >= 2, !signals.lastTurnRanGitPush {
            reasons.append("multi_turn_active")
        }
        return reasons
    }

    private func transcriptSignals(conversationID: String, now: Date) -> TranscriptSignals? {
        guard ExternalBackgroundTaskReader.isSafeThreadID(conversationID) else { return nil }
        let url = self.antigravityHome
            .appendingPathComponent("brain", isDirectory: true)
            .appendingPathComponent(conversationID, isDirectory: true)
            .appendingPathComponent(".system_generated/logs/transcript.jsonl", isDirectory: false)
        guard let attributes = try? FileManager.default.attributesOfItem(atPath: url.path),
              let size = (attributes[.size] as? NSNumber)?.uint64Value,
              let modifiedAt = attributes[.modificationDate] as? Date,
              size > 0
        else {
            return nil
        }
        let age = now.timeIntervalSince(modifiedAt)
        let minScanSeconds = TimeInterval((Self.minIdleMinutes - 3) * 60)
        let maxScanSeconds = TimeInterval((Self.maxIdleMinutes + 17) * 60)
        guard age >= minScanSeconds, age <= maxScanSeconds else {
            return nil
        }
        if let cached = self.signalCache[conversationID],
           cached.size == size,
           cached.transcriptModifiedAt == modifiedAt
        {
            return cached
        }
        guard let parsed = Self.parseTranscriptTail(
            at: url,
            size: size,
            modifiedAt: modifiedAt,
            brainRootPath: self.brainRootPath)
        else {
            return nil
        }
        self.signalCache[conversationID] = parsed
        return parsed
    }

    static func parseTranscriptTail(
        at url: URL,
        size: UInt64,
        modifiedAt: Date,
        brainRootPath: String) -> TranscriptSignals?
    {
        guard let handle = try? FileHandle(forReadingFrom: url) else { return nil }
        defer { try? handle.close() }
        let offset = size > Self.maxTailBytes ? size - Self.maxTailBytes : 0
        if offset > 0 {
            try? handle.seek(toOffset: offset)
        }
        guard let data = try? handle.readToEnd(), !data.isEmpty else { return nil }
        let slice: Substring = if offset > 0, let nl = data.firstIndex(of: 0x0A) {
            Substring(String(decoding: data[data.index(after: nl)...], as: UTF8.self))
        } else {
            Substring(String(decoding: data, as: UTF8.self))
        }

        var humanTurnCount = 0
        var lastHumanInput: String?
        var lastTurnAt: Date?
        var lastPromptTokens = 0
        var waitingQuestion = false
        var editedSinceCommit = false
        var lastTurnRanGitPush = false
        var touchedFiles = Set<String>()

        for rawLine in slice.split(separator: "\n", omittingEmptySubsequences: true) {
            guard rawLine.contains("USER_INPUT") || rawLine.contains("PLANNER_RESPONSE") else { continue }
            guard let lineData = String(rawLine).data(using: .utf8),
                  let row = (try? JSONSerialization.jsonObject(with: lineData)) as? [String: Any],
                  let type = row["type"] as? String
            else {
                continue
            }
            if type == "USER_INPUT" {
                waitingQuestion = false
                let content = row["content"] as? String ?? ""
                guard !Self.isSyntheticAssistantInput(content) else { continue }
                lastTurnRanGitPush = false
                if let cleaned = Self.cleanUserText(content) {
                    humanTurnCount += 1
                    lastHumanInput = cleaned
                }
                continue
            }
            guard type == "PLANNER_RESPONSE" else { continue }
            waitingQuestion = false
            if let tsRaw = (row["timestamp"] as? String) ?? (row["created_at"] as? String),
               let parsedDate = ExternalBackgroundTaskReader.date(tsRaw)
            {
                lastTurnAt = parsedDate
            }
            let promptTokens = Self.intValue(row["input_tokens"])
                + Self.intValue(row["cache_read_tokens"])
                + Self.intValue(row["cache_creation_tokens"])
            if promptTokens > 0 {
                lastPromptTokens = promptTokens
            }
            guard let toolCalls = row["tool_calls"] as? [[String: Any]] else { continue }
            for call in toolCalls {
                Self.applyToolCall(
                    call,
                    brainRootPath: brainRootPath,
                    waitingQuestion: &waitingQuestion,
                    editedSinceCommit: &editedSinceCommit,
                    lastTurnRanGitPush: &lastTurnRanGitPush,
                    touchedFiles: &touchedFiles)
            }
        }

        return TranscriptSignals(
            size: size,
            transcriptModifiedAt: modifiedAt,
            lastTurnAt: lastTurnAt,
            lastPromptTokens: lastPromptTokens,
            humanTurnCount: humanTurnCount,
            lastHumanInput: lastHumanInput,
            waitingQuestion: waitingQuestion,
            editedSinceCommit: editedSinceCommit,
            lastTurnRanGitPush: lastTurnRanGitPush,
            touchedFiles: Array(touchedFiles))
    }

    private static func applyToolCall(
        _ call: [String: Any],
        brainRootPath: String,
        waitingQuestion: inout Bool,
        editedSinceCommit: inout Bool,
        lastTurnRanGitPush: inout Bool,
        touchedFiles: inout Set<String>)
    {
        let name = (call["name"] as? String) ?? ""
        if name == "ask_question" {
            waitingQuestion = true
            return
        }
        guard let args = Self.toolArguments(call) else { return }
        if name == "edit_file" || name == "write_file" || name == "multi_edit" {
            if name == "write_file", Self.requestsArtifactFeedback(args["ArtifactMetadata"]) {
                waitingQuestion = true
            }
            let rawPath = Self.unquotedString(args["Path"]) ?? Self.unquotedString(args["TargetFile"])
            guard let rawPath, !rawPath.isEmpty else { return }
            let normalized = Self.normalizedPath(rawPath)
            guard !Self.isSubpath(normalized, of: brainRootPath) else { return }
            touchedFiles.insert(normalized)
            editedSinceCommit = true
            return
        }
        if name == "run_command", let cmd = Self.unquotedString(args["CommandLine"]) {
            if cmd.contains(#/\bgit\b[^\n;&|]*\bcommit\b/#) {
                editedSinceCommit = false
            }
            if cmd.contains(#/\bgit\b[^\n;&|]*\bpush\b/#) {
                lastTurnRanGitPush = true
            }
        }
    }

    private static func toolArguments(_ call: [String: Any]) -> [String: Any]? {
        if let dict = call["args"] as? [String: Any] {
            return dict
        }
        guard let json = call["argumentsJson"] as? String,
              let data = json.data(using: .utf8)
        else {
            return nil
        }
        return (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
    }

    private static func requestsArtifactFeedback(_ metadata: Any?) -> Bool {
        if let dict = metadata as? [String: Any] {
            return (dict["RequestFeedback"] as? Bool) == true
        }
        if let text = metadata as? String {
            return text.contains("RequestFeedback")
        }
        return false
    }

    private static func unquotedString(_ value: Any?) -> String? {
        guard let raw = (value as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
              !raw.isEmpty
        else {
            return nil
        }
        if raw.hasPrefix("\""), raw.hasSuffix("\""), raw.count >= 2,
           let data = raw.data(using: .utf8),
           let decoded = try? JSONDecoder().decode(String.self, from: data)
        {
            return decoded.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        return raw
    }

    private static func isSyntheticAssistantInput(_ text: String) -> Bool {
        text.contains("<agy-assistant-guidance")
            || text.contains("<agy-assistant-event")
            || text.contains("<agy-assistant-model-sync")
            || text.contains("<agy-assistant-bg-callback")
            || text.contains("<agy-assistant-scheduled-report")
            || text.contains("<agent-adapter-system-message")
    }

    private static func cleanUserText(_ raw: String) -> String? {
        let stripped = raw.replacing(
            #/<agy-assistant-context-ref\b[^>]*>[\s\S]*?<\/agy-assistant-context-ref>/#,
            with: "")
        if let match = stripped.firstMatch(of: #/<USER_REQUEST>\s*([\s\S]*?)\s*<\/USER_REQUEST>/#) {
            return DesktopUnreadTurnReader.flattened(String(match.output.1))
        }
        if let match = stripped.firstMatch(
            of: #/<agent-adapter-cross-session-message[^>]*>\s*([\s\S]*?)\s*<\/agent-adapter-cross-session-message>/#)
        {
            return DesktopUnreadTurnReader.flattened(String(match.output.1))
        }
        let plain = stripped.replacing(
            #/<(?:ADDITIONAL_METADATA|USER_SETTINGS_CHANGE)>[\s\S]*?<\/(?:ADDITIONAL_METADATA|USER_SETTINGS_CHANGE)>/#,
            with: "")
        return DesktopUnreadTurnReader.flattened(plain)
    }

    private static func intValue(_ value: Any?) -> Int {
        if let number = value as? NSNumber { return number.intValue }
        if let text = value as? String, let parsed = Int(text) { return parsed }
        return 0
    }

    private static func hasDirtyTouchedFiles(
        _ touchedFiles: [String],
        repoDirtyCache: inout [String: Set<String>?]) -> Bool
    {
        guard !touchedFiles.isEmpty else { return false }
        let touchedSet = Set(touchedFiles.map(Self.normalizedPath))
        for file in touchedSet {
            guard let dirtyPaths = Self.dirtyPathsForFile(file, cache: &repoDirtyCache) else { continue }
            if dirtyPaths.contains(file) {
                return true
            }
        }
        return false
    }

    private static func dirtyPathsForFile(
        _ filePath: String,
        cache: inout [String: Set<String>?]) -> Set<String>?
    {
        var probeURL = URL(fileURLWithPath: filePath)
        var isDir: ObjCBool = false
        if !FileManager.default.fileExists(atPath: probeURL.path, isDirectory: &isDir) || !isDir.boolValue {
            probeURL = probeURL.deletingLastPathComponent()
        }
        guard FileManager.default.fileExists(atPath: probeURL.path, isDirectory: &isDir), isDir.boolValue else {
            return nil
        }
        let dirKey = Self.normalizedPath(probeURL.path)
        if let cached = cache[dirKey] {
            return cached
        }
        guard let topOut = Self.runGit(in: dirKey, arguments: ["rev-parse", "--show-toplevel"]),
              !topOut.isEmpty
        else {
            cache[dirKey] = .some(nil)
            return nil
        }
        let repoRoot = Self.normalizedPath(topOut.trimmingCharacters(in: .whitespacesAndNewlines))
        if let cachedRepo = cache[repoRoot] {
            cache[dirKey] = cachedRepo
            return cachedRepo
        }
        guard let statusOut = Self.runGit(
            in: repoRoot,
            arguments: ["--no-optional-locks", "status", "--porcelain=v1", "-z", "-uall"])
        else {
            cache[repoRoot] = .some(nil)
            cache[dirKey] = .some(nil)
            return nil
        }
        let dirty = Self.parsePorcelainZeroPaths(statusOut, repoRoot: repoRoot)
        cache[repoRoot] = .some(dirty)
        cache[dirKey] = .some(dirty)
        return dirty
    }

    static func parsePorcelainZeroPaths(_ output: String, repoRoot: String) -> Set<String> {
        let tokens = output.split(separator: "\0", omittingEmptySubsequences: true)
        var dirty = Set<String>()
        var skipNextRenameSource = false
        for token in tokens {
            if skipNextRenameSource {
                skipNextRenameSource = false
                continue
            }
            guard token.count > 3 else { continue }
            let statusX = token[token.startIndex]
            let statusY = token[token.index(after: token.startIndex)]
            let relStart = token.index(token.startIndex, offsetBy: 3)
            let relPath = String(token[relStart...])
            let full = URL(fileURLWithPath: repoRoot).appendingPathComponent(relPath).path
            dirty.insert(Self.normalizedPath(full))
            if statusX == "R" || statusX == "C" || statusY == "R" || statusY == "C" {
                skipNextRenameSource = true
            }
        }
        return dirty
    }

    private static func runGit(in directory: String, arguments: [String]) -> String? {
        let process = Process()
        let output = Pipe()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/git")
        process.arguments = ["-C", directory] + arguments
        process.standardOutput = output
        process.standardError = FileHandle.nullDevice
        var env = ProcessInfo.processInfo.environment
        env["GIT_OPTIONAL_LOCKS"] = "0"
        process.environment = env
        guard (try? process.run()) != nil else { return nil }
        let data = output.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        guard process.terminationStatus == 0 else { return nil }
        return String(decoding: data, as: UTF8.self)
    }

    private static func normalizedPath(_ path: String) -> String {
        if let resolved = DesktopUnreadTaskWatcher.canonicalPath(URL(fileURLWithPath: path)) {
            return resolved
        }
        return URL(fileURLWithPath: path).standardizedFileURL.path
    }

    private static func isSubpath(_ path: String, of root: String) -> Bool {
        path == root || path.hasPrefix(root + "/")
    }

    private func expireStaleInFlight(now: Date) {
        self.inFlight = self.inFlight.filter { _, entry in
            now.timeIntervalSince(entry.sentAt) < 120
        }
    }

    private func loadStateIfNeeded() {
        guard !self.hasLoadedState else { return }
        self.hasLoadedState = true
        guard let url = self.stateURL,
              let data = try? Data(contentsOf: url),
              let decoded = try? JSONDecoder().decode(PersistedState.self, from: data)
        else {
            return
        }
        self.notified = decoded.notified
    }

    private func saveState(now: Date) {
        let cutoffMillis = Int64((now.timeIntervalSince1970 * 1_000).rounded()) - Self.retentionMillis
        self.notified = self.notified.filter { $0.value >= cutoffMillis }
        guard let url = self.stateURL else { return }
        let dir = url.deletingLastPathComponent()
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let payload = PersistedState(schemaVersion: 1, notified: self.notified)
        guard let data = try? JSONEncoder().encode(payload) else { return }
        try? data.write(to: url, options: .atomic)
    }
}
