import CryptoKit
import Foundation
import SQLite3

extension DesktopUnreadTaskReader {
    /// Codex Desktop >= 0.173 stores local unread state in `state_*.sqlite`'s
    /// `thread_read_receipts` (`first_unread_turn IS NOT NULL`), falling back
    /// to `.codex-global-state.json` on older builds without that table.
    /// The list is filtered against visible unarchived threads, and threads
    /// with an unanswered question (`waiting`) stay included even while running.
    func codexUnreadTasks(
        turns: DesktopUnreadTurnReader,
        waiting: [String: (question: String, askedAt: Date?)] = [:]) -> [DesktopUnreadTask]
    {
        var threadIDs = Set(waiting.keys)
        if let dbUnreadIDs = self.codexDatabaseUnreadThreadIDs() {
            threadIDs.formUnion(dbUnreadIDs)
        } else {
            let stateURL = self.codexHome.appendingPathComponent(
                ".codex-global-state.json",
                isDirectory: false)
            if let data = try? Data(contentsOf: stateURL),
               let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               let readState = object["electron-thread-read-state-v1"] as? [String: Any],
               let identities = readState["unreadByIdentity"] as? [String: Any]
            {
                let hostMaps: [Any] = if let identity = self.codexIdentityKey() {
                    identities[identity].map { [$0] } ?? []
                } else {
                    Array(identities.values)
                }
                for case let hosts as [String: Any] in hostMaps {
                    for (hostKey, ids) in hosts where hostKey.hasPrefix("local:") {
                        for case let id as String in ids as? [Any] ?? [] {
                            threadIDs.insert(id)
                        }
                    }
                }
            }
        }
        guard !threadIDs.isEmpty else { return [] }
        return self.visibleCodexThreads(.ids(threadIDs)).map { thread in
            let turn = thread.rolloutPath.map {
                turns.codexTurn(rolloutURL: URL(fileURLWithPath: $0))
            }
            let pending = waiting[thread.id]
            let updatedAt: Date? = switch (thread.updatedAt, pending?.askedAt) {
            case let (lhs?, rhs?): max(lhs, rhs)
            case let (lhs?, nil): lhs
            case let (nil, rhs?): rhs
            case (nil, nil): nil
            }
            return DesktopUnreadTask(
                platform: .codex,
                id: thread.id,
                title: thread.title,
                prompt: turn?.prompt ?? thread.firstPrompt,
                reply: turn?.reply,
                askQuestion: pending?.question,
                turnDuration: turn?.duration,
                workspacePath: thread.workspacePath,
                updatedAt: updatedAt)
        }.sorted {
            ($0.updatedAt ?? .distantPast, $0.id) > ($1.updatedAt ?? .distantPast, $1.id)
        }
    }

    /// Codex Desktop keys ChatGPT sign-ins by
    /// `sha256(JSON.stringify(["chatgpt", accountId, userId]))`.
    private func codexIdentityKey() -> String? {
        let authURL = self.codexHome.appendingPathComponent("auth.json", isDirectory: false)
        guard let data = try? Data(contentsOf: authURL),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let tokens = object["tokens"] as? [String: Any],
              let idToken = tokens["id_token"] as? String,
              let claims = Self.jwtClaims(idToken)
        else {
            return nil
        }
        let auth = claims["https://api.openai.com/auth"] as? [String: Any]
        guard let accountID = (tokens["account_id"] as? String)
            ?? (auth?["chatgpt_account_id"] as? String),
            let userID = (auth?["chatgpt_user_id"] as? String)
            ?? (auth?["user_id"] as? String),
            let identity = try? JSONSerialization.data(
                withJSONObject: ["chatgpt", accountID, userID],
                options: [.withoutEscapingSlashes])
        else {
            return nil
        }
        return SHA256.hash(data: identity).map { String(format: "%02x", $0) }.joined()
    }

    private static func jwtClaims(_ token: String) -> [String: Any]? {
        let parts = token.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count >= 2 else { return nil }
        var payload = parts[1]
            .replacingOccurrences(of: "-", with: "+")
            .replacingOccurrences(of: "_", with: "/")
        payload += String(repeating: "=", count: (4 - payload.count % 4) % 4)
        guard let data = Data(base64Encoded: payload) else { return nil }
        return try? JSONSerialization.jsonObject(with: data) as? [String: Any]
    }

    private struct CodexThread {
        let id: String
        let title: String?
        let firstPrompt: String?
        let workspacePath: String?
        let rolloutPath: String?
        let updatedAt: Date?
        let isHeadlessExec: Bool
    }

