import Foundation
import SQLite3

struct AntigravityAnnotation: Equatable, Sendable {
    let modifiedAt: Date
    let title: String?
    let lastUserViewSeconds: Int64?
    let lastUserViewMillis: Int64?
    let lastUserViewAt: Date?
    let markedAsUnread: Bool
    let isArchived: Bool
    let sideQuestionCascadeIDs: [String]
    let sideQuestionTitles: [String: String]
}

struct AntigravitySubagentInfo: Equatable, Sendable {
    let modifiedAt: Date
    let typeName: String?
    let role: String?
    let isKilled: Bool
}

struct AntigravitySwarmMember: Equatable, Sendable {
    let name: String
    let conversationID: String?
    let role: String?
    let wakeMode: String?
    let lastReadSeq: Int64
    let lastNudgedSeq: Int64
    let isKilled: Bool
}

struct AntigravitySwarmRoster: Equatable, Sendable {
    let modifiedAt: Date
    let title: String?
    let members: [AntigravitySwarmMember]
}

struct AntigravityDelegatedChild: Equatable, Sendable {
    enum Kind: String, Equatable, Sendable {
        case browser
        case subagent
        case swarmWorker
    }

    let conversationID: String?
    let kind: Kind
    /// Member name for swarm workers, or role / agentName / title for subagents.
    let label: String?
    let lastModifiedAt: Date?
    let startedAt: Date?
}

struct AntigravityDelegationSummary: Equatable, Sendable {
    let isSwarm: Bool
    let totalSwarmWorkers: Int
    let activeChildren: [AntigravityDelegatedChild]
    let startedAt: Date?
    let lastModifiedAt: Date?
}

struct AntigravitySessionSnapshot: Equatable, Sendable {
    let id: String
    var parentConversationID: String? = nil
    let title: String?
    let preview: String?
    let workspacePath: String?
    let lastModifiedAt: Date?
    let lastModifiedSeconds: Int64
    let lastUserInputAt: Date?
    var lastUserInputStepIndex: Int? = nil
    let lastUserViewAt: Date?
    let lastUserViewSeconds: Int64?
    var lastUserViewMillis: Int64? = nil
    var annotationModifiedAt: Date? = nil
    let hasAnnotation: Bool
    let markedAsUnread: Bool
    let isArchived: Bool
    let isKilled: Bool
    let hasActiveRunStatus: Bool
    let notFullyIdle: Bool
    /// Active non-auxiliary delegation (`browser`, `research`/`self` subagent, or `swarm` workers).
    var delegation: AntigravityDelegationSummary? = nil
    /// Whether any descendant (including auxiliary `monitor`/`narrator`) has active status or `notFullyIdle`.
    var hasAnyActiveChild = false

    var hasActiveDelegation: Bool {
        guard let delegation = self.delegation else { return false }
        return !delegation.activeChildren.isEmpty
    }

    func focusAt(includingInput: Bool) -> Date? {
        let viewAt = self.lastUserViewAt ?? .distantPast
        let inputAt = includingInput ? (self.lastUserInputAt ?? .distantPast) : .distantPast
        let latest = max(viewAt, inputAt)
        return latest > .distantPast ? latest : nil
    }

    func focusMillis(includingInput: Bool) -> Int64 {
        let viewMillis = self.lastUserViewMillis
            ?? self.lastUserViewAt.map { Int64(($0.timeIntervalSince1970 * 1_000).rounded()) }
            ?? 0
        guard includingInput else { return viewMillis }
        let inputMillis = self.lastUserInputAt.map { Int64(($0.timeIntervalSince1970 * 1_000).rounded()) } ?? 0
        return max(viewMillis, inputMillis)
    }
}

private struct AntigravityStepDatabaseSnapshot: Equatable {
    struct FileSignature: Equatable {
        let dbModifiedAt: Date?
        let dbSize: UInt64?
        let walModifiedAt: Date?
        let walSize: UInt64?
    }

    let signature: FileSignature
    let runningIndices: Set<Int>
    let statusesByIndex: [Int: Int64]
    let maxIndex: Int
    let lastStatus: Int64?
}

private final class AntigravityStepDatabaseCache: @unchecked Sendable {
    private let lock = NSLock()
    private var entries: [String: AntigravityStepDatabaseSnapshot] = [:]

    func snapshot(at databaseURL: URL, load: (AntigravityStepDatabaseSnapshot.FileSignature) -> AntigravityStepDatabaseSnapshot?) -> AntigravityStepDatabaseSnapshot? {
        let fm = FileManager.default
        guard fm.fileExists(atPath: databaseURL.path) else {
            self.remove(path: databaseURL.path)
            return nil
        }
        let dbAttrs = try? fm.attributesOfItem(atPath: databaseURL.path)
        let walAttrs = try? fm.attributesOfItem(atPath: databaseURL.path + "-wal")
        let signature = AntigravityStepDatabaseSnapshot.FileSignature(
            dbModifiedAt: dbAttrs?[.modificationDate] as? Date,
            dbSize: (dbAttrs?[.size] as? NSNumber)?.uint64Value,
            walModifiedAt: walAttrs?[.modificationDate] as? Date,
            walSize: (walAttrs?[.size] as? NSNumber)?.uint64Value)

        self.lock.lock()
        if let cached = self.entries[databaseURL.path], cached.signature == signature {
            self.lock.unlock()
            return cached
        }
        self.lock.unlock()

        guard let loaded = load(signature) else { return nil }
        self.lock.lock()
        if self.entries.count > 256 {
            self.entries.removeAll(keepingCapacity: true)
        }
        self.entries[databaseURL.path] = loaded
        self.lock.unlock()
        return loaded
    }

    private func remove(path: String) {
        self.lock.lock()
        self.entries.removeValue(forKey: path)
        self.lock.unlock()
    }
}

private struct AntigravitySideQuestionTranscriptSnapshot: Equatable {
    let modifiedAt: Date
    let size: UInt64
    let hasUserTurn: Bool
    let lastUserInputAt: Date?
    let lastUserInputStepIndex: Int?
    let lastTurnAt: Date?
    let hasPendingModelTurn: Bool
}

private final class AntigravitySideQuestionTranscriptCache: @unchecked Sendable {
    private static let maxTailBytes: UInt64 = 4 * 1024 * 1024
    private let lock = NSLock()
    private var entries: [String: AntigravitySideQuestionTranscriptSnapshot] = [:]

    func snapshot(at transcriptURL: URL) -> AntigravitySideQuestionTranscriptSnapshot? {
        let fm = FileManager.default
        guard let attrs = try? fm.attributesOfItem(atPath: transcriptURL.path),
              let modifiedAt = attrs[.modificationDate] as? Date,
              let size = (attrs[.size] as? NSNumber)?.uint64Value,
              size > 0
        else {
            self.remove(path: transcriptURL.path)
            return nil
        }

        self.lock.lock()
        if let cached = self.entries[transcriptURL.path],
           cached.modifiedAt == modifiedAt,
           cached.size == size
        {
            self.lock.unlock()
            return cached
        }
        self.lock.unlock()

        let loaded = Self.parse(at: transcriptURL, modifiedAt: modifiedAt, size: size)
        self.lock.lock()
        if self.entries.count > 256 {
            self.entries.removeAll(keepingCapacity: true)
        }
        self.entries[transcriptURL.path] = loaded
        self.lock.unlock()
        return loaded
    }

    private static func parse(
        at url: URL,
        modifiedAt: Date,
        size: UInt64) -> AntigravitySideQuestionTranscriptSnapshot
    {
        guard let handle = try? FileHandle(forReadingFrom: url) else {
            return AntigravitySideQuestionTranscriptSnapshot(
                modifiedAt: modifiedAt,
                size: size,
                hasUserTurn: false,
                lastUserInputAt: nil,
                lastUserInputStepIndex: nil,
                lastTurnAt: modifiedAt,
                hasPendingModelTurn: false)
        }
        defer { try? handle.close() }
        var skipFirstPartialLine = false
        if size > Self.maxTailBytes {
            try? handle.seek(toOffset: size - Self.maxTailBytes)
            skipFirstPartialLine = true
        }
        let data = (try? handle.readToEnd()) ?? Data()
        let text = String(decoding: data, as: UTF8.self)
        var lines = text.split(separator: "\n", omittingEmptySubsequences: true)[...]
        if skipFirstPartialLine, !lines.isEmpty {
            lines = lines.dropFirst()
        }

        var hasUserTurn = false
        var lastUserInputAt: Date?
        var lastUserInputStepIndex: Int?
        var lastTurnAt: Date?
        var hasPendingModelTurn = false

        for line in lines {
            guard line.contains("\"USER_INPUT\"")
                || line.contains("\"PLANNER_RESPONSE\"")
                || line.contains("\"GENERIC\"")
            else {
                continue
            }
            guard let lineData = line.data(using: .utf8),
                  let object = try? JSONSerialization.jsonObject(with: lineData) as? [String: Any]
            else {
                continue
            }
            let type = object["type"] as? String ?? ""
            let source = object["source"] as? String ?? ""
            let ts = DesktopUnreadTurnReader.antigravityTimestamp(object)
            switch (type, source) {
            case ("USER_INPUT", "USER_EXPLICIT"):
                guard DesktopUnreadTurnReader.antigravityHumanText(object["content"] as? String) != nil else {
                    continue
                }
                hasUserTurn = true
                lastUserInputAt = ts ?? lastUserInputAt
                if let step = (object["step_index"] as? NSNumber)?.intValue, step > 0 {
                    lastUserInputStepIndex = step
                }
                if let ts {
                    lastTurnAt = ts
                }
                hasPendingModelTurn = true
            case ("GENERIC", "MODEL"):
                if let ts {
                    lastTurnAt = ts
                }
                hasPendingModelTurn = true
            case ("PLANNER_RESPONSE", "MODEL"):
                if let ts {
                    lastTurnAt = ts
                }
                let status = (object["status"] as? String)?.uppercased() ?? ""
                let calls = object["tool_calls"] as? [[String: Any]] ?? []
                hasPendingModelTurn = status == "RUNNING" || status == "PENDING" || !calls.isEmpty
            default:
                continue
            }
        }

        return AntigravitySideQuestionTranscriptSnapshot(
            modifiedAt: modifiedAt,
            size: size,
            hasUserTurn: hasUserTurn,
            lastUserInputAt: lastUserInputAt,
            lastUserInputStepIndex: lastUserInputStepIndex,
            lastTurnAt: lastTurnAt ?? modifiedAt,
            hasPendingModelTurn: hasPendingModelTurn)
    }

    private func remove(path: String) {
        self.lock.lock()
        self.entries.removeValue(forKey: path)
        self.lock.unlock()
    }
}

extension DesktopUnreadTaskReader {
    private static let antigravityStepCache = AntigravityStepDatabaseCache()
    private static let antigravitySideTranscriptCache = AntigravitySideQuestionTranscriptCache()

    func antigravityTranscriptURL(conversationID: String) -> URL? {
        guard !conversationID.isEmpty,
              !conversationID.contains("/"),
              !conversationID.contains("..")
        else {
            return nil
        }
        return self.antigravityHome
            .appendingPathComponent("brain", isDirectory: true)
            .appendingPathComponent(conversationID, isDirectory: true)
            .appendingPathComponent(".system_generated/logs/transcript.jsonl", isDirectory: false)
    }

    func antigravityConversationDatabaseURL(conversationID: String) -> URL? {
        guard !conversationID.isEmpty,
              !conversationID.contains("/"),
              !conversationID.contains("..")
        else {
            return nil
        }
        return self.antigravityHome
            .appendingPathComponent("conversations", isDirectory: true)
            .appendingPathComponent(conversationID + ".db", isDirectory: false)
    }

    func antigravityConversationCreationDate(conversationID: String) -> Date? {
        guard let url = self.antigravityConversationDatabaseURL(conversationID: conversationID),
              let createdAt = (try? url.resourceValues(forKeys: [.creationDateKey]))?.creationDate,
              createdAt.timeIntervalSince1970 > 0
        else {
            return nil
        }
        return createdAt
    }

    private func antigravityStepSnapshot(conversationID: String) -> AntigravityStepDatabaseSnapshot? {
        guard let url = self.antigravityConversationDatabaseURL(conversationID: conversationID) else {
            return nil
        }
        return Self.antigravityStepCache.snapshot(at: url) { signature in
            var database: OpaquePointer?
            defer { sqlite3_close(database) }
            guard Self.openReadonlySQLite(at: url, probeTable: "steps", into: &database) else {
                return nil
            }
            var statement: OpaquePointer?
            defer { sqlite3_finalize(statement) }
            let sql = "SELECT idx, status FROM steps ORDER BY idx ASC"
            guard sqlite3_prepare_v2(database, sql, -1, &statement, nil) == SQLITE_OK else {
                return nil
            }
            var running = Set<Int>()
            var byIndex: [Int: Int64] = [:]
            var maxIdx = -1
            var lastStatus: Int64?
            while sqlite3_step(statement) == SQLITE_ROW {
                let idx = Int(sqlite3_column_int64(statement, 0))
                let status = sqlite3_column_int64(statement, 1)
                byIndex[idx] = status
                if status == 2 {
                    running.insert(idx)
                }
                if idx >= maxIdx {
                    maxIdx = idx
                    lastStatus = status
                }
            }
            return AntigravityStepDatabaseSnapshot(
                signature: signature,
                runningIndices: running,
                statusesByIndex: byIndex,
                maxIndex: maxIdx,
                lastStatus: lastStatus)
        }
    }