    /// Codex threads that ran a turn since a moment, which includes every
    /// thread still running one, and the rollouts their next turn writes to.
    func codexRunningTasks(
        states: CodexTurnStateReader,
        waitingIDs: Set<String> = [],
        now: Date)
        -> (
            tasks: [DesktopRunningTask],
            waiting: [String: (question: String, askedAt: Date?)],
            rollouts: Set<String>
        )
    {
        let background = ExternalBackgroundTaskReader(directory: self.backgroundTasksDirectory)
            .tasks(platform: TokenPlatform.codex.rawValue, now: now)
        var threads = self.visibleCodexThreads(.updatedSince(now.addingTimeInterval(-24 * 60 * 60)))
        let olderIDs = Set(background.keys).union(waitingIDs).subtracting(threads.map(\.id))
        if !olderIDs.isEmpty {
            threads += self.visibleCodexThreads(.ids(olderIDs))
        }
        let rollouts = Set(threads.compactMap(\.rolloutPath))
        states.forget(except: rollouts)
        var waiting: [String: (question: String, askedAt: Date?)] = [:]
        let tasks = threads.compactMap { thread -> DesktopRunningTask? in
            let backgroundTask = background[thread.id].map { task in
                DesktopRunningTask(
                    platform: .codex, id: thread.id, title: thread.title ?? task.name,
                    startedAt: task.startedAt, activity: task.activity,
                    isInBackground: true, isInterrupted: task.isInterrupted)
            }
            guard let path = thread.rolloutPath,
                  let attributes = try? FileManager.default.attributesOfItem(atPath: path),
                  let size = (attributes[.size] as? NSNumber)?.uint64Value,
                  let modifiedAt = attributes[.modificationDate] as? Date
            else {
                return backgroundTask
            }
            let isRecent = now.timeIntervalSince(modifiedAt) < DesktopRunningTaskLiveness.quietLimit
            guard isRecent || waitingIDs.contains(thread.id) else {
                return backgroundTask
            }
            let state = states.state(
                of: URL(fileURLWithPath: path),
                size: size,
                defaultIsHeadlessExec: thread.isHeadlessExec)
            if let question = state.askQuestion {
                waiting[thread.id] = (question, state.askedAt ?? modifiedAt)
            }
            guard isRecent, state.isRunning else { return backgroundTask }
            return DesktopRunningTask(
                platform: .codex,
                id: thread.id,
                title: thread.title,
                startedAt: state.startedAt,
                activity: state.activity)
        }
        return (tasks, waiting, rollouts)
    }

    private enum CodexThreadFilter {
        case ids(Set<String>)
        case updatedSince(Date)
    }

    private func visibleCodexThreads(_ filter: CodexThreadFilter) -> [CodexThread] {
        guard let databaseURL = self.codexStateDatabaseURL() else { return [] }
        var database: OpaquePointer?
        defer { sqlite3_close(database) }
        guard sqlite3_open_v2(databaseURL.path, &database, SQLITE_OPEN_READONLY, nil) == SQLITE_OK else {
            return []
        }
        sqlite3_busy_timeout(database, 1000)

        // Older thread databases lack the columns Codex added later, such as the
        // generated `name` the sidebar shows in place of the first prompt.
        let columns = Self.columnNames(of: "threads", in: database)
        func column(_ name: String) -> String {
            columns.contains(name) ? name : "NULL"
        }
        let updatedAt = "COALESCE(\(column("updated_at_ms")), \(column("updated_at")) * 1000)"
        let condition = switch filter {
        case let .ids(ids):
            "id IN (\(Array(repeating: "?", count: ids.count).joined(separator: ",")))"
        case .updatedSince:
            "\(updatedAt) >= ?"
        }
        let sql = """
            SELECT id, \(column("name")), \(column("title")), \(column("cwd")),
                   \(column("rollout_path")), \(updatedAt), \(column("source")), \(column("originator"))
            FROM threads
            WHERE archived = 0
              AND COALESCE(source, '') NOT LIKE '{"subagent"%'
              AND \(condition)
            ORDER BY 6 DESC
            """
        var statement: OpaquePointer?
        defer { sqlite3_finalize(statement) }
        guard sqlite3_prepare_v2(database, sql, -1, &statement, nil) == SQLITE_OK else {
            return []
        }
        switch filter {
        case let .ids(ids):
            for (index, id) in ids.enumerated() {
                sqlite3_bind_text(statement, Int32(index + 1), id, -1, Self.sqliteTransient)
            }
        case let .updatedSince(date):
            sqlite3_bind_int64(statement, 1, Int64(date.timeIntervalSince1970 * 1000))
        }
        var threads: [CodexThread] = []
        while sqlite3_step(statement) == SQLITE_ROW {
            guard let id = Self.text(statement, 0) else { continue }
            let firstPrompt = Self.text(statement, 2).flatMap(DesktopUnreadTurnReader.flattened)
            let updatedAtMs = sqlite3_column_type(statement, 5) == SQLITE_NULL
                ? nil
                : sqlite3_column_int64(statement, 5)
            threads.append(CodexThread(
                id: id,
                title: Self.text(statement, 1).flatMap(DesktopUnreadTurnReader.flattened) ?? firstPrompt,
                firstPrompt: firstPrompt,
                workspacePath: Self.text(statement, 3),
                rolloutPath: Self.text(statement, 4),
                updatedAt: updatedAtMs.map { Date(timeIntervalSince1970: TimeInterval($0) / 1000) },
                isHeadlessExec: Self.isHeadlessExecThread(
                    source: Self.text(statement, 6),
                    originator: Self.text(statement, 7))))
        }
        return threads
    }