    /// Returns the step indices currently marked `RUNNING` (`status == 2`) in
    /// `conversations/<id>.db`, or `nil` when the conversation database cannot
    /// be opened.
    func antigravityRunningStepIndices(conversationID: String) -> Set<Int>? {
        self.antigravityStepSnapshot(conversationID: conversationID)?.runningIndices
    }

    /// Whether any pausing tool step (`stepIndices`), or else the latest step
    /// created after `stepIndex` in `conversations/<id>.db`, is still pending
    /// (`1`), running (`2`), or waiting for the user (`9`).
    func antigravityIsStepWaiting(
        conversationID: String,
        stepIndices: [Int] = [],
        after stepIndex: Int?) -> Bool
    {
        guard let snapshot = self.antigravityStepSnapshot(conversationID: conversationID) else {
            return true
        }
        if !stepIndices.isEmpty {
            var foundCount = 0
            for idx in stepIndices {
                guard let status = snapshot.statusesByIndex[idx] else { continue }
                foundCount += 1
                if status == 1 || status == 2 || status == 9 {
                    return true
                }
            }
            return foundCount < stepIndices.count
        }
        let threshold = stepIndex ?? -1
        guard snapshot.maxIndex > threshold, let status = snapshot.lastStatus else {
            return true
        }
        return status == 1 || status == 2 || status == 9
    }

    /// Whether the last step recorded in `conversations/<id>.db` was cancelled (`6`)
    /// or interrupted (`12`) by the user.
    func antigravityIsLastStepCancelled(conversationID: String) -> Bool {
        guard let status = self.antigravityStepSnapshot(conversationID: conversationID)?.lastStatus else {
            return false
        }
        return status == 6 || status == 12
    }

    static func isAntigravityAuxiliaryOrCoordinator(_ rawName: String?) -> Bool {
        guard let lower = rawName?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(),
              !lower.isEmpty
        else {
            return false
        }
        return lower == "monitor"
            || lower.hasPrefix("monitor-")
            || lower == "narrator"
            || lower.hasPrefix("narrator-")
            || lower == "coordinator"
            || lower.hasPrefix("coordinator-")
    }

    func antigravityAssistantState(
        reusing cache: inout AntigravityAssistantStateCache?,
        now: Date) -> (
            provider: TokenPlatform?,
            sessionID: String?,
            hostSessionID: String?,
            title: String?,
            pendingNoticeTitle: String?,
            pendingNoticeDetail: String?,
            pendingNoticeAt: Date?,
            lastPatrolAt: Date?,
            tasks: [AntigravityRawAssistantTask],
            sessionHints: [String: String],
            watchedOrQueuedIDs: Set<String>,
            archiveOnStopIDs: Set<String>,
            legacyCacheNotified: [String: Int64]
        )
    {
        let candidateURL: URL? = if FileManager.default.fileExists(atPath: self.assistantStateURL.path) {
            self.assistantStateURL
        } else if FileManager.default.fileExists(atPath: self.assistantGateURL.path) {
            self.assistantGateURL
        } else {
            nil
        }
        guard let url = candidateURL else {
            cache = nil
            return (nil, nil, nil, nil, nil, nil, nil, nil, [], [:], [], [], [:])
        }
        let attributes = try? FileManager.default.attributesOfItem(atPath: url.path)
        let modifiedAt = attributes?[.modificationDate] as? Date
        let size = (attributes?[.size] as? NSNumber)?.uint64Value
        let state: AntigravityAssistantStateCache
        if let cached = cache,
           cached.path == url.path,
           cached.modifiedAt == modifiedAt,
           cached.size == size
        {
            state = cached
        } else {
            let parsed = Self.parseAntigravityAssistantState(at: url)
            state = AntigravityAssistantStateCache(
                path: url.path,
                modifiedAt: modifiedAt,
                size: size,
                provider: parsed.provider,
                sessionID: parsed.sessionID,
                hostSessionID: parsed.hostSessionID,
                title: parsed.title,
                pendingNoticeTitle: parsed.pendingNoticeTitle,
                pendingNoticeDetail: parsed.pendingNoticeDetail,
                pendingNoticeAt: parsed.pendingNoticeAt,
                lastPatrolAt: parsed.lastPatrolAt,
                rawTasks: parsed.rawTasks,
                sessionHints: parsed.sessionHints,
                watchedOrQueuedIDs: parsed.watchedOrQueuedIDs,
                archiveOnStopIDs: parsed.archiveOnStopIDs,
                legacyCacheNotified: parsed.legacyCacheNotified)
            cache = state
        }
        let liveTasks = (state.provider != nil && state.sessionID != nil)
            ? Self.liveAntigravityAssistantTasks(state.rawTasks, now: now)
            : []
        return (
            state.provider,
            state.sessionID,
            state.hostSessionID,
            state.title,
            state.pendingNoticeTitle,
            state.pendingNoticeDetail,
            state.pendingNoticeAt,
            state.lastPatrolAt,
            liveTasks,
            state.sessionHints,
            state.watchedOrQueuedIDs,
            state.archiveOnStopIDs,
            state.legacyCacheNotified)
    }

    static func formatPatrolBadge(_ lastPatrolAt: Date?, now: Date) -> String? {
        guard let at = lastPatrolAt else { return nil }
        let elapsed = now.timeIntervalSince(at)
        guard elapsed >= -60, elapsed <= 18 * 60 * 60 else { return nil }
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.dateFormat = "HH:mm"
        return "\(formatter.string(from: at)) 已巡检"
    }

    static func buildAssistantManagedTasks(
        _ tasks: [AntigravityRawAssistantTask],
        sessionHints: [String: String],
        resolveOrigin: (TokenPlatform, String) -> (id: String, title: String?, workspacePath: String?)?)
        -> [DesktopAssistantManagedTask]
    {
        tasks.map { task in
            let targetPlatform = TokenPlatform(rawValue: task.provider)
            let resolvedOrigin = task.originSessionID.flatMap { resolveOrigin(targetPlatform, $0) }
            let effectiveOriginID = resolvedOrigin?.id ?? task.originSessionID
            let originTitle = resolvedOrigin?.title
                ?? task.originSessionID.flatMap { sessionHints["\(task.provider)/\($0)"] }
            let workspacePath = task.cwd ?? resolvedOrigin?.workspacePath
            let workspaceName = workspacePath.map { URL(fileURLWithPath: $0).lastPathComponent }
            let cleanActivity = Self.strippingAssistantPrefix("助手托管 · ", from: task.activity)
            let customNote = cleanActivity.flatMap { $0 == task.name ? nil : $0 }
            let detailParts = [customNote, originTitle ?? workspaceName].compactMap { $0 }
            return DesktopAssistantManagedTask(
                id: task.id,
                platform: targetPlatform,
                originSessionID: effectiveOriginID,
                originSessionTitle: originTitle,
                name: task.name,
                detail: detailParts.isEmpty ? nil : detailParts.joined(separator: " · "),
                workspacePath: workspacePath,
                logPath: task.logPath,
                startedAt: task.startedAt)
        }
    }

    static func strippingAssistantPrefix(_ prefix: String, from value: String?) -> String? {
        guard let trimmed = value?.trimmingCharacters(in: .whitespacesAndNewlines),
              !trimmed.isEmpty
        else {
            return nil
        }
        if trimmed.hasPrefix(prefix) {
            let rest = String(trimmed.dropFirst(prefix.count)).trimmingCharacters(in: .whitespacesAndNewlines)
            return rest.isEmpty ? nil : rest
        }
        return trimmed
    }

    private static func parseAntigravityAssistantState(at url: URL) -> (
        provider: TokenPlatform?,
        sessionID: String?,
        hostSessionID: String?,
        title: String?,
        pendingNoticeTitle: String?,
        pendingNoticeDetail: String?,
        pendingNoticeAt: Date?,
        lastPatrolAt: Date?,
        rawTasks: [AntigravityRawAssistantTask],
        sessionHints: [String: String],
        watchedOrQueuedIDs: Set<String>,
        archiveOnStopIDs: Set<String>,
        legacyCacheNotified: [String: Int64]
    ) {
        guard let data = try? Data(contentsOf: url),
              data.count <= 1_024 * 1_024,
              let root = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
        else {
            return (nil, nil, nil, nil, nil, nil, nil, nil, [], [:], [], [], [:])
        }
        var assistantProvider: TokenPlatform?
        var sessionID: String?
        var hostSessionID: String?
        var assistantTitle: String?
        var pendingNoticeTitle: String?
        var pendingNoticeDetail: String?
        var pendingNoticeAt: Date?
        var lastPatrolAt: Date?
        if let patrol = root["patrol"] as? [String: Any],
           let rawLastRun = patrol["lastRunAt"] as? String
        {
            lastPatrolAt = Self.antigravitySQLiteDate(rawLastRun)
        }
        if let assistant = root["assistant"] as? [String: Any],
           (assistant["enabled"] as? Bool) == true
        {
            let rawProvider = (assistant["provider"] as? String)?
                .trimmingCharacters(in: .whitespacesAndNewlines)
                .lowercased()
            let parsedPlatform: TokenPlatform? = switch rawProvider {
            case nil, "", "antigravity":
                .antigravity
            case "claude":
                .claude
            default:
                nil
            }
            if let parsedPlatform,
               let rawID = (assistant["sessionId"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
               ExternalBackgroundTaskReader.isSafeThreadID(rawID)
            {
                assistantProvider = parsedPlatform
                sessionID = rawID
                let rawHostID = (assistant["hostSessionId"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
                if let rawHostID, ExternalBackgroundTaskReader.isSafeThreadID(rawHostID) {
                    hostSessionID = rawHostID
                }
                assistantTitle = (assistant["title"] as? String).flatMap(DesktopUnreadTurnReader.flattened)
                if let notice = assistant["pendingNotice"] as? [String: Any],
                   let nTitle = (notice["title"] as? String).flatMap(DesktopUnreadTurnReader.flattened),
                   let updatedAtMs = (notice["updatedAtMs"] as? NSNumber)?.doubleValue,
                   updatedAtMs > 0
                {
                    pendingNoticeTitle = nTitle
                    pendingNoticeAt = Date(timeIntervalSince1970: updatedAtMs / 1000.0)
                    let explicitDetail = (notice["detail"] as? String).flatMap(DesktopUnreadTurnReader.replySummary)
                    if let explicitDetail {
                        pendingNoticeDetail = explicitDetail
                    } else if let src = notice["source"] as? String,
                              let reports = root["scheduledReports"] as? [String: Any],
                              let rep = reports[src] as? [String: Any],
                              let content = rep["content"] as? String
                    {
                        pendingNoticeDetail = DesktopUnreadTurnReader.replySummary(content)
                    }
                }
            }
        }

        var sessionHints: [String: String] = [:]
        var watchedOrQueuedIDs = Set<String>()
        var archiveOnStopIDs = Set<String>()
        if let managedSessions = root["sessions"] as? [String: Any] {
            for (key, value) in managedSessions {
                guard let record = value as? [String: Any] else { continue }
                let hint = (record["goal"] as? String).flatMap(DesktopUnreadTurnReader.replySummary)
                    ?? (record["projectName"] as? String).flatMap(DesktopUnreadTurnReader.flattened)
                    ?? (record["title"] as? String).flatMap(DesktopUnreadTurnReader.flattened)
                if let hint {
                    sessionHints[key] = hint
                }
                let sid = ((record["sessionId"] as? String)
                    ?? (key.hasPrefix("antigravity/") ? String(key.dropFirst("antigravity/".count)) : nil))?
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                let provider = ((record["provider"] as? String) ?? "antigravity")
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                    .lowercased()
                guard provider == "antigravity", let sid, ExternalBackgroundTaskReader.isSafeThreadID(sid) else {
                    continue
                }
                if (record["archiveOnStop"] as? Bool) == true {
                    archiveOnStopIDs.insert(sid)
                }
                let hasQueued = (record["queuedDispatches"] as? [Any])?.isEmpty == false
                if (record["watched"] as? Bool) == true || hasQueued {
                    watchedOrQueuedIDs.insert(sid)
                }
            }
        }

        var legacyCacheNotified: [String: Int64] = [:]
        if let cacheWatch = root["cacheWatch"] as? [String: Any],
           let notified = cacheWatch["notified"] as? [String: Any]
        {
            for (sid, rawVal) in notified where ExternalBackgroundTaskReader.isSafeThreadID(sid) {
                if let num = rawVal as? NSNumber, num.int64Value > 0 {
                    legacyCacheNotified[sid] = num.int64Value
                }
            }
        }

        var rawTasks: [AntigravityRawAssistantTask] = []
        if assistantProvider != nil, sessionID != nil, let backgroundTasks = root["backgroundTasks"] as? [String: Any] {
            for (fallbackID, value) in backgroundTasks {
                guard let item = value as? [String: Any] else { continue }
                let status = (item["status"] as? String)?
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                    .lowercased() ?? ""
                guard status == "starting" || status == "running" else { continue }
                let taskID = ((item["taskId"] as? String) ?? fallbackID)
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                guard !taskID.isEmpty else { continue }
                let name = (item["name"] as? String).flatMap(DesktopUnreadTurnReader.flattened) ?? "后台长任务"
                let provider = ((item["provider"] as? String) ?? "antigravity")
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                    .lowercased()
                let rawOriginID = (item["originSessionId"] as? String)?
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                let originSessionID = rawOriginID.flatMap {
                    ExternalBackgroundTaskReader.isSafeThreadID($0) ? $0 : nil
                }
                let activity = (item["activity"] as? String).flatMap(DesktopUnreadTurnReader.flattened)
                let cwd = (item["cwd"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
                let logPath = (item["logPath"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
                let startedAt = (item["startedAt"] as? String).flatMap(ExternalBackgroundTaskReader.date)
                let workerPID = (item["workerPid"] as? NSNumber)?.int32Value
                let workerSignature = (item["workerSignature"] as? String)?
                    .split(whereSeparator: \.isWhitespace)
                    .joined(separator: " ")
                let jobPID = (item["pid"] as? NSNumber)?.int32Value
                let jobSignature = (item["jobSignature"] as? String)?
                    .split(whereSeparator: \.isWhitespace)
                    .joined(separator: " ")
                rawTasks.append(AntigravityRawAssistantTask(
                    id: taskID,
                    provider: provider.isEmpty ? "antigravity" : provider,
                    originSessionID: originSessionID,
                    name: name,
                    activity: activity,
                    cwd: cwd?.isEmpty == true ? nil : cwd,
                    logPath: logPath?.isEmpty == true ? nil : logPath,
                    status: status,
                    startedAt: startedAt,
                    workerPID: workerPID,
                    workerSignature: workerSignature?.isEmpty == true ? nil : workerSignature,
                    jobPID: jobPID,
                    jobSignature: jobSignature?.isEmpty == true ? nil : jobSignature))
            }
        }
        return (
            assistantProvider,
            sessionID,
            hostSessionID,
            assistantTitle,
            pendingNoticeTitle,
            pendingNoticeDetail,
            pendingNoticeAt,
            lastPatrolAt,
            rawTasks,
            sessionHints,
            watchedOrQueuedIDs,
            archiveOnStopIDs,
            legacyCacheNotified)
    }

    private static func liveAntigravityAssistantTasks(
        _ rawTasks: [AntigravityRawAssistantTask],
        now: Date) -> [AntigravityRawAssistantTask]
    {
        guard !rawTasks.isEmpty else { return [] }
        let pids = Set(rawTasks.flatMap { [$0.workerPID, $0.jobPID].compactMap { $0 } }.filter { $0 > 0 })
        let identities = ExternalBackgroundTaskReader.processIdentities(pids)
        return rawTasks.filter { task in
            if task.status == "starting",
               let startedAt = task.startedAt,
               now.timeIntervalSince(startedAt) < 10
            {
                return true
            }
            let hasRecordedPID = (task.workerPID ?? 0) > 0 || (task.jobPID ?? 0) > 0
            guard hasRecordedPID else {
                return task.startedAt.map { now.timeIntervalSince($0) < 24 * 60 * 60 } ?? true
            }
            let workerAlive = task.workerPID.flatMap { pid -> Bool? in
                guard pid > 0, let currentSig = identities[pid] else { return false }
                return task.workerSignature.map { $0 == currentSig } ?? true
            } ?? false
            let jobAlive = task.jobPID.flatMap { pid -> Bool? in
                guard pid > 0, let currentSig = identities[pid] else { return false }
                return task.jobSignature.map { $0 == currentSig } ?? true
            } ?? false
            return workerAlive || jobAlive
        }.sorted {
            ($0.startedAt ?? .distantPast, $0.id) > ($1.startedAt ?? .distantPast, $1.id)
        }
    }

    /// Reads Antigravity's conversation summary database, side-question parent
    /// lineage (`conversation_parents`), `.pbtxt` annotations, and per-root
    /// `subagents/*.json` / `swarm/members.json` metadata.
    func antigravitySessions(
        reusingSessions knownSessions: [String: AntigravitySessionSnapshot] = [:],
        reusingAnnotations knownAnnotations: [String: AntigravityAnnotation],
        reusingSubagents knownSubagents: [String: AntigravitySubagentInfo] = [:],
        reusingSwarms knownSwarms: [String: AntigravitySwarmRoster] = [:])
        -> (
            sessions: [String: AntigravitySessionSnapshot],
            annotations: [String: AntigravityAnnotation],
            subagents: [String: AntigravitySubagentInfo],
            swarms: [String: AntigravitySwarmRoster],
            needsRetry: Bool
        )
    {
        let annotations = self.antigravityAnnotations(reusing: knownAnnotations)
        let databaseURL = self.antigravityHome.appendingPathComponent("conversation_summaries.db", isDirectory: false)
        guard FileManager.default.fileExists(atPath: databaseURL.path) else {
            return ([:], annotations, [:], [:], false)
        }
        var database: OpaquePointer?
        defer { sqlite3_close(database) }
        guard Self.openReadonlySQLite(at: databaseURL, probeTable: "conversation_summaries", into: &database) else {
            return (knownSessions, annotations, knownSubagents, knownSwarms, true)
        }

        let columns = Self.columnNames(of: "conversation_summaries", in: database)
        guard columns.contains("conversation_id") else {
            return (knownSessions, annotations, knownSubagents, knownSwarms, true)
        }
        func column(_ name: String) -> String {
            columns.contains(name) ? name : "NULL"
        }

        let archivedFromFTS = Self.antigravityArchivedIDs(in: database)
        var conversationParents = Self.antigravityConversationParents(in: database)
        for (parentID, annotation) in annotations where !annotation.sideQuestionCascadeIDs.isEmpty {
            for sideID in annotation.sideQuestionCascadeIDs where conversationParents[sideID] == nil {
                conversationParents[sideID] = parentID
            }
        }
        let sql = """
            SELECT conversation_id, \(column("title")), \(column("preview")),
                   \(column("step_count")), \(column("last_modified_time")),
                   \(column("last_user_input_time")), \(column("workspace_uris")),
                   \(column("status")), \(column("agent_name")),
                   \(column("parent_conversation_id")), \(column("nesting_depth")),
                   \(column("not_fully_idle")), \(column("killed")),
                   \(column("last_user_input_step_index"))
            FROM conversation_summaries
            """
        var statement: OpaquePointer?
        defer { sqlite3_finalize(statement) }
        guard sqlite3_prepare_v2(database, sql, -1, &statement, nil) == SQLITE_OK else {
            return (knownSessions, annotations, knownSubagents, knownSwarms, true)
        }

        struct RawSummary {
            let id: String
            let title: String?
            let preview: String?
            let stepCount: Int
            let lastModifiedAt: Date?
            let lastUserInputAt: Date?
            let lastUserInputStepIndex: Int?
            let workspacePath: String?
            let hasActiveRunStatus: Bool
            let agentName: String?
            let parentID: String?
            let nestingDepth: Int
            let notFullyIdle: Bool
            let isKilled: Bool
        }

        var rows: [String: RawSummary] = [:]
        while sqlite3_step(statement) == SQLITE_ROW {
            guard let id = Self.text(statement, 0) else { continue }
            let status = Self.text(statement, 7) ?? ""
            let hasActiveRunStatus = switch status {
            case "CASCADE_RUN_STATUS_RUNNING", "CASCADE_RUN_STATUS_BUSY", "CASCADE_RUN_STATUS_CANCELING":
                true
            default:
                false
            }
            let rawInputStep = Int(sqlite3_column_int64(statement, 13))
            rows[id] = RawSummary(
                id: id,
                title: Self.text(statement, 1).flatMap(DesktopUnreadTurnReader.flattened),
                preview: Self.text(statement, 2),
                stepCount: Int(sqlite3_column_int64(statement, 3)),
                lastModifiedAt: Self.text(statement, 4).flatMap(Self.antigravitySQLiteDate),
                lastUserInputAt: Self.text(statement, 5).flatMap(Self.antigravitySQLiteDate),
                lastUserInputStepIndex: rawInputStep > 0 ? rawInputStep : nil,
                workspacePath: Self.text(statement, 6).flatMap(Self.antigravityWorkspacePath),
                hasActiveRunStatus: hasActiveRunStatus,
                agentName: Self.text(statement, 8).flatMap(DesktopUnreadTurnReader.flattened),
                parentID: Self.text(statement, 9),
                nestingDepth: Int(sqlite3_column_int64(statement, 10)),
                notFullyIdle: sqlite3_column_int64(statement, 11) != 0,
                isKilled: sqlite3_column_int64(statement, 12) != 0)
        }

        func directParent(of id: String) -> String? {
            if let parent = rows[id]?.parentID, !parent.isEmpty {
                return parent
            }
            if let parent = conversationParents[id], !parent.isEmpty {
                return parent
            }
            return nil
        }

        func resolveRootParent(for id: String) -> String? {
            var current = id
            var visited: Set<String> = [id]
            var hops = 0
            while let parent = directParent(of: current), hops < 16 {
                guard visited.insert(parent).inserted else { break }
                current = parent
                hops += 1
            }
            return current != id ? current : nil
        }

        struct SynthesizedSideQuestion {
            let id: String
            let parentID: String
            let title: String?
            let workspacePath: String?
            let lastModifiedAt: Date?
            let lastUserInputAt: Date?
            let lastUserInputStepIndex: Int?
            let parentAnnotation: AntigravityAnnotation?
            let isArchived: Bool
            let isKilled: Bool
            let hasActiveRunStatus: Bool
            let notFullyIdle: Bool
        }

        var synthesizedSides: [String: SynthesizedSideQuestion] = [:]
        for (sideID, _) in conversationParents where rows[sideID] == nil {
            guard let parentID = resolveRootParent(for: sideID),
                  let parentRow = rows[parentID],
                  parentRow.parentID == nil || parentRow.parentID?.isEmpty == true
            else {
                continue
            }
            let parentAnnotation = annotations[parentID]
            let parentArchived = archivedFromFTS.contains(parentID) || parentAnnotation?.isArchived == true
            let sideArchived = archivedFromFTS.contains(sideID) || annotations[sideID]?.isArchived == true
            if parentArchived || sideArchived {
                continue
            }
            let transcriptSnapshot = self.antigravityTranscriptURL(conversationID: sideID)
                .flatMap { Self.antigravitySideTranscriptCache.snapshot(at: $0) }
            let stepSnapshot = self.antigravityStepSnapshot(conversationID: sideID)
            let lastStepStatus = stepSnapshot?.lastStatus
            let isLatestStepActive = lastStepStatus == 1 || lastStepStatus == 2 || lastStepStatus == 9
            let isLastStepCancelled = lastStepStatus == 6 || lastStepStatus == 12
            let hasRunningSteps = stepSnapshot.map { !$0.runningIndices.isEmpty } ?? false
            guard transcriptSnapshot != nil || isLatestStepActive || hasRunningSteps else {
                continue
            }

            let rawSideTitle = annotations[sideID]?.title ?? parentAnnotation?.sideQuestionTitles[sideID]
            let parentTitle = parentAnnotation?.title ?? parentRow.title
            let title = Self.formatSideQuestionTitle(sideTitle: rawSideTitle, parentTitle: parentTitle)
            let lastModifiedAt = transcriptSnapshot?.lastTurnAt
                ?? stepSnapshot?.signature.walModifiedAt
                ?? stepSnapshot?.signature.dbModifiedAt
            let hasPendingModelTurn = transcriptSnapshot?.hasPendingModelTurn == true
            let hasActiveRunStatus = !isLastStepCancelled && (isLatestStepActive || hasPendingModelTurn)

            synthesizedSides[sideID] = SynthesizedSideQuestion(
                id: sideID,
                parentID: parentID,
                title: title,
                workspacePath: parentRow.workspacePath,
                lastModifiedAt: lastModifiedAt,
                lastUserInputAt: transcriptSnapshot?.lastUserInputAt,
                lastUserInputStepIndex: transcriptSnapshot?.lastUserInputStepIndex,
                parentAnnotation: parentAnnotation,
                isArchived: false,
                isKilled: parentRow.isKilled,
                hasActiveRunStatus: hasActiveRunStatus,
                notFullyIdle: hasActiveRunStatus || hasRunningSteps)
        }

        func delegationOwnerID(for id: String) -> String? {
            var current = id
            var visited: Set<String> = [id]
            var hops = 0
            while let parent = directParent(of: current), hops < 16 {
                guard visited.insert(parent).inserted else { break }
                if synthesizedSides[parent] != nil {
                    return parent
                }
                current = parent
                hops += 1
            }
            return current != id ? current : nil
        }

        var descendantsByRoot: [String: [RawSummary]] = [:]
        var rootsWithAnyActiveChild = Set<String>()
        for row in rows.values {
            guard let ownerID = delegationOwnerID(for: row.id),
                  rows[ownerID] != nil || synthesizedSides[ownerID] != nil
            else {
                continue
            }
            descendantsByRoot[ownerID, default: []].append(row)
            if !row.isKilled && (row.hasActiveRunStatus || row.notFullyIdle) {
                rootsWithAnyActiveChild.insert(ownerID)
            }
        }

        var updatedSubagents: [String: AntigravitySubagentInfo] = [:]
        var updatedSwarms: [String: AntigravitySwarmRoster] = [:]
        var delegations: [String: AntigravityDelegationSummary] = [:]

        func subagentInfo(childID: String, rootID: String, immediateParentID: String?) -> AntigravitySubagentInfo? {
            var owners = [rootID]
            if let immediateParentID, immediateParentID != rootID {
                owners.append(immediateParentID)
            }
            for owner in owners {
                guard let url = self.antigravitySubagentMetadataURL(ownerID: owner, childID: childID) else {
                    continue
                }
                let path = url.path
                if let alreadyLoaded = updatedSubagents[path] {
                    return alreadyLoaded
                }
                guard let values = try? url.resourceValues(forKeys: [.contentModificationDateKey, .fileSizeKey]),
                      let modifiedAt = values.contentModificationDate,
                      (values.fileSize ?? .max) <= 64 * 1024
                else {
                    continue
                }
                if let cached = knownSubagents[path], cached.modifiedAt == modifiedAt {
                    updatedSubagents[path] = cached
                    return cached
                }
                if let data = try? Data(contentsOf: url),
                   let parsed = Self.parseAntigravitySubagentInfo(data, modifiedAt: modifiedAt)
                {
                    updatedSubagents[path] = parsed
                    return parsed
                }
            }
            return nil
        }

        func swarmRoster(rootID: String) -> AntigravitySwarmRoster? {
            if let alreadyLoaded = updatedSwarms[rootID] {
                return alreadyLoaded
            }
            guard let url = self.antigravitySwarmMembersURL(rootID: rootID),
                  let values = try? url.resourceValues(forKeys: [.contentModificationDateKey, .fileSizeKey]),
                  let modifiedAt = values.contentModificationDate,
                  (values.fileSize ?? .max) <= 512 * 1024
            else {
                return nil
            }
            if let cached = knownSwarms[rootID], cached.modifiedAt == modifiedAt {
                updatedSwarms[rootID] = cached
                return cached
            }
            guard let data = try? Data(contentsOf: url),
                  let parsed = Self.parseAntigravitySwarmRoster(data, modifiedAt: modifiedAt)
            else {
                return nil
            }
            updatedSwarms[rootID] = parsed
            return parsed
        }

        // Check roots that either have descendant rows in SQLite or have a swarm
        // roster while active/notFullyIdle.
        var candidateRoots = Set(descendantsByRoot.keys)
        for row in rows.values
            where directParent(of: row.id) == nil
                && row.nestingDepth == 0
                && !row.isKilled
                && (row.hasActiveRunStatus || row.notFullyIdle)
        {
            candidateRoots.insert(row.id)
        }

        for rootID in candidateRoots {
            let descendants = descendantsByRoot[rootID] ?? []
            let roster = swarmRoster(rootID: rootID)
            var memberByConversationID: [String: AntigravitySwarmMember] = [:]
            if let roster {
                for member in roster.members {
                    if let cid = member.conversationID {
                        memberByConversationID[cid] = member
                    }
                }
            }

            var activeChildren: [AntigravityDelegatedChild] = []
            var seenChildIDs = Set<String>()
            var earliestStartedAt: Date?
            var latestModifiedAt: Date?

            func recordTimestamps(startedAt: Date?, modifiedAt: Date?) {
                if let startedAt {
                    earliestStartedAt = earliestStartedAt.map { min($0, startedAt) } ?? startedAt
                }
                if let modifiedAt {
                    latestModifiedAt = latestModifiedAt.map { max($0, modifiedAt) } ?? modifiedAt
                }
            }

            var totalSwarmWorkers = 0
            if let roster {
                let businessWorkers = roster.members.filter { member in
                    guard !member.isKilled else { return false }
                    if let cid = member.conversationID, rows[cid]?.isKilled == true {
                        return false
                    }
                    if member.role?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() == "coordinator" {
                        return false
                    }
                    if Self.isAntigravityAuxiliaryOrCoordinator(member.name) {
                        return false
                    }
                    if let cid = member.conversationID,
                       Self.isAntigravityAuxiliaryOrCoordinator(rows[cid]?.agentName)
                    {
                        return false
                    }
                    return true
                }
                totalSwarmWorkers = businessWorkers.count

                for worker in businessWorkers {
                    let childRow = worker.conversationID.flatMap { rows[$0] }
                    let isRunningInSQLite = childRow?.hasActiveRunStatus == true || childRow?.notFullyIdle == true
                    let isWorkingWakeMode = worker.wakeMode?.lowercased() == "working" && childRow == nil
                    let isHandoffPending = worker.lastNudgedSeq > worker.lastReadSeq
                    guard isRunningInSQLite || isWorkingWakeMode || isHandoffPending else { continue }
                    if let cid = worker.conversationID {
                        seenChildIDs.insert(cid)
                    }
                    let childStarted = childRow?.lastUserInputAt
                        ?? worker.conversationID.flatMap(self.antigravityConversationCreationDate(conversationID:))
                        ?? childRow?.lastModifiedAt
                        ?? roster.modifiedAt
                    let childModified = max(
                        childRow?.lastModifiedAt ?? .distantPast,
                        isHandoffPending ? roster.modifiedAt : .distantPast)
                    let effectiveModified = childModified > .distantPast ? childModified : nil
                    recordTimestamps(startedAt: childStarted, modifiedAt: effectiveModified)
                    activeChildren.append(AntigravityDelegatedChild(
                        conversationID: worker.conversationID,
                        kind: .swarmWorker,
                        label: worker.name,
                        lastModifiedAt: effectiveModified,
                        startedAt: childStarted))
                }
            }

            // Also inspect direct/nested subagents not already accounted for as
            // swarm members (such as `browser`, `research`, `self`, or helper
            // subagents spawned by a conversation).
            let orderedDescendants = descendants.sorted { ($0.id) < ($1.id) }
            for child in orderedDescendants where !seenChildIDs.contains(child.id) {
                guard !child.isKilled else { continue }
                if let member = memberByConversationID[child.id] {
                    // Already evaluated in the swarm roster above (including killed,
                    // coordinator, or auxiliary `monitor`/`narrator` members).
                    _ = member
                    continue
                }
                guard !Self.isAntigravityAuxiliaryOrCoordinator(child.agentName) else { continue }
                guard child.hasActiveRunStatus || child.notFullyIdle else { continue }
                let info = subagentInfo(
                    childID: child.id,
                    rootID: rootID,
                    immediateParentID: directParent(of: child.id))
                guard info?.isKilled != true else { continue }

                let typeName = info?.typeName?.lowercased()
                let kind: AntigravityDelegatedChild.Kind = if typeName == "browser"
                    || child.agentName?.lowercased() == "browser"
                {
                    .browser
                } else if typeName == "worker" || roster != nil {
                    .swarmWorker
                } else {
                    .subagent
                }

                let label: String? = switch kind {
                case .browser:
                    info?.role.flatMap { $0.lowercased() == "browser" ? nil : $0 }
                        ?? child.title
                case .swarmWorker:
                    child.agentName ?? info?.role ?? child.title
                case .subagent:
                    info?.role ?? child.agentName ?? child.title
                }

                let childStarted = child.lastUserInputAt
                    ?? self.antigravityConversationCreationDate(conversationID: child.id)
                    ?? child.lastModifiedAt
                recordTimestamps(startedAt: childStarted, modifiedAt: child.lastModifiedAt)
                activeChildren.append(AntigravityDelegatedChild(
                    conversationID: child.id,
                    kind: kind,
                    label: label,
                    lastModifiedAt: child.lastModifiedAt,
                    startedAt: childStarted))
            }

            guard !activeChildren.isEmpty else { continue }
            let isSwarm = roster != nil
                || activeChildren.filter { $0.kind == .swarmWorker }.count > 0
            let swarmWorkerCount = isSwarm
                ? max(totalSwarmWorkers, activeChildren.filter { $0.kind == .swarmWorker }.count)
                : 0
            delegations[rootID] = AntigravityDelegationSummary(
                isSwarm: isSwarm,
                totalSwarmWorkers: swarmWorkerCount,
                activeChildren: activeChildren,
                startedAt: earliestStartedAt,
                lastModifiedAt: latestModifiedAt)
        }

        var sessions: [String: AntigravitySessionSnapshot] = [:]
        for row in rows.values
            where directParent(of: row.id) == nil
                && row.nestingDepth == 0
                && (row.stepCount > 0 || row.hasActiveRunStatus || row.notFullyIdle || delegations[row.id] != nil)
        {
            let annotation = annotations[row.id]
            let lastModifiedSeconds = row.lastModifiedAt.map { Int64(floor($0.timeIntervalSince1970)) } ?? 0
            sessions[row.id] = AntigravitySessionSnapshot(
                id: row.id,
                title: annotation?.title ?? row.title,
                preview: row.preview,
                workspacePath: row.workspacePath,
                lastModifiedAt: row.lastModifiedAt,
                lastModifiedSeconds: lastModifiedSeconds,
                lastUserInputAt: row.lastUserInputAt,
                lastUserInputStepIndex: row.lastUserInputStepIndex,
                lastUserViewAt: annotation?.lastUserViewAt,
                lastUserViewSeconds: annotation?.lastUserViewSeconds,
                lastUserViewMillis: annotation?.lastUserViewMillis,
                annotationModifiedAt: annotation?.modifiedAt,
                hasAnnotation: annotation != nil,
                markedAsUnread: annotation?.markedAsUnread == true,
                isArchived: archivedFromFTS.contains(row.id) || annotation?.isArchived == true,
                isKilled: row.isKilled,
                hasActiveRunStatus: row.hasActiveRunStatus,
                notFullyIdle: row.notFullyIdle,
                delegation: delegations[row.id],
                hasAnyActiveChild: rootsWithAnyActiveChild.contains(row.id))
        }
        for side in synthesizedSides.values {
            let lastModifiedSeconds = side.lastModifiedAt.map { Int64(floor($0.timeIntervalSince1970)) } ?? 0
            guard lastModifiedSeconds > 0 || side.hasActiveRunStatus || side.notFullyIdle || delegations[side.id] != nil else {
                continue
            }
            sessions[side.id] = AntigravitySessionSnapshot(
                id: side.id,
                parentConversationID: side.parentID,
                title: side.title,
                preview: nil,
                workspacePath: side.workspacePath,
                lastModifiedAt: side.lastModifiedAt,
                lastModifiedSeconds: lastModifiedSeconds,
                lastUserInputAt: side.lastUserInputAt,
                lastUserInputStepIndex: side.lastUserInputStepIndex,
                lastUserViewAt: side.parentAnnotation?.lastUserViewAt,
                lastUserViewSeconds: side.parentAnnotation?.lastUserViewSeconds,
                lastUserViewMillis: side.parentAnnotation?.lastUserViewMillis,
                annotationModifiedAt: side.parentAnnotation?.modifiedAt,
                hasAnnotation: side.parentAnnotation != nil,
                markedAsUnread: false,
                isArchived: side.isArchived,
                isKilled: side.isKilled,
                hasActiveRunStatus: side.hasActiveRunStatus,
                notFullyIdle: side.notFullyIdle,
                delegation: delegations[side.id],
                hasAnyActiveChild: rootsWithAnyActiveChild.contains(side.id))
        }
        return (sessions, annotations, updatedSubagents, updatedSwarms, false)
    }

    static func formatSideQuestionTitle(sideTitle: String?, parentTitle: String?) -> String {
        if let sideTitle, !sideTitle.isEmpty {
            return sideTitle.hasPrefix("Side · ") ? sideTitle : "Side · \(sideTitle)"
        }
        if let parentTitle, !parentTitle.isEmpty {
            return "Side · \(parentTitle)"
        }
        return "Side Question"
    }

    private func antigravitySubagentMetadataURL(ownerID: String, childID: String) -> URL? {
        guard !ownerID.isEmpty, !ownerID.contains("/"), !ownerID.contains(".."),
              !childID.isEmpty, !childID.contains("/"), !childID.contains("..")
        else {
            return nil
        }
        return self.antigravityHome
            .appendingPathComponent("brain", isDirectory: true)
            .appendingPathComponent(ownerID, isDirectory: true)
            .appendingPathComponent(".system_generated/subagents", isDirectory: true)
            .appendingPathComponent(childID + ".json", isDirectory: false)
    }

    private func antigravitySwarmMembersURL(rootID: String) -> URL? {
        guard !rootID.isEmpty, !rootID.contains("/"), !rootID.contains("..") else {
            return nil
        }
        return self.antigravityHome
            .appendingPathComponent("brain", isDirectory: true)
            .appendingPathComponent(rootID, isDirectory: true)
            .appendingPathComponent(".system_generated/swarm/members.json", isDirectory: false)
    }

    private static func parseAntigravitySubagentInfo(_ data: Data, modifiedAt: Date) -> AntigravitySubagentInfo? {
        guard let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return nil
        }
        let descriptor = object["subagentDescriptor"] as? [String: Any]
        let typeName = (descriptor?["typeName"] as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
        let role = (descriptor?["role"] as? String).flatMap(DesktopUnreadTurnReader.flattened)
        let state = (object["state"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        return AntigravitySubagentInfo(
            modifiedAt: modifiedAt,
            typeName: typeName?.isEmpty == true ? nil : typeName,
            role: role,
            isKilled: state == "SUBAGENT_STATE_KILLED")
    }

    private static func parseAntigravitySwarmRoster(_ data: Data, modifiedAt: Date) -> AntigravitySwarmRoster? {
        guard let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let rawMembers = object["members"] as? [String: Any]
        else {
            return nil
        }
        let title = (object["title"] as? String).flatMap(DesktopUnreadTurnReader.flattened)
        let members = rawMembers.keys.sorted().compactMap { name -> AntigravitySwarmMember? in
            guard let item = rawMembers[name] as? [String: Any] else { return nil }
            let cid = (item["conversation_id"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            let role = (item["role"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            let wakeMode = (item["wake_mode"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            let lastReadSeq = (item["last_read_seq"] as? NSNumber)?.int64Value ?? 0
            let lastNudgedSeq = (item["last_nudged_seq"] as? NSNumber)?.int64Value ?? 0
            let desiredState = (item["desired_state"] as? String)?.uppercased()
            let phase = (item["phase"] as? String)?.uppercased()
            let killed = (item["killed"] as? Bool == true) || desiredState == "KILLED" || phase == "KILLED"
            return AntigravitySwarmMember(
                name: name,
                conversationID: cid?.isEmpty == true ? nil : cid,
                role: role?.isEmpty == true ? nil : role,
                wakeMode: wakeMode?.isEmpty == true ? nil : wakeMode,
                lastReadSeq: lastReadSeq,
                lastNudgedSeq: lastNudgedSeq,
                isKilled: killed)
        }
        return AntigravitySwarmRoster(modifiedAt: modifiedAt, title: title, members: members)
    }

    private func antigravityAnnotations(
        reusing known: [String: AntigravityAnnotation]) -> [String: AntigravityAnnotation]
    {
        let directory = self.antigravityHome.appendingPathComponent("annotations", isDirectory: true)
        let files = (try? FileManager.default.contentsOfDirectory(
            at: directory,
            includingPropertiesForKeys: [.contentModificationDateKey, .fileSizeKey],
            options: [.skipsHiddenFiles])) ?? []
        var annotations: [String: AntigravityAnnotation] = [:]
        for file in files where file.pathExtension == "pbtxt" {
            let id = file.deletingPathExtension().lastPathComponent
            guard let values = try? file.resourceValues(forKeys: [.contentModificationDateKey, .fileSizeKey]),
                  let modifiedAt = values.contentModificationDate,
                  (values.fileSize ?? .max) <= 256 * 1024
            else {
                continue
            }
            if let cached = known[id], cached.modifiedAt == modifiedAt {
                annotations[id] = cached
            } else if let data = try? Data(contentsOf: file),
                      let text = String(data: data, encoding: .utf8)
            {
                annotations[id] = Self.parseAntigravityAnnotation(text, modifiedAt: modifiedAt)
            }
        }
        return annotations
    }

    static func parseAntigravityAnnotation(_ text: String, modifiedAt: Date) -> AntigravityAnnotation {
        var title: String?
        if let match = text.firstMatch(of: #/(?:^|\s)title\s*:\s*"((?:\\.|[^"\\])*)"/#) {
            title = Self.unescapePbtxtString(String(match.output.1)).flatMap(DesktopUnreadTurnReader.flattened)
        }
        var lastUserViewSeconds: Int64?
        var lastUserViewMillis: Int64?
        var lastUserViewAt: Date?
        if let match = text.firstMatch(
            of: #/last_user_view_time\s*:\s*\{[^}]*\bseconds\s*:\s*(-?\d+)(?:\s+nanos\s*:\s*(-?\d+))?[^}]*\}/#)
        {
            if let seconds = Int64(match.output.1) {
                let nanos = match.output.2.flatMap { Int64($0) } ?? 0
                lastUserViewSeconds = seconds
                lastUserViewMillis = seconds * 1_000 + nanos / 1_000_000
                lastUserViewAt = Date(
                    timeIntervalSince1970: TimeInterval(seconds) + TimeInterval(nanos) / 1_000_000_000)
            }
        }
        let markedAsUnread = text.contains(#/marked_as_unread\s*:\s*true\b/#)
        let isArchived = text.contains(#/\barchived\s*:\s*true\b/#)
        var sideQuestionCascadeIDs: [String] = []
        var seenSideIDs = Set<String>()
        for match in text.matches(of: #/side_question_cascade_ids\s*:\s*"((?:\\.|[^"\\])*)"/#) {
            if let sideID = Self.unescapePbtxtString(String(match.output.1))?
                .trimmingCharacters(in: .whitespacesAndNewlines),
               !sideID.isEmpty,
               seenSideIDs.insert(sideID).inserted
            {
                sideQuestionCascadeIDs.append(sideID)
            }
        }
        var sideQuestionTitles: [String: String] = [:]
        for match in text.matches(
            of: #/side_question_titles\s*:\s*\{[^}]*\bkey\s*:\s*"((?:\\.|[^"\\])*)"[^}]*\bvalue\s*:\s*"((?:\\.|[^"\\])*)"[^}]*\}/#)
        {
            if let key = Self.unescapePbtxtString(String(match.output.1))?
                .trimmingCharacters(in: .whitespacesAndNewlines),
               !key.isEmpty,
               let value = Self.unescapePbtxtString(String(match.output.2)).flatMap(DesktopUnreadTurnReader.flattened)
            {
                sideQuestionTitles[key] = value
            }
        }
        return AntigravityAnnotation(
            modifiedAt: modifiedAt,
            title: title,
            lastUserViewSeconds: lastUserViewSeconds,
            lastUserViewMillis: lastUserViewMillis,
            lastUserViewAt: lastUserViewAt,
            markedAsUnread: markedAsUnread,
            isArchived: isArchived,
            sideQuestionCascadeIDs: sideQuestionCascadeIDs,
            sideQuestionTitles: sideQuestionTitles)
    }

    private static func unescapePbtxtString(_ escaped: String) -> String? {
        var bytes: [UInt8] = []
        var index = escaped.startIndex
        while index < escaped.endIndex {
            let char = escaped[index]
            guard char == "\\" else {
                bytes.append(contentsOf: String(char).utf8)
                index = escaped.index(after: index)
                continue
            }
            let next = escaped.index(after: index)
            guard next < escaped.endIndex else { break }
            let code = escaped[next]
            switch code {
            case "n":
                bytes.append(0x0A)
                index = escaped.index(after: next)
            case "r":
                bytes.append(0x0D)
                index = escaped.index(after: next)
            case "t":
                bytes.append(0x09)
                index = escaped.index(after: next)
            case "\"":
                bytes.append(0x22)
                index = escaped.index(after: next)
            case "'":
                bytes.append(0x27)
                index = escaped.index(after: next)
            case "\\":
                bytes.append(0x5C)
                index = escaped.index(after: next)
            case "0" ... "7":
                var end = next
                var count = 0
                while end < escaped.endIndex, ("0" ... "7").contains(escaped[end]), count < 3 {
                    end = escaped.index(after: end)
                    count += 1
                }
                if let value = UInt8(escaped[next ..< end], radix: 8) {
                    bytes.append(value)
                }
                index = end
            default:
                bytes.append(contentsOf: String(code).utf8)
                index = escaped.index(after: next)
            }
        }
        return String(bytes: bytes, encoding: .utf8)
    }

    private static func antigravityArchivedIDs(in database: OpaquePointer?) -> Set<String> {
        var statement: OpaquePointer?
        defer { sqlite3_finalize(statement) }
        let sql = "SELECT DISTINCT conversation_id FROM conversations_fts WHERE archived != 0"
        guard sqlite3_prepare_v2(database, sql, -1, &statement, nil) == SQLITE_OK else {
            return []
        }
        var ids = Set<String>()
        while sqlite3_step(statement) == SQLITE_ROW {
            if let id = Self.text(statement, 0) {
                ids.insert(id)
            }
        }
        return ids
    }

    private static func antigravityConversationParents(in database: OpaquePointer?) -> [String: String] {
        guard !Self.columnNames(of: "conversation_parents", in: database).isEmpty else {
            return [:]
        }
        var statement: OpaquePointer?
        defer { sqlite3_finalize(statement) }
        let sql = "SELECT conversation_id, parent_id FROM conversation_parents"
        guard sqlite3_prepare_v2(database, sql, -1, &statement, nil) == SQLITE_OK else {
            return [:]
        }
        var parents: [String: String] = [:]
        while sqlite3_step(statement) == SQLITE_ROW {
            if let childID = Self.text(statement, 0), let parentID = Self.text(statement, 1) {
                parents[childID] = parentID
            }
        }
        return parents
    }

    static func antigravitySQLiteDate(_ raw: String) -> Date? {
        var normalized = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !normalized.isEmpty else { return nil }
        if let space = normalized.firstIndex(of: " ") {
            normalized.replaceSubrange(space ... space, with: "T")
        }
        if let tIndex = normalized.firstIndex(of: "T") {
            let timePart = normalized[normalized.index(after: tIndex)...]
            if !timePart.hasSuffix("Z"),
               !timePart.hasSuffix("z"),
               !timePart.contains("+"),
               !timePart.contains("-")
            {
                normalized.append("Z")
            }
        }
        let date = (try? Date(normalized, strategy: Date.ISO8601FormatStyle(includingFractionalSeconds: true)))
            ?? (try? Date(normalized, strategy: Date.ISO8601FormatStyle()))
        return date.flatMap { $0.timeIntervalSince1970 > 0 ? $0 : nil }
    }

    static func antigravityWorkspacePath(_ raw: String) -> String? {
        guard let data = raw.data(using: .utf8),
              let uris = try? JSONDecoder().decode([String].self, from: data),
              let first = uris.first?.trimmingCharacters(in: .whitespacesAndNewlines),
              !first.isEmpty
        else {
            return nil
        }
        if let url = URL(string: first), url.isFileURL {
            return url.path.isEmpty ? nil : url.path
        }
        let stripped = first.hasPrefix("file://") ? String(first.dropFirst("file://".count)) : first
        return stripped.isEmpty ? nil : stripped
    }
}

/// Tracks Antigravity's unread conversations. Antigravity writes
/// `last_user_view_time` to `annotations/<id>.pbtxt` when switching views or
/// focusing its window, and suppresses unread in memory while the user stays in
/// the focused window watching the active conversation finish. Recording the
/// `lastModifiedSeconds` observed on that active conversation while Antigravity
/// is in front keeps it from flashing unread, without hiding turns that finish
/// in other conversations or while Antigravity is in the background.
struct AntigravityUnreadTracker {
    static let openSwitchLag: TimeInterval = 10
    static let focusHistoryLimit: TimeInterval = 4 * 60 * 60

    struct Progress: Codable, Equatable {
        var lastModifiedSeconds: Int64
        var isWorking: Bool
        var lastFocusMillis: Int64? = nil
    }

    struct State: Codable, Equatable {
        var progress: [String: Progress] = [:]
        var viewedSeconds: [String: Int64] = [:]
        /// `last_user_view_time` values (in milliseconds) written while the
        /// user did not actually view the conversation — such as when
        /// Antigravity rewrites the outgoing conversation's annotation while
        /// TokenBar switches the window to another conversation.
        var unseenViewMillis: [String: Int64] = [:]
        var waitingUnreadIDs: Set<String> = []
        var shownSessionID: String? = nil
        var focusChanges: [DesktopFocusChange] = []

        init(
            progress: [String: Progress] = [:],
            viewedSeconds: [String: Int64] = [:],
            unseenViewMillis: [String: Int64] = [:],
            waitingUnreadIDs: Set<String> = [],
            shownSessionID: String? = nil,
            focusChanges: [DesktopFocusChange] = [])
        {
            self.progress = progress
            self.viewedSeconds = viewedSeconds
            self.unseenViewMillis = unseenViewMillis
            self.waitingUnreadIDs = waitingUnreadIDs
            self.shownSessionID = shownSessionID
            self.focusChanges = focusChanges
        }

        init(from decoder: Decoder) throws {
            let container = try decoder.container(keyedBy: CodingKeys.self)
            self.progress = try container.decodeIfPresent([String: Progress].self, forKey: .progress) ?? [:]
            self.viewedSeconds = try container.decodeIfPresent([String: Int64].self, forKey: .viewedSeconds) ?? [:]
            self.unseenViewMillis = try container.decodeIfPresent([String: Int64].self, forKey: .unseenViewMillis) ?? [:]
            self.waitingUnreadIDs = try container.decodeIfPresent(Set<String>.self, forKey: .waitingUnreadIDs) ?? []
            self.shownSessionID = try container.decodeIfPresent(String.self, forKey: .shownSessionID)
            self.focusChanges = try container.decodeIfPresent([DesktopFocusChange].self, forKey: .focusChanges) ?? []
        }
    }

    private struct PendingOpen: Equatable {
        let id: String
        let at: Date
        let atMillis: Int64
        let baselineViewMillis: Int64
        var switchedAtMillis: Int64?
    }

    private(set) var sessions: [String: AntigravitySessionSnapshot] = [:]
    private(set) var state: State
    private var hasBaseline: Bool
    private var pendingOpen: PendingOpen?
    private var waiting: Set<String> = []

    init(restoring state: State? = nil) {
        self.state = state ?? State()
        self.hasBaseline = state != nil
    }

    mutating func update(
        sessions: [String: AntigravitySessionSnapshot],
        activeRunningIDs: Set<String>,
        waiting: Set<String> = [],
        isAntigravityActive: Bool,
        now: Date) -> Set<String>
    {
        if let pending = self.pendingOpen {
            if now.timeIntervalSince(pending.at) >= Self.openSwitchLag {
                self.pendingOpen = nil
            } else if pending.switchedAtMillis == nil,
                      let targetViewMillis = sessions[pending.id]?.focusMillis(includingInput: false),
                      targetViewMillis > pending.baselineViewMillis
            {
                self.pendingOpen?.switchedAtMillis = targetViewMillis
            }
        }

        func isOpenSwitchSideEffect(id: String, viewMillis: Int64) -> Bool {
            guard let pending = self.pendingOpen,
                  pending.id != id,
                  now.timeIntervalSince(pending.at) < Self.openSwitchLag
            else {
                return false
            }
            if let switchedAt = pending.switchedAtMillis {
                return viewMillis <= switchedAt + 100
            }
            return viewMillis <= pending.atMillis + 3_000
        }

        if !self.hasBaseline {
            if self.state.shownSessionID == nil,
               let initial = Self.initialShownSession(in: sessions)
            {
                self.state.shownSessionID = initial.id
                if self.state.focusChanges.isEmpty {
                    self.state.focusChanges = [DesktopFocusChange(sessionID: initial.id, at: initial.at)]
                }
            }
        } else {
            func didAdvanceInBackground(_ targetID: String) -> Bool {
                guard !isAntigravityActive,
                      let target = sessions[targetID],
                      let previous = self.state.progress[targetID]
                else {
                    return false
                }
                let targetWorking = activeRunningIDs.contains(targetID)
                return target.lastModifiedSeconds > previous.lastModifiedSeconds
                    || (previous.isWorking && !targetWorking)
            }

            for (id, session) in sessions where !session.isArchived {
                let previousFocusMillis = self.state.progress[id]?.lastFocusMillis
                    ?? self.sessions[id]?.focusMillis(includingInput: true)
                    ?? 0
                let previousAnnotationSeconds: Int64 = if let unseen = self.state.unseenViewMillis[id],
                                                         previousFocusMillis <= unseen
                {
                    0
                } else {
                    previousFocusMillis / 1_000
                }
                let previousEffectiveViewed = max(
                    previousAnnotationSeconds,
                    self.state.viewedSeconds[id] ?? 0)
                let hadUnreadTurn = session.markedAsUnread
                    || session.lastModifiedSeconds > previousEffectiveViewed
                let currentViewMillis = session.focusMillis(includingInput: false)
                if hadUnreadTurn, currentViewMillis > previousFocusMillis {
                    let turnAdvancedInBackground = didAdvanceInBackground(id)
                        || (session.parentConversationID.map(didAdvanceInBackground) ?? false)
                    let switchCheckID = session.parentConversationID ?? id
                    if isOpenSwitchSideEffect(id: switchCheckID, viewMillis: currentViewMillis) || turnAdvancedInBackground {
                        self.state.unseenViewMillis[id] = max(
                            self.state.unseenViewMillis[id] ?? 0,
                            currentViewMillis)
                    }
                }
            }

            let currentShownID = self.state.shownSessionID
            let pendingID = self.pendingOpen?.id
            let advancedCandidates = sessions.values.compactMap { session
                -> (id: String, at: Date, millis: Int64, previousMillis: Int64)? in
                guard !session.isArchived,
                      session.parentConversationID == nil,
                      let at = session.focusAt(includingInput: isAntigravityActive)
                else {
                    return nil
                }
                let millis = session.focusMillis(includingInput: isAntigravityActive)
                let previousMillis = self.state.progress[session.id]?.lastFocusMillis
                    ?? self.sessions[session.id]?.focusMillis(includingInput: true)
                    ?? 0
                guard millis > previousMillis,
                      !isOpenSwitchSideEffect(id: session.id, viewMillis: millis)
                else {
                    return nil
                }
                return (session.id, at, millis, previousMillis)
            }
            if let nextShown = advancedCandidates.max(by: { lhs, rhs in
                let lhsIsPending = lhs.id == pendingID
                let rhsIsPending = rhs.id == pendingID
                if lhsIsPending != rhsIsPending {
                    return !lhsIsPending
                }
                let lhsIsSwitch = lhs.id != currentShownID
                let rhsIsSwitch = rhs.id != currentShownID
                if lhsIsSwitch != rhsIsSwitch {
                    return !lhsIsSwitch
                }
                if lhs.millis != rhs.millis {
                    return lhs.millis < rhs.millis
                }
                return lhs.previousMillis > rhs.previousMillis
            }) {
                self.recordFocusChange(to: nextShown.id, at: nextShown.at, now: now)
            }
        }

        let activeShownID = isAntigravityActive
            ? (self.state.shownSessionID ?? Self.initialShownSession(in: sessions)?.id)
            : nil
        func isShownInForeground(_ session: AntigravitySessionSnapshot) -> Bool {
            guard let activeShownID else { return false }
            return session.id == activeShownID || session.parentConversationID == activeShownID
        }
        for id in self.waiting.subtracting(waiting) where !activeRunningIDs.contains(id) {
            if let session = sessions[id], session.lastModifiedSeconds > 0 {
                self.state.viewedSeconds[id] = max(
                    self.state.viewedSeconds[id] ?? 0,
                    session.lastModifiedSeconds)
                self.state.unseenViewMillis.removeValue(forKey: id)
            }
        }
        for id in waiting.subtracting(self.waiting) {
            guard let session = sessions[id], !isShownInForeground(session) else { continue }
            self.state.waitingUnreadIDs.insert(id)
        }
        self.state.waitingUnreadIDs.formIntersection(waiting)
        if activeShownID != nil {
            self.state.waitingUnreadIDs = self.state.waitingUnreadIDs.filter { id in
                guard let session = sessions[id] else { return false }
                return !isShownInForeground(session)
            }
        }

        if self.hasBaseline,
           isAntigravityActive,
           activeShownID != nil
        {
            for (id, session) in sessions
                where !session.isArchived
                    && isShownInForeground(session)
                    && !activeRunningIDs.contains(id)
                    && session.lastModifiedSeconds > 0
            {
                self.state.viewedSeconds[id] = max(
                    self.state.viewedSeconds[id] ?? 0,
                    session.lastModifiedSeconds)
                self.state.unseenViewMillis.removeValue(forKey: id)
            }
        }

        self.sessions = sessions
        self.waiting = waiting
        self.state.progress = Dictionary(uniqueKeysWithValues: sessions.map { id, session in
            (
                id,
                Progress(
                    lastModifiedSeconds: session.lastModifiedSeconds,
                    isWorking: activeRunningIDs.contains(id),
                    lastFocusMillis: session.focusMillis(includingInput: true))
            )
        })
        self.state.unseenViewMillis = self.state.unseenViewMillis.filter { id, unseen in
            guard let session = sessions[id], !session.isArchived else { return false }
            let viewMillis = session.focusMillis(includingInput: false)
            guard viewMillis > 0, viewMillis <= unseen else { return false }
            return (self.state.viewedSeconds[id] ?? 0) < session.lastModifiedSeconds
        }
        self.state.viewedSeconds = self.state.viewedSeconds.filter { id, viewed in
            guard let session = sessions[id], !session.isArchived else { return false }
            let annotationSeconds = Self.effectiveAnnotationViewSeconds(
                for: session,
                unseenViewMillis: self.state.unseenViewMillis[id])
            return annotationSeconds < viewed
        }
        self.state.focusChanges = self.state.focusChanges.filter {
            now.timeIntervalSince($0.at) < Self.focusHistoryLimit
        }
        self.hasBaseline = true

        return Set(sessions.compactMap { id, session -> String? in
            guard !session.isArchived else { return nil }
            if waiting.contains(id) || self.state.waitingUnreadIDs.contains(id) {
                return id
            }
            guard !activeRunningIDs.contains(id) else { return nil }
            if session.markedAsUnread {
                return id
            }
            if !session.hasAnnotation {
                guard let modifiedAt = session.lastModifiedAt,
                      now.timeIntervalSince(modifiedAt) < 7 * 24 * 60 * 60
                else {
                    return nil
                }
            }
            let annotationSeconds = Self.effectiveAnnotationViewSeconds(
                for: session,
                unseenViewMillis: self.state.unseenViewMillis[id])
            let viewed = max(annotationSeconds, self.state.viewedSeconds[id] ?? 0)
            return session.lastModifiedSeconds > viewed ? id : nil
        })
    }

    mutating func markViewed(id: String, at effectiveOpenedAt: Date, now: Date = Date()) {
        let effectiveSeconds = Int64(floor(effectiveOpenedAt.timeIntervalSince1970))
        let sessionModified = self.sessions[id]?.lastModifiedSeconds ?? 0
        self.state.viewedSeconds[id] = max(
            self.state.viewedSeconds[id] ?? 0,
            max(sessionModified, effectiveSeconds))
        self.state.unseenViewMillis.removeValue(forKey: id)
        self.state.waitingUnreadIDs.remove(id)
        let focusID = self.sessions[id]?.parentConversationID ?? id
        let nowMillis = Int64((now.timeIntervalSince1970 * 1_000).rounded())
        let baselineViewMillis = self.sessions[focusID]?.focusMillis(includingInput: false) ?? 0
        self.pendingOpen = PendingOpen(
            id: focusID,
            at: now,
            atMillis: nowMillis,
            baselineViewMillis: baselineViewMillis,
            switchedAtMillis: nil)
        self.recordFocusChange(to: focusID, at: now, now: now, forceAppend: true)
    }

    mutating func markCancelledViewed(id: String, lastModifiedSeconds: Int64) {
        guard lastModifiedSeconds > 0 else { return }
        self.state.viewedSeconds[id] = max(self.state.viewedSeconds[id] ?? 0, lastModifiedSeconds)
        self.state.unseenViewMillis.removeValue(forKey: id)
        self.state.waitingUnreadIDs.remove(id)
    }

    private mutating func recordFocusChange(
        to sessionID: String,
        at: Date,
        now: Date,
        forceAppend: Bool = false)
    {
        let changed = self.state.shownSessionID != sessionID
        self.state.shownSessionID = sessionID
        guard changed || forceAppend || self.state.focusChanges.isEmpty else { return }
        self.state.focusChanges = self.state.focusChanges.filter {
            now.timeIntervalSince($0.at) < Self.focusHistoryLimit
        } + [DesktopFocusChange(sessionID: sessionID, at: at)]
    }

    private static func effectiveAnnotationViewSeconds(
        for session: AntigravitySessionSnapshot,
        unseenViewMillis: Int64?) -> Int64
    {
        if let unseenViewMillis, session.focusMillis(includingInput: false) <= unseenViewMillis {
            return 0
        }
        return session.lastUserViewSeconds ?? 0
    }

    private static func initialShownSession(
        in sessions: [String: AntigravitySessionSnapshot]) -> (id: String, at: Date, millis: Int64)?
    {
        sessions.values
            .filter { !$0.isArchived && $0.parentConversationID == nil }
            .compactMap { session -> (id: String, at: Date, millis: Int64, inputAt: Date, modifiedAt: Date)? in
                guard let at = session.focusAt(includingInput: true) else { return nil }
                return (
                    session.id,
                    at,
                    session.focusMillis(includingInput: true),
                    session.lastUserInputAt ?? .distantPast,
                    session.annotationModifiedAt ?? .distantPast
                )
            }
            .max {
                if $0.millis != $1.millis {
                    return $0.millis < $1.millis
                }
                if $0.inputAt != $1.inputAt {
                    return $0.inputAt < $1.inputAt
                }
                return $0.modifiedAt < $1.modifiedAt
            }
            .map { ($0.id, $0.at, $0.millis) }
    }
}

struct AntigravityRawAssistantTask: Equatable, Sendable {
    let id: String
    let provider: String
    let originSessionID: String?
    let name: String
    let activity: String?
    let cwd: String?
    let logPath: String?
    let status: String
    let startedAt: Date?
    let workerPID: Int32?
    let workerSignature: String?
    let jobPID: Int32?
    let jobSignature: String?
}

struct AntigravityAssistantStateCache: Equatable, Sendable {
    let path: String
    let modifiedAt: Date?
    let size: UInt64?
    let provider: TokenPlatform?
    let sessionID: String?
    let hostSessionID: String?
    let title: String?
    let pendingNoticeTitle: String?
    let pendingNoticeDetail: String?
    let pendingNoticeAt: Date?
    let lastPatrolAt: Date?
    let rawTasks: [AntigravityRawAssistantTask]
    let sessionHints: [String: String]
    let watchedOrQueuedIDs: Set<String>
    let archiveOnStopIDs: Set<String>
    let legacyCacheNotified: [String: Int64]
}

final class AntigravityDesktopTaskSource: DesktopPlatformTaskSource, @unchecked Sendable {
    let platform = TokenPlatform.antigravity

    private let queue: DispatchQueue
    private let reader: DesktopUnreadTaskReader
    private let turns: DesktopUnreadTurnReader
    private let stateURL: URL?
    private let publish: DesktopPlatformPublish
    private let publishRunning: DesktopPlatformPublishRunning
    private let publishHiddenFromRecent: DesktopPlatformPublishHidden
    private let publishPinnedAssistant: DesktopPlatformPublishPinnedAssistant
    private let publishAssistantTasks: DesktopPlatformPublishAssistantTasks
    private let publishCacheExpiryAlerts: DesktopPlatformPublishCacheExpiry

    private let activities = AntigravityActivityReader()
    private let cacheExpiry: AntigravityCacheExpiryScanner
    private var tracker = AntigravityUnreadTracker()
    private var savedTrackerState: AntigravityUnreadTracker.State?
    private var hasRestoredTracker = false
    private var annotations: [String: AntigravityAnnotation] = [:]
    private var subagentCache: [String: AntigravitySubagentInfo] = [:]
    private var swarmCache: [String: AntigravitySwarmRoster] = [:]
    private var assistantCache: AntigravityAssistantStateCache?
    private var activeAssistantID: String?
    private var runningIDs: Set<String> = []
    private var backgroundIDs: Set<String> = []
    private var waiting: [String: String] = [:]
    private var isAppActive = true
    private var isCacheExpiryEnabled = true
    private var launch: DesktopUnreadTaskReader.ClaudeLaunch?

    private var summaryDBPath: String?
    private var summaryProtoPath: String?
    private var assistantStatePrefix: String?
    private var assistantGatePath: String?
    private var annotationsPrefix: String?
    private var brainPrefix: String?
    private var conversationsPrefix: String?

    private var generation: UInt64 = 0
    private var isEnabled = false
    private var appendRecountScheduled = false
    private var stateRecountScheduled = false
    private var retryScheduled = false
    private var backgroundReleaseWorkItem: DispatchWorkItem?

    private lazy var transcripts = AppendedFileWatcher(queue: self.queue) { [weak self] in
        self?.scheduleAppendRecount()
    }
    private lazy var stateFiles = AppendedFileWatcher(queue: self.queue) { [weak self] in
        self?.scheduleStateRecount()
    }

    init(
        queue: DispatchQueue,
        reader: DesktopUnreadTaskReader,
        turns: DesktopUnreadTurnReader,
        stateURL: URL?,
        cacheExpiryStateURL: URL? = nil,
        publish: @escaping DesktopPlatformPublish,
        publishRunning: @escaping DesktopPlatformPublishRunning,
        publishHiddenFromRecent: @escaping DesktopPlatformPublishHidden = { _, _ in },
        publishPinnedAssistant: @escaping DesktopPlatformPublishPinnedAssistant = { _, _ in },
        publishAssistantTasks: @escaping DesktopPlatformPublishAssistantTasks = { _, _ in },
        publishCacheExpiryAlerts: @escaping DesktopPlatformPublishCacheExpiry = { _ in })
    {
        self.queue = queue
        self.reader = reader
        self.turns = turns
        self.stateURL = stateURL
        let resolvedCacheURL = cacheExpiryStateURL
            ?? stateURL?.deletingLastPathComponent().appendingPathComponent("antigravity-cache-expiry-state.json")
        self.cacheExpiry = AntigravityCacheExpiryScanner(
            stateURL: resolvedCacheURL,
            antigravityHome: reader.antigravityHome)
        self.publish = publish
        self.publishRunning = publishRunning
        self.publishHiddenFromRecent = publishHiddenFromRecent
        self.publishPinnedAssistant = publishPinnedAssistant
        self.publishAssistantTasks = publishAssistantTasks
        self.publishCacheExpiryAlerts = publishCacheExpiryAlerts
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
        self.stateRecountScheduled = false
        self.retryScheduled = false
        self.backgroundReleaseWorkItem?.cancel()
        self.backgroundReleaseWorkItem = nil
        self.transcripts.watch([])
        self.stateFiles.watch([])
        self.activities.forget(except: [])
        self.assistantCache = nil
        self.activeAssistantID = nil
        self.publishPinnedAssistant(.antigravity, nil)
        self.publishAssistantTasks(.antigravity, [])
        self.runningIDs = []
        self.backgroundIDs = []
        self.waiting = [:]
    }

    func watchRoots() -> [String] {
        guard let root = DesktopUnreadTaskWatcher.canonicalPath(self.reader.antigravityHome) else {
            self.summaryDBPath = nil
            self.summaryProtoPath = nil
            self.assistantStatePrefix = nil
            self.assistantGatePath = nil
            self.annotationsPrefix = nil
            self.brainPrefix = nil
            self.conversationsPrefix = nil
            return []
        }
        self.summaryDBPath = root + "/conversation_summaries.db"
        self.summaryProtoPath = root + "/agyhub_summaries_proto.pb"
        self.annotationsPrefix = root + "/annotations/"
        self.brainPrefix = root + "/brain/"
        self.conversationsPrefix = root + "/conversations/"

        var roots = [root]
        let assistantDir = self.reader.assistantStateURL.deletingLastPathComponent()
        if let canonicalAssistantDir = DesktopUnreadTaskWatcher.canonicalPath(assistantDir) {
            self.assistantStatePrefix = canonicalAssistantDir + "/"
            if canonicalAssistantDir != root, !canonicalAssistantDir.hasPrefix(root + "/") {
                roots.append(canonicalAssistantDir)
            }
        } else {
            self.assistantStatePrefix = root + "/assistant/"
        }

        let gateDir = self.reader.assistantGateURL.deletingLastPathComponent()
        if let canonicalGateDir = DesktopUnreadTaskWatcher.canonicalPath(gateDir) {
            let gateFile = canonicalGateDir + "/" + self.reader.assistantGateURL.lastPathComponent
            self.assistantGatePath = gateFile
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
        if let summaryDB = self.summaryDBPath, path == summaryDB || path.hasPrefix(summaryDB + "-") {
            return .full
        }
        if let summaryProto = self.summaryProtoPath, path == summaryProto {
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
        if let annotations = self.annotationsPrefix,
           path.hasPrefix(annotations) || path == String(annotations.dropLast())
        {
            return .full
        }
        if let conversations = self.conversationsPrefix,
           path.hasPrefix(conversations) || path == String(conversations.dropLast())
        {
            return .full
        }
        if let brain = self.brainPrefix, path.hasPrefix(brain) {
            if path.hasSuffix("/transcript.jsonl")
                || path.hasSuffix("/transcript_full.jsonl")
                || path.hasSuffix("/.system_generated/swarm/members.json")
                || (path.contains("/.system_generated/subagents/") && path.hasSuffix(".json"))
            {
                return .runningOnly
            }
        }
        return .none
    }

    func handleEvent(_ match: DesktopEventMatch) {
        guard self.isEnabled else { return }
        switch match {
        case .none:
            break
        case .runningOnly, .full:
            self.recountFull()
        }
    }

    func handleExternalBackgroundChange() {
        guard self.isEnabled else { return }
        self.recountFull()
    }

    func recountFull() {
        guard self.isEnabled else { return }
        let (sessions, annotations, subagents, swarms, needsRetry) = self.reader.antigravitySessions(
            reusingSessions: self.tracker.sessions,
            reusingAnnotations: self.annotations,
            reusingSubagents: self.subagentCache,
            reusingSwarms: self.swarmCache)
        self.annotations = annotations
        self.subagentCache = subagents
        self.swarmCache = swarms
        self.watchStateFiles()
        self.recount(sessions: sessions)
        if needsRetry {
            self.scheduleRetry()
        }
    }

    func recountPeriodic() {
        self.recountFull()
    }

    func setAppActive(_ isActive: Bool) {
        guard isActive != self.isAppActive else { return }
        self.isAppActive = isActive
        if isActive, self.isEnabled {
            self.recountFull()
        } else if !isActive, self.isEnabled, self.isCacheExpiryEnabled {
            self.cacheExpiry.resetThrottle()
            self.recountFull()
        }
    }

    func setCacheExpiryEnabled(_ isEnabled: Bool) {
        guard isEnabled != self.isCacheExpiryEnabled else { return }
        self.isCacheExpiryEnabled = isEnabled
        NSLog("[CacheExpiry] Antigravity cache expiry notifications enabled=%d", isEnabled ? 1 : 0)
        if isEnabled, self.isEnabled {
            self.cacheExpiry.resetThrottle()
            self.recountFull()
        }
    }

    func markCacheExpiryNotified(id: String, lastTurnAtMillis: Int64, delivered: Bool) {
        if delivered {
            self.cacheExpiry.markNotified(id: id, lastTurnAtMillis: lastTurnAtMillis)
        } else {
            self.cacheExpiry.clearInFlight(id: id)
        }
    }

    func markViewed(id: String, at date: Date) {
        guard self.isEnabled else { return }
        self.tracker.markViewed(id: id, at: date)
        self.saveTracker()
        self.recountFull()
    }

    private func watchStateFiles() {
        let candidates = [
            self.reader.antigravityHome.appendingPathComponent("conversation_summaries.db").path,
            self.reader.antigravityHome.appendingPathComponent("conversation_summaries.db-wal").path,
            self.reader.antigravityHome.appendingPathComponent("agyhub_summaries_proto.pb").path,
        ]
        self.stateFiles.watch(Set(candidates.filter { FileManager.default.fileExists(atPath: $0) }))
    }

    private func scheduleAppendRecount() {
        guard self.isEnabled, !self.appendRecountScheduled else { return }
        self.appendRecountScheduled = true
        let token = self.generation
        self.queue.asyncAfter(deadline: .now() + DesktopUnreadTaskWatcher.appendCoalescingDelay) { [weak self] in
            guard let self, self.isEnabled, self.generation == token else { return }
            self.appendRecountScheduled = false
            self.recountFull()
        }
    }

    private func scheduleStateRecount() {
        guard self.isEnabled, !self.stateRecountScheduled else { return }
        self.stateRecountScheduled = true
        let token = self.generation
        self.queue.asyncAfter(deadline: .now() + 0.25) { [weak self] in
            guard let self, self.isEnabled, self.generation == token else { return }
            self.stateRecountScheduled = false
            self.recountFull()
        }
    }

    private func scheduleRetry() {
        guard self.isEnabled, !self.retryScheduled else { return }
        self.retryScheduled = true
        let token = self.generation
        self.queue.asyncAfter(deadline: .now() + 0.5) { [weak self] in
            guard let self, self.isEnabled, self.generation == token else { return }
            self.retryScheduled = false
            self.recountFull()
        }
    }

    private func scheduleBackgroundRelease(at releaseAt: Date?, now: Date) {
        self.backgroundReleaseWorkItem?.cancel()
        self.backgroundReleaseWorkItem = nil
        guard self.isEnabled, let releaseAt else { return }
        let delay = max(0.1, releaseAt.timeIntervalSince(now) + 0.1)
        let token = self.generation
        let item = DispatchWorkItem { [weak self] in
            guard let self, self.isEnabled, self.generation == token else { return }
            self.backgroundReleaseWorkItem = nil
            self.recountFull()
        }
        self.backgroundReleaseWorkItem = item
        self.queue.asyncAfter(deadline: .now() + delay, execute: item)
    }

    private func recount(sessions: [String: AntigravitySessionSnapshot]) {
        let now = Date()
        let (running, waiting, watchedTranscripts, nextReleaseAt) = self.runningTasks(sessions, now: now)
        let blockingRunningIDs = Set(running.filter(\.blocksTurnCompletion).map(\.id))
        let allActiveRunningIDs = Set(running.filter { !$0.isInterrupted }.map(\.id))
        var unreadIDs = self.tracker.update(
            sessions: sessions,
            activeRunningIDs: blockingRunningIDs,
            waiting: Set(waiting.keys),
            isAntigravityActive: self.isAppActive,
            now: now)
        for id in Array(unreadIDs) where waiting[id] == nil && sessions[id]?.markedAsUnread != true {
            if self.reader.antigravityIsLastStepCancelled(conversationID: id) {
                self.tracker.markCancelledViewed(
                    id: id,
                    lastModifiedSeconds: sessions[id]?.lastModifiedSeconds ?? 0)
                unreadIDs.remove(id)
            }
        }
        let assistantState = self.reader.antigravityAssistantState(reusing: &self.assistantCache, now: now)
        let assistantID = assistantState.provider == .antigravity ? assistantState.sessionID : nil
        if assistantID != self.activeAssistantID {
            NSLog(
                "[DesktopTasks] Antigravity assistant session changed: previous=%@ current=%@",
                self.activeAssistantID ?? "none",
                assistantID ?? "none")
            self.activeAssistantID = assistantID
        }
        if let assistantID {
            unreadIDs.remove(assistantID)
            let viewedSeconds = max(
                sessions[assistantID]?.lastModifiedSeconds ?? 0,
                Int64(floor(now.timeIntervalSince1970)))
            self.tracker.markCancelledViewed(id: assistantID, lastModifiedSeconds: viewedSeconds)
        }
        let pinnedAssistant: DesktopPinnedAssistant? = assistantID.map { id in
            let session = sessions[id]
            let runningTask = running.first { $0.id == id }
            let isLive = runningTask != nil && runningTask?.isInterrupted != true
            let lastViewed = session?.lastUserViewAt ?? .distantPast
            let hasUnseenNotice = if let noticeAt = assistantState.pendingNoticeAt,
                                     assistantState.pendingNoticeTitle != nil
            {
                noticeAt > lastViewed.addingTimeInterval(1)
            } else {
                false
            }
            return DesktopPinnedAssistant(
                platform: .antigravity,
                id: id,
                title: session?.title ?? assistantState.title ?? "AGY助手",
                workspacePath: session?.workspacePath,
                isRunning: isLive,
                isInBackground: isLive && runningTask?.isInBackground == true,
                startedAt: isLive ? runningTask?.startedAt : nil,
                activity: isLive ? runningTask?.activity : nil,
                unreadNotice: hasUnseenNotice ? assistantState.pendingNoticeTitle : nil,
                unreadDetail: hasUnseenNotice ? assistantState.pendingNoticeDetail : nil,
                unreadNoticeAt: hasUnseenNotice ? assistantState.pendingNoticeAt : nil,
                lastPatrolLabel: DesktopUnreadTaskReader.formatPatrolBadge(assistantState.lastPatrolAt, now: now))
        }
        let assistantTasks = assistantID != nil
            ? DesktopUnreadTaskReader.buildAssistantManagedTasks(
                assistantState.tasks,
                sessionHints: assistantState.sessionHints)
            { targetPlatform, originID in
                guard targetPlatform == .antigravity, let s = sessions[originID] else { return nil }
                return (originID, s.title, s.workspacePath)
            }
            : []
        let hiddenIDs: Set<String> = assistantID.map { [$0] } ?? []
        let watchedPaths = Set(watchedTranscripts.values.map(\.path))
        self.transcripts.watch(watchedPaths)
        self.activities.forget(except: watchedPaths)
        self.runningIDs = Set(running.map(\.id))
        self.backgroundIDs = Set(running.filter(\.isInBackground).map(\.id))
        self.waiting = waiting
        self.publishHiddenFromRecent(.antigravity, hiddenIDs)
        self.publishPinnedAssistant(.antigravity, pinnedAssistant)
        self.publishAssistantTasks(.antigravity, assistantTasks)
        self.publish(
            .antigravity,
            self.unreadTasks(unreadIDs, waiting: waiting, sessions: sessions),
            Set(sessions.filter { !$0.value.isArchived && !hiddenIDs.contains($0.key) }.keys),
            self.tracker.state.focusChanges)
        self.publishRunning(.antigravity, running.filter { !hiddenIDs.contains($0.id) })
        self.scheduleBackgroundRelease(at: nextReleaseAt, now: now)
        self.saveTracker()
        if self.isCacheExpiryEnabled {
            let alerts = self.cacheExpiry.scanIfDue(
                sessions: sessions,
                activeRunningIDs: allActiveRunningIDs,
                unreadIDs: unreadIDs,
                waitingIDs: Set(waiting.keys),
                shownSessionID: self.tracker.state.shownSessionID,
                isAppActive: self.isAppActive,
                assistantID: assistantID,
                liveAssistantTasks: assistantState.tasks,
                sessionHints: assistantState.sessionHints,
                watchedOrQueuedIDs: assistantState.watchedOrQueuedIDs,
                archiveOnStopIDs: assistantState.archiveOnStopIDs,
                legacyNotified: assistantState.legacyCacheNotified,
                now: now)
            if !alerts.isEmpty {
                self.publishCacheExpiryAlerts(alerts)
            }
        }
    }

    private func runningTasks(
        _ sessions: [String: AntigravitySessionSnapshot],
        now: Date) -> (
            tasks: [DesktopRunningTask],
            waiting: [String: String],
            transcripts: [String: URL],
            nextReleaseAt: Date?
        )
    {
        var waiting: [String: String] = [:]
        var watchedTranscripts: [String: URL] = [:]
        var nextReleaseAt: Date?
        func recordRelease(_ candidate: Date?) {
            guard let candidate else { return }
            nextReleaseAt = nextReleaseAt.map { min($0, candidate) } ?? candidate
        }
        let externalBackground = ExternalBackgroundTaskReader(directory: self.reader.backgroundTasksDirectory)
            .tasks(platform: TokenPlatform.antigravity.rawValue, now: now)
        self.launch = self.reader.antigravityLaunch(reusing: self.launch)
        let antigravityLaunchedAt = self.launch?.startedAt
        let isAppRunning = antigravityLaunchedAt != nil

        let tasks = sessions.compactMap { id, session -> DesktopRunningTask? in
            guard !session.isArchived else { return nil }
            var externalReleaseAt: Date?
            let externalTask = externalBackground[id].map { task -> DesktopRunningTask in
                let isPreviousTurn = session.lastUserInputAt.map { task.startedAt.addingTimeInterval(1) < $0 } ?? false
                let releaseAt = task.startedAt.addingTimeInterval(
                    DesktopRunningTaskLiveness.backgroundCompletionHoldLimit)
                let blocks = !task.isInterrupted && !isPreviousTurn && now < releaseAt
                if blocks {
                    externalReleaseAt = releaseAt
                }
                return DesktopRunningTask(
                    platform: .antigravity,
                    id: id,
                    title: session.title ?? task.name,
                    startedAt: task.startedAt,
                    activity: task.activity,
                    isInBackground: true,
                    isInterrupted: task.isInterrupted,
                    blocksCompletion: blocks)
            }
            guard isAppRunning, !session.isKilled else {
                recordRelease(externalReleaseAt)
                return externalTask
            }
            let wantsStatusCheck = session.hasActiveRunStatus
                || session.hasActiveDelegation
                || session.notFullyIdle
                || self.waiting[id] != nil
                || self.backgroundIDs.contains(id)
                || session.lastModifiedAt.map({ now.timeIntervalSince($0) < 6 * 60 * 60 }) == true
            guard wantsStatusCheck else {
                recordRelease(externalReleaseAt)
                return externalTask
            }

            var rootTranscript: URL?
            var rootTranscriptSize: UInt64?
            var rootTranscriptModifiedAt: Date?
            var rootTranscriptActivity: String?
            if let transcript = self.reader.antigravityTranscriptURL(conversationID: id),
               let attributes = try? FileManager.default.attributesOfItem(atPath: transcript.path),
               let size = (attributes[.size] as? NSNumber)?.uint64Value,
               let modifiedAt = attributes[.modificationDate] as? Date
            {
                rootTranscript = transcript
                rootTranscriptSize = size
                rootTranscriptModifiedAt = modifiedAt
                if session.hasActiveRunStatus
                    || session.hasActiveDelegation
                    || session.notFullyIdle
                    || self.backgroundIDs.contains(id)
                    || now.timeIntervalSince(modifiedAt) < DesktopRunningTaskLiveness.quietLimit
                {
                    watchedTranscripts[id] = transcript
                }
                if session.hasActiveRunStatus,
                   let candidate = self.turns.antigravityWaitingQuestion(
                       transcript: transcript,
                       size: size,
                       modifiedAt: modifiedAt),
                   self.reader.antigravityIsStepWaiting(
                       conversationID: id,
                       stepIndices: candidate.pendingStepIndices,
                       after: candidate.responseStepIndex)
                {
                    waiting[id] = candidate.question
                    recordRelease(externalReleaseAt)
                    return externalTask
                }
                if session.hasActiveRunStatus || session.notFullyIdle {
                    rootTranscriptActivity = self.activities.activity(in: transcript, size: size)
                }
            }

            // (a) Active foreground execution: root turn active OR active
            // non-auxiliary delegation (`browser`, `research`/`self` subagents,
            // or `swarm` workers including handoff).
            var delegationActivity: String?
            var latestDelegationAt: Date = session.delegation?.lastModifiedAt ?? .distantPast
            if let delegation = session.delegation, !delegation.activeChildren.isEmpty {
                delegationActivity = self.resolveDelegationActivity(
                    delegation,
                    watchedTranscripts: &watchedTranscripts,
                    latestActivityAt: &latestDelegationAt)
            }

            let latestRootAt = max(
                session.lastModifiedAt ?? .distantPast,
                rootTranscriptModifiedAt ?? .distantPast)
            let isRootForeground = session.hasActiveRunStatus
                && now.timeIntervalSince(latestRootAt) < DesktopRunningTaskLiveness.quietLimit
            let isDelegationForeground = session.hasActiveDelegation
                && now.timeIntervalSince(max(latestDelegationAt, latestRootAt)) < DesktopRunningTaskLiveness.quietLimit

            if isRootForeground || isDelegationForeground {
                let activity = if isRootForeground {
                    rootTranscriptActivity ?? delegationActivity
                } else {
                    delegationActivity ?? rootTranscriptActivity
                }
                return DesktopRunningTask(
                    platform: .antigravity,
                    id: id,
                    title: session.title,
                    startedAt: session.lastUserInputAt
                        ?? session.delegation?.startedAt
                        ?? session.lastModifiedAt,
                    activity: activity,
                    isInBackground: false)
            }

            // (b) True background work: external background task snapshots OR
            // root `conversations/<root>.db` `steps.status == 2` (NOT gated on
            // `session.notFullyIdle` so root `IsDaemon: true` tasks stay visible).
            let runningStepIndices = self.reader.antigravityRunningStepIndices(conversationID: id)
            var rootBackgroundTask: (
                startedAt: Date,
                activity: String?,
                blocksCompletion: Bool,
                nextReleaseAt: Date?
            )?
            if let activeStepIndices = runningStepIndices,
               !activeStepIndices.isEmpty,
               let antigravityLaunchedAt,
               let rootTranscript,
               let rootTranscriptSize
            {
                watchedTranscripts[id] = rootTranscript
                rootBackgroundTask = self.activities.runningBackgroundTasks(
                    in: rootTranscript,
                    size: rootTranscriptSize,
                    activeStepIndices: activeStepIndices,
                    after: antigravityLaunchedAt,
                    lastUserInputAt: session.lastUserInputAt,
                    lastUserInputStepIndex: session.lastUserInputStepIndex,
                    now: now)
            }

            if let rootBackgroundTask {
                recordRelease(rootBackgroundTask.nextReleaseAt)
                recordRelease(externalReleaseAt)
                let combinedStartedAt = externalTask?.startedAt.map { min($0, rootBackgroundTask.startedAt) }
                    ?? rootBackgroundTask.startedAt
                let activities = [rootBackgroundTask.activity, externalTask?.activity].compactMap { $0 }
                let blocksCompletion = rootBackgroundTask.blocksCompletion
                    || (externalTask?.blocksTurnCompletion == true)
                return DesktopRunningTask(
                    platform: .antigravity,
                    id: id,
                    title: session.title,
                    startedAt: combinedStartedAt,
                    activity: activities.isEmpty ? nil : activities.joined(separator: " · "),
                    isInBackground: true,
                    isInterrupted: false,
                    blocksCompletion: blocksCompletion)
            }

            if let externalTask {
                recordRelease(externalReleaseAt)
                return externalTask
            }

            // Fallback only when `conversations/<root>.db` could not be opened
            // and `notFullyIdle` comes from the root itself rather than a child.
            if runningStepIndices == nil, session.notFullyIdle, !session.hasAnyActiveChild {
                let fallbackStart = session.lastUserInputAt ?? session.lastModifiedAt
                let releaseAt = fallbackStart?.addingTimeInterval(
                    DesktopRunningTaskLiveness.backgroundCompletionHoldLimit)
                let blocks = releaseAt.map { now < $0 } ?? false
                if blocks {
                    recordRelease(releaseAt)
                }
                return DesktopRunningTask(
                    platform: .antigravity,
                    id: id,
                    title: session.title,
                    startedAt: fallbackStart,
                    activity: rootTranscriptActivity,
                    isInBackground: true,
                    blocksCompletion: blocks)
            }

            return nil
        }.sorted {
            ($0.startedAt ?? .distantPast, $0.id) > ($1.startedAt ?? .distantPast, $1.id)
        }
        return (tasks, waiting, watchedTranscripts, nextReleaseAt)
    }

    private func resolveDelegationActivity(
        _ delegation: AntigravityDelegationSummary,
        watchedTranscripts: inout [String: URL],
        latestActivityAt: inout Date) -> String?
    {
        var childTranscriptActivities: [String: String] = [:]
        for child in delegation.activeChildren {
            guard let childID = child.conversationID,
                  let url = self.reader.antigravityTranscriptURL(conversationID: childID),
                  let attributes = try? FileManager.default.attributesOfItem(atPath: url.path),
                  let size = (attributes[.size] as? NSNumber)?.uint64Value,
                  let modifiedAt = attributes[.modificationDate] as? Date
            else {
                continue
            }
            watchedTranscripts[childID] = url
            if modifiedAt > latestActivityAt {
                latestActivityAt = modifiedAt
            }
            if let activity = self.activities.activity(in: url, size: size) {
                childTranscriptActivities[childID] = activity
            }
        }

        if delegation.isSwarm {
            let swarmWorkers = delegation.activeChildren.filter { $0.kind == .swarmWorker }
            let names = swarmWorkers.compactMap(\.label)
            let activeCount = swarmWorkers.count
            let totalCount = max(delegation.totalSwarmWorkers, activeCount)
            if names.isEmpty {
                return "Swarm (\(activeCount)/\(totalCount))"
            }
            return "Swarm (\(activeCount)/\(totalCount)) · \(names.joined(separator: ", "))"
        }

        if delegation.activeChildren.count == 1, let child = delegation.activeChildren.first {
            let liveActivity = child.conversationID.flatMap { childTranscriptActivities[$0] }
            return Self.formatSingleSubagentSubtitle(child: child, liveActivity: liveActivity)
        }

        let parts = delegation.activeChildren.map { child in
            let liveActivity = child.conversationID.flatMap { childTranscriptActivities[$0] }
            return Self.formatCompactSubagentSubtitle(child: child, liveActivity: liveActivity)
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    private static func formatSingleSubagentSubtitle(
        child: AntigravityDelegatedChild,
        liveActivity: String?) -> String
    {
        switch child.kind {
        case .browser:
            let detail = Self.strippingPrefix("Browser · ", from: liveActivity ?? child.label)
            return detail.map { "Browser · \($0)" } ?? "Browser"
        case .subagent, .swarmWorker:
            let role = Self.strippingPrefix("Subagent · ", from: child.label) ?? "agent"
            let cleanLive = Self.strippingPrefix("Subagent · ", from: liveActivity)
            if let cleanLive, cleanLive != role {
                return "Subagent · \(role) · \(cleanLive)"
            }
            return "Subagent · \(role)"
        }
    }

    private static func formatCompactSubagentSubtitle(
        child: AntigravityDelegatedChild,
        liveActivity: String?) -> String
    {
        switch child.kind {
        case .browser:
            let detail = Self.strippingPrefix("Browser · ", from: child.label ?? liveActivity)
            return detail.map { "Browser · \($0)" } ?? "Browser"
        case .subagent, .swarmWorker:
            let role = Self.strippingPrefix("Subagent · ", from: child.label) ?? "agent"
            return "Subagent · \(role)"
        }
    }

    private static func strippingPrefix(_ prefix: String, from value: String?) -> String? {
        DesktopUnreadTaskReader.strippingAssistantPrefix(prefix, from: value)
    }

    private func unreadTasks(
        _ ids: Set<String>,
        waiting: [String: String],
        sessions: [String: AntigravitySessionSnapshot]) -> [DesktopUnreadTask]
    {
        ids.compactMap { id -> DesktopUnreadTask? in
            guard let session = sessions[id] else { return nil }
            let turn = self.reader.antigravityTranscriptURL(conversationID: id).map {
                self.turns.antigravityTurn(transcriptURL: $0, fallbackPreview: session.preview)
            }
            return DesktopUnreadTask(
                platform: .antigravity,
                id: id,
                title: session.title,
                prompt: turn?.prompt,
                reply: turn?.reply,
                askQuestion: waiting[id],
                turnDuration: turn?.duration,
                workspacePath: session.workspacePath,
                updatedAt: session.lastModifiedAt,
                parentID: session.parentConversationID)
        }.sorted {
            ($0.updatedAt ?? .distantPast, $0.id) > ($1.updatedAt ?? .distantPast, $1.id)
        }
    }

    private func restoreTrackerIfNeeded() {
        guard !self.hasRestoredTracker else { return }
        self.hasRestoredTracker = true
        guard let url = self.stateURL,
              let data = try? Data(contentsOf: url),
              let state = try? JSONDecoder().decode(AntigravityUnreadTracker.State.self, from: data)
        else {
            return
        }
        self.tracker = AntigravityUnreadTracker(restoring: state)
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
            NSLog("TokenBar could not save the Antigravity unread state: %@", String(describing: error))
        }
    }
}