    private static func isHeadlessExecThread(source: String?, originator: String?) -> Bool {
        source == "exec" || originator == "codex_exec"
    }

    private func codexDatabaseUnreadThreadIDs() -> Set<String>? {
        guard let databaseURL = self.codexStateDatabaseURL() else { return nil }
        var database: OpaquePointer?
        defer { sqlite3_close(database) }
        guard Self.openReadonlySQLite(at: databaseURL, probeTable: "threads", into: &database) else {
            return nil
        }
        let receiptColumns = Self.columnNames(of: "thread_read_receipts", in: database)
        guard receiptColumns.contains("thread_id"),
              receiptColumns.contains("first_unread_turn")
        else {
            return nil
        }
        let sql = """
            SELECT thread_id
            FROM thread_read_receipts
            WHERE first_unread_turn IS NOT NULL
              AND first_unread_turn != ''
            """
        var statement: OpaquePointer?
        defer { sqlite3_finalize(statement) }
        guard sqlite3_prepare_v2(database, sql, -1, &statement, nil) == SQLITE_OK else {
            return nil
        }
        var ids = Set<String>()
        while sqlite3_step(statement) == SQLITE_ROW {
            if let id = Self.text(statement, 0) {
                ids.insert(id)
            }
        }
        return ids
    }

    func codexStateDatabaseURL() -> URL? {
        guard let names = try? FileManager.default.contentsOfDirectory(atPath: self.codexHome.path) else {
            return nil
        }
        let newest = names.compactMap { name -> (version: Int, name: String)? in
            guard name.hasPrefix("state_"),
                  name.hasSuffix(".sqlite"),
                  let version = Int(name.dropFirst("state_".count).dropLast(".sqlite".count))
            else {
                return nil
            }
            return (version, name)
        }.max { $0.version < $1.version }
        return newest.map { self.codexHome.appendingPathComponent($0.name, isDirectory: false) }
    }

    func visibleCodexThreadIDs() -> Set<String>? {
        guard let databaseURL = self.codexStateDatabaseURL() else { return nil }
        var database: OpaquePointer?
        defer { sqlite3_close(database) }
        guard sqlite3_open_v2(databaseURL.path, &database, SQLITE_OPEN_READONLY, nil) == SQLITE_OK else {
            return nil
        }
        sqlite3_busy_timeout(database, 1000)
        let sql = """
            SELECT id
            FROM threads
            WHERE archived = 0
              AND COALESCE(source, '') NOT LIKE '{"subagent"%'
            """
        var statement: OpaquePointer?
        defer { sqlite3_finalize(statement) }
        guard sqlite3_prepare_v2(database, sql, -1, &statement, nil) == SQLITE_OK else {
            return nil
        }
        var ids = Set<String>()
        while sqlite3_step(statement) == SQLITE_ROW {
            if let id = Self.text(statement, 0) {
                ids.insert(id)
            }
        }
        return ids
    }
}

final class CodexDesktopTaskSource: DesktopPlatformTaskSource, @unchecked Sendable {
    let platform = TokenPlatform.codex

    private let queue: DispatchQueue
    private let reader: DesktopUnreadTaskReader
    private let turns: DesktopUnreadTurnReader
    private let publish: DesktopPlatformPublish
    private let publishRunning: DesktopPlatformPublishRunning

    private let turnStates = CodexTurnStateReader()
    private var rootPrefix: String?
    private var statePaths: Set<String> = []
    private var sessionsPrefix: String?
    private var runningIDs: Set<String> = []
    private var waiting: [String: (question: String, askedAt: Date?)] = [:]

    private var generation: UInt64 = 0
    private var isEnabled = false
    private var appendRecountScheduled = false
    private var stateRecountScheduled = false

    private lazy var rollouts = AppendedFileWatcher(queue: self.queue) { [weak self] in
        self?.scheduleAppendRecount()
    }
    private lazy var stateFiles = AppendedFileWatcher(queue: self.queue) { [weak self] in
        self?.scheduleStateRecount()
    }

    init(
        queue: DispatchQueue,
        reader: DesktopUnreadTaskReader,
        turns: DesktopUnreadTurnReader,
        publish: @escaping DesktopPlatformPublish,
        publishRunning: @escaping DesktopPlatformPublishRunning)
    {
        self.queue = queue
        self.reader = reader
        self.turns = turns
        self.publish = publish
        self.publishRunning = publishRunning
    }

    func start() {
        self.isEnabled = true
        self.recountRunning()
        self.recountFull()
    }

    func stopWatching() {
        self.isEnabled = false
        self.generation &+= 1
        self.appendRecountScheduled = false
        self.stateRecountScheduled = false
        self.rollouts.watch([])
        self.stateFiles.watch([])
        self.turnStates.forget(except: [])
        self.runningIDs = []
        self.waiting = [:]
    }

    func watchRoots() -> [String] {
        guard let root = DesktopUnreadTaskWatcher.canonicalPath(self.reader.codexHome) else {
            self.rootPrefix = nil
            self.statePaths = []
            self.sessionsPrefix = nil
            return []
        }
        self.rootPrefix = root + "/"
        self.statePaths = [
            root + "/.codex-global-state.json",
            root + "/auth.json",
        ]
        self.sessionsPrefix = root + "/sessions/"
        return [root]
    }

    func matchEvent(path: String) -> DesktopEventMatch {
        if self.statePaths.contains(path) {
            return .full
        }
        if let root = self.rootPrefix,
           path.hasPrefix(root),
           let name = path.dropFirst(root.count).split(separator: "/").first,
           name.hasPrefix("state_"),
           name.hasSuffix(".sqlite") || name.hasSuffix(".sqlite-wal")
        {
            return .full
        }
        if let prefix = self.sessionsPrefix, path.hasPrefix(prefix) {
            return .runningOnly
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
            self.recountRunning()
        }
    }

    func handleExternalBackgroundChange() {
        guard self.isEnabled else { return }
        self.recountRunning()
    }

    func recountFull() {
        guard self.isEnabled else { return }
        self.watchStateFiles()
        self.publish(
            .codex,
            self.reader.codexUnreadTasks(turns: self.turns, waiting: self.waiting),
            self.reader.visibleCodexThreadIDs(),
            nil)
    }

    func recountPeriodic() {
        self.recountRunning()
    }

    func setAppActive(_ isActive: Bool) {}

    func markViewed(id: String, at date: Date) {}

    private func watchStateFiles() {
        guard let dbURL = self.reader.codexStateDatabaseURL() else {
            self.stateFiles.watch([])
            return
        }
        let candidates = [dbURL.path, dbURL.path + "-wal"]
        self.stateFiles.watch(Set(candidates.filter { FileManager.default.fileExists(atPath: $0) }))
    }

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

    /// A finished turn is when Codex notifies and marks the thread unread, so
    /// the unread state is read then and once more after Codex writes it.
    private func recountRunning() {
        guard self.isEnabled else { return }
        let (running, waiting, rollouts) = self.reader.codexRunningTasks(
            states: self.turnStates,
            waitingIDs: Set(self.waiting.keys),
            now: Date())
        self.rollouts.watch(rollouts)
        let runningIDs = Set(running.map(\.id))
        let finishedTurn = !self.runningIDs.subtracting(runningIDs).isEmpty
        let waitingChanged = waiting.count != self.waiting.count
            || waiting.contains { key, value in
                guard let previous = self.waiting[key] else { return true }
                return previous.question != value.question || previous.askedAt != value.askedAt
            }
        self.runningIDs = runningIDs
        self.waiting = waiting
        self.publishRunning(.codex, running)
        guard finishedTurn || waitingChanged else { return }
        self.recountFull()
        if finishedTurn {
            let token = self.generation
            self.queue.asyncAfter(deadline: .now() + 1.5) { [weak self] in
                guard let self, self.isEnabled, self.generation == token else { return }
                self.recountFull()
            }
        }
    }
}
