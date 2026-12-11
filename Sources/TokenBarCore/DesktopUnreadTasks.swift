import CoreServices
import Foundation
import Observation
import SQLite3

/// One finished task that a desktop app's sidebar still marks as unread, or a
/// task waiting on a question for the user.
public struct DesktopUnreadTask: Equatable, Identifiable, Sendable {
    public let platform: TokenPlatform
    /// The Codex thread ID, Claude Desktop session ID, or Antigravity
    /// conversation ID.
    public let id: String
    public let title: String?
    /// The last prompt the user sent in the task, flattened to one line.
    public let prompt: String?
    /// The opening text of the reply that finished the task, without Markdown.
    public let reply: String?
    /// The question or review request waiting for the user's answer.
    public let askQuestion: String?
    /// How long the task's last turn ran.
    public let turnDuration: TimeInterval?
    public let workspacePath: String?
    public let updatedAt: Date?
    /// Parent root conversation ID when this task is an Antigravity side question.
    public let parentID: String?

    public init(
        platform: TokenPlatform,
        id: String,
        title: String?,
        prompt: String?,
        reply: String?,
        askQuestion: String? = nil,
        turnDuration: TimeInterval?,
        workspacePath: String?,
        updatedAt: Date?,
        parentID: String? = nil)
    {
        self.platform = platform
        self.id = id
        self.title = title
        self.prompt = prompt
        self.reply = reply
        self.askQuestion = askQuestion
        self.turnDuration = turnDuration
        self.workspacePath = workspacePath
        self.updatedAt = updatedAt
        self.parentID = parentID
    }
}

/// Pinned Antigravity assistant session surfaced at a fixed slot on the desktop card.
public struct DesktopPinnedAssistant: Equatable, Sendable {
    public let platform: TokenPlatform
    public let id: String
    public let title: String
    public let workspacePath: String?
    public let isRunning: Bool
    public let isInBackground: Bool
    public let startedAt: Date?
    public let activity: String?
    public let unreadNotice: String?
    public let unreadDetail: String?
    public let unreadNoticeAt: Date?
    public let lastPatrolLabel: String?

    public init(
        platform: TokenPlatform = .antigravity,
        id: String,
        title: String,
        workspacePath: String? = nil,
        isRunning: Bool = false,
        isInBackground: Bool = false,
        startedAt: Date? = nil,
        activity: String? = nil,
        unreadNotice: String? = nil,
        unreadDetail: String? = nil,
        unreadNoticeAt: Date? = nil,
        lastPatrolLabel: String? = nil)
    {
        self.platform = platform
        self.id = id
        self.title = title
        self.workspacePath = workspacePath
        self.isRunning = isRunning
        self.isInBackground = isInBackground
        self.startedAt = startedAt
        self.activity = activity
        self.unreadNotice = unreadNotice
        self.unreadDetail = unreadDetail
        self.unreadNoticeAt = unreadNoticeAt
        self.lastPatrolLabel = lastPatrolLabel
    }
}

/// Long-running background task managed by the pinned AGY assistant (`assistant/state.json`),
/// decoupled from the origin session's own foreground/background turn lifecycle.
public struct DesktopAssistantManagedTask: Equatable, Identifiable, Sendable {
    public let id: String
    public let platform: TokenPlatform
    public let originSessionID: String?
    public let originSessionTitle: String?
    public let name: String
    public let detail: String?
    public let workspacePath: String?
    public let logPath: String?
    public let startedAt: Date?

    public init(
        id: String,
        platform: TokenPlatform = .antigravity,
        originSessionID: String? = nil,
        originSessionTitle: String? = nil,
        name: String,
        detail: String? = nil,
        workspacePath: String? = nil,
        logPath: String? = nil,
        startedAt: Date? = nil)
    {
        self.id = id
        self.platform = platform
        self.originSessionID = originSessionID
        self.originSessionTitle = originSessionTitle
        self.name = name
        self.detail = detail
        self.workspacePath = workspacePath
        self.logPath = logPath
        self.startedAt = startedAt
    }
}

/// A desktop app's window started showing a session, or `nil` for anything else.
struct DesktopFocusChange: Codable, Equatable, Sendable {
    let sessionID: String?
    let at: Date
}

typealias ClaudeFocusChange = DesktopFocusChange

struct AssistantGateMeta: Codable, Equatable, Sendable {
    var enabled: Bool = false
    var provider: String?
    var sessionId: String?
}

struct AssistantGateEntry: Codable, Equatable, Sendable {
    var platform: String = ""
    var sessionId: String = ""
    var status: String = ""
    var activity: String?
    var turnCompletedAtMs: Int64?
    var updatedAtMs: Int64 = 0
    var expiresAtMs: Int64 = 0
}

struct AssistantGateSnapshot: Codable, Equatable, Sendable {
    var assistant = AssistantGateMeta()
    var gates: [String: AssistantGateEntry] = [:]

    static func defaultURL(environment: [String: String]) -> URL {
        if let custom = environment["TOKENBAR_ASSISTANT_GATE_PATH"], !custom.isEmpty {
            return URL(fileURLWithPath: custom, isDirectory: false)
        }
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Application Support", isDirectory: true)
        return base
            .appendingPathComponent("TokenBar", isDirectory: true)
            .appendingPathComponent("assistant-gate.json", isDirectory: false)
    }

    static func load(from url: URL) -> AssistantGateSnapshot {
        guard let info = try? url.resourceValues(forKeys: [.fileSizeKey, .isRegularFileKey]),
              info.isRegularFile == true,
              (info.fileSize ?? .max) <= 256 * 1024,
              let data = try? Data(contentsOf: url),
              let decoded = try? JSONDecoder().decode(AssistantGateSnapshot.self, from: data)
        else {
            return AssistantGateSnapshot()
        }
        return decoded
    }
}

/// Tracks finished desktop tasks that each app's sidebar still marks as unread,
/// along with foreground running turns and true background tasks.
@MainActor
@Observable
public final class DesktopUnreadTaskMonitor {
    /// Unread tasks per platform, most recently updated first.
    public private(set) var tasks: [TokenPlatform: [DesktopUnreadTask]] = [:]
    /// Tasks still running a turn per platform, most recently started first.
    public private(set) var running: [TokenPlatform: [DesktopRunningTask]] = [:]
    /// Session IDs excluded from completed/recent card lists per platform (such as pinned AGY assistant).
    public private(set) var hiddenFromRecent: [TokenPlatform: Set<String>] = [:]
    /// Active pinned AGY assistant session, when enabled.
    public private(set) var pinnedAssistant: DesktopPinnedAssistant?
    /// Active long-running tasks currently managed by the AGY assistant.
    public private(set) var assistantManagedTasks: [DesktopAssistantManagedTask] = []
    @ObservationIgnored public var cacheExpiryAlertHandler: (([DesktopCacheExpiryAlert]) -> Void)?

    /// A time an app was in front.
    private struct Visit {
        let start: Date
        var end: Date?
    }

    private struct HeldTask {
        let task: DesktopUnreadTask
        let since: Date
    }

    /// How long an app has to stay in front for the task it shows to count as read.
    static let readDwell: TimeInterval = 3
    /// An app can write the read state of a task opened from TokenBar a while later.
    static let readLag: TimeInterval = 60
    /// Claude's log reaches back a few hours, so older visits are not kept.
    static let visitHistoryLimit: TimeInterval = 4 * 60 * 60
    /// How long Claude can take to switch to a session opened from TokenBar.
    static let claudeOpenSwitchLag: TimeInterval = 10
    /// Bounds a hold on a task read where TokenBar cannot see, such as on another device.
    static let holdLimit: TimeInterval = 24 * 60 * 60

    @ObservationIgnored private let reader: DesktopUnreadTaskReader
    @ObservationIgnored private var watcher: DesktopUnreadTaskWatcher?
    @ObservationIgnored private var enabledPlatforms: Set<TokenPlatform> = Set(DesktopUnreadTaskReader.platforms)

    @ObservationIgnored private let claudeTrackerStateURL: URL?
    @ObservationIgnored private let antigravityTrackerStateURL: URL?
    @ObservationIgnored private var isClaudeActive = true
    @ObservationIgnored private var isAntigravityActive = true
    @ObservationIgnored private var isCacheExpiryEnabled = true
    /// The unread tasks each app reports, before held tasks are added.
    @ObservationIgnored private var reported: [TokenPlatform: [DesktopUnreadTask]] = [:]
    /// Tasks an app marked read before the user saw them.
    @ObservationIgnored private var held: [TokenPlatform: [String: HeldTask]] = [:]
    /// The sessions that still exist unarchived, for an app that tells.
    @ObservationIgnored private var existing: [TokenPlatform: Set<String>] = [:]
    /// Each app's recent visits, oldest first, the last one possibly still going.
    @ObservationIgnored private var visits: [TokenPlatform: [Visit]] = [:]
    /// Claude's focus changes, read again only when its log grows.
    @ObservationIgnored private var claudeFocusCache: (logSize: UInt64, changes: [DesktopFocusChange])?
    /// Antigravity's focus changes, updated when its annotations or opened tasks change.
    @ObservationIgnored private var antigravityFocus: [DesktopFocusChange] = []
    /// Tasks opened from TokenBar, which count as read as soon as their app shows them.
    @ObservationIgnored private var openedAt: [TokenPlatform: [String: Date]] = [:]
    @ObservationIgnored private var openedAssistantAt: [TokenPlatform: Date] = [:]
    @ObservationIgnored private var pinnedAssistantsByPlatform: [TokenPlatform: DesktopPinnedAssistant] = [:]
    @ObservationIgnored private var assistantTasksByPlatform: [TokenPlatform: [DesktopAssistantManagedTask]] = [:]
    /// Sessions opened from TokenBar per platform, oldest first. Claude and
    /// Antigravity record the switch to one like a switch the user makes.
    @ObservationIgnored private var opens: [TokenPlatform: [(id: String, at: Date)]] = [:]
    @ObservationIgnored private var rawRunning: [TokenPlatform: [DesktopRunningTask]] = [:]
    @ObservationIgnored private var assistantGate = AssistantGateSnapshot()
    @ObservationIgnored private var releaseChecks: [TokenPlatform: Task<Void, Never>] = [:]
    @ObservationIgnored private var openLagChecks: [TokenPlatform: Task<Void, Never>] = [:]
    @ObservationIgnored private var gateExpiryChecks: [TokenPlatform: Task<Void, Never>] = [:]

    public init(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        claudeTrackerStateURL: URL? = DesktopUnreadTaskMonitor.defaultClaudeTrackerStateURL(),
        antigravityTrackerStateURL: URL? = DesktopUnreadTaskMonitor.defaultAntigravityTrackerStateURL())
    {
        self.reader = DesktopUnreadTaskReader(environment: environment)
        self.claudeTrackerStateURL = claudeTrackerStateURL
        self.antigravityTrackerStateURL = antigravityTrackerStateURL
    }

    public nonisolated static func defaultClaudeTrackerStateURL() -> URL {
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? FileManager.default.homeDirectoryForCurrentUser
        return base
            .appendingPathComponent("TokenBar", isDirectory: true)
            .appendingPathComponent("claude-unread-state.json", isDirectory: false)
    }

    public nonisolated static func defaultAntigravityTrackerStateURL() -> URL {
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? FileManager.default.homeDirectoryForCurrentUser
        return base
            .appendingPathComponent("TokenBar", isDirectory: true)
            .appendingPathComponent("antigravity-unread-state.json", isDirectory: false)
    }

    public var counts: [TokenPlatform: Int] {
        var result = self.tasks.mapValues(\.count)
        if let assistant = self.pinnedAssistant,
           assistant.unreadNotice != nil,
           self.enabledPlatforms.contains(assistant.platform)
        {
            result[assistant.platform, default: 0] += 1
        }
        return result
    }

    public func count(for platform: TokenPlatform) -> Int {
        let base = self.tasks[platform]?.count ?? 0
        let assistantExtra = (self.pinnedAssistant?.platform == platform && self.pinnedAssistant?.unreadNotice != nil) ? 1 : 0
        return base + assistantExtra
    }

    public nonisolated static let claudeBundleIdentifier = "com.anthropic.claudefordesktop"
    public nonisolated static let codexBundleIdentifier = "com.openai.codex"
    public nonisolated static let antigravityBundleIdentifier = "com.google.antigravity"
    public nonisolated static let workBuddyBundleIdentifier = "com.tencent.workbuddy.mac"
    public nonisolated static let withBundleIdentifier = "com.tencent.with"
    public nonisolated static let openCodeBundleIdentifier = "ai.opencode.desktop"

    private nonisolated static let platformByBundleIdentifier: [String: TokenPlatform] = [
        claudeBundleIdentifier: .claude,
        codexBundleIdentifier: .codex,
        antigravityBundleIdentifier: .antigravity,
        workBuddyBundleIdentifier: .workbuddy,
        withBundleIdentifier: .with,
        openCodeBundleIdentifier: .opencode,
    ]

    /// Updates the set of desktop platforms actively watched and surfaced.
    public func setEnabledPlatforms(_ platforms: Set<TokenPlatform>) {
        let next = platforms.intersection(DesktopUnreadTaskReader.platforms)
        guard next != self.enabledPlatforms else { return }
        let disabled = self.enabledPlatforms.subtracting(next)
        self.enabledPlatforms = next
        NSLog(
            "[DesktopTasks] Enabled platforms updated: enabled=%@ disabled=%@",
            next.map(\.rawValue).sorted().joined(separator: ","),
            disabled.map(\.rawValue).sorted().joined(separator: ","))
        for platform in disabled {
            self.tasks.removeValue(forKey: platform)
            self.running.removeValue(forKey: platform)
            self.rawRunning.removeValue(forKey: platform)
            self.hiddenFromRecent.removeValue(forKey: platform)
            self.reported.removeValue(forKey: platform)
            self.held.removeValue(forKey: platform)
            self.existing.removeValue(forKey: platform)
            self.openedAt.removeValue(forKey: platform)
            self.opens.removeValue(forKey: platform)
            self.visits.removeValue(forKey: platform)
            self.releaseChecks.removeValue(forKey: platform)?.cancel()
            self.openLagChecks.removeValue(forKey: platform)?.cancel()
            self.gateExpiryChecks.removeValue(forKey: platform)?.cancel()
            if platform == .antigravity {
                self.antigravityFocus = []
            } else if platform == .claude {
                self.claudeFocusCache = nil
            }
            self.pinnedAssistantsByPlatform.removeValue(forKey: platform)
            self.assistantTasksByPlatform.removeValue(forKey: platform)
        }
        self.recomputePinnedAssistant()
        self.watcher?.setEnabledPlatforms(next)
    }

    public func setFrontmostApplication(_ bundleIdentifier: String?) {
        let matched = bundleIdentifier.flatMap { Self.platformByBundleIdentifier[$0] }
        let platform = matched.flatMap { self.enabledPlatforms.contains($0) ? $0 : nil }
        let now = Date()
        for (other, history) in self.visits where other != platform {
            guard let last = history.indices.last, history[last].end == nil else { continue }
            self.visits[other]?[last].end = now
            self.releaseChecks.removeValue(forKey: other)?.cancel()
        }
        if let platform, self.visits[platform]?.last.map({ $0.end != nil }) ?? true {
            self.visits[platform] = (self.visits[platform] ?? []).filter {
                now.timeIntervalSince($0.end ?? now) < Self.visitHistoryLimit
            } + [Visit(start: now)]
            self.scheduleReleaseCheck(for: platform)
        }
        let isClaudeActive = matched == .claude
        if isClaudeActive != self.isClaudeActive {
            self.isClaudeActive = isClaudeActive
            self.watcher?.setAppActive(isClaudeActive, for: .claude)
            if isClaudeActive,
               let assistant = self.pinnedAssistantsByPlatform[.claude],
               let noticeAt = assistant.unreadNoticeAt,
               now > noticeAt.addingTimeInterval(2),
               self.reader.claudeShownSession() == .session(assistant.id)
            {
                self.openedAssistantAt[.claude] = max(now, noticeAt)
                self.recomputePinnedAssistant()
            }
        }
        let isAntigravityActive = matched == .antigravity
        if isAntigravityActive != self.isAntigravityActive {
            self.isAntigravityActive = isAntigravityActive
            self.watcher?.setAppActive(isAntigravityActive, for: .antigravity)
        }
    }

    /// A task opened from TokenBar is read once its app shows it, however
    /// briefly.
    public func markOpened(platform: TokenPlatform, id: String) {
        guard self.enabledPlatforms.contains(platform) else { return }
        let now = Date()
        let reportedTask = self.reported[platform]?.first(where: { $0.id == id })
        let heldTask = self.held[platform]?[id]?.task
        let currentUpdatedAt = reportedTask?.updatedAt ?? heldTask?.updatedAt
        let focusID = reportedTask?.parentID ?? heldTask?.parentID ?? id
        let effectiveOpenedAt = max(now, currentUpdatedAt ?? .distantPast)
        self.openedAt[platform, default: [:]][id] = effectiveOpenedAt
        if self.pinnedAssistantsByPlatform[platform]?.id == id {
            let noticeAt = self.pinnedAssistantsByPlatform[platform]?.unreadNoticeAt ?? .distantPast
            self.openedAssistantAt[platform] = max(effectiveOpenedAt, noticeAt)
            self.recomputePinnedAssistant()
        }
        if platform == .claude || platform == .antigravity {
            self.opens[platform] = (self.opens[platform] ?? []).filter {
                now.timeIntervalSince($0.at) < Self.visitHistoryLimit
            } + [(focusID, now)]
        }
        if platform == .antigravity {
            self.antigravityFocus = self.antigravityFocus.filter {
                now.timeIntervalSince($0.at) < Self.visitHistoryLimit
            } + [DesktopFocusChange(sessionID: focusID, at: now)]
            self.watcher?.markViewed(platform: .antigravity, id: id, at: effectiveOpenedAt)
        }
        _ = self.held[platform]?.removeValue(forKey: id)
        self.publishTasks(for: platform)
        self.scheduleOpenLagCheck(for: platform)
    }

    public func start() {
        guard self.watcher == nil else { return }
        self.assistantGate = AssistantGateSnapshot.load(from: self.reader.assistantGateURL)
        let watcher = DesktopUnreadTaskWatcher(
            reader: self.reader,
            enabledPlatforms: self.enabledPlatforms,
            claudeTrackerStateURL: self.claudeTrackerStateURL,
            antigravityTrackerStateURL: self.antigravityTrackerStateURL,
            publish: { [weak self] platform, tasks, existing, focus in
                Task { @MainActor [weak self] in
                    self?.accept(tasks, existing: existing, focus: focus, for: platform)
                }
            },
            publishRunning: { [weak self] platform, tasks in
                Task { @MainActor [weak self] in
                    self?.acceptRunning(tasks, for: platform)
                }
            },
            publishHiddenFromRecent: { [weak self] platform, ids in
                Task { @MainActor [weak self] in
                    self?.acceptHiddenFromRecent(ids, for: platform)
                }
            },
            publishPinnedAssistant: { [weak self] platform, assistant in
                Task { @MainActor [weak self] in
                    self?.acceptPinnedAssistant(assistant, for: platform)
                }
            },
            publishAssistantTasks: { [weak self] platform, tasks in
                Task { @MainActor [weak self] in
                    self?.acceptAssistantTasks(tasks, for: platform)
                }
            },
            publishCacheExpiryAlerts: { [weak self] alerts in
                Task { @MainActor [weak self] in
                    self?.cacheExpiryAlertHandler?(alerts)
                }
            },
            publishGate: { [weak self] gate in
                Task { @MainActor [weak self] in
                    self?.acceptAssistantGate(gate)
                }
            })
        self.watcher = watcher
        watcher.setAppActive(self.isClaudeActive, for: .claude)
        watcher.setAppActive(self.isAntigravityActive, for: .antigravity)
        watcher.setAntigravityCacheExpiryEnabled(self.isCacheExpiryEnabled)
        watcher.start()
    }

    public func setCacheExpiryNotificationsEnabled(_ isEnabled: Bool) {
        guard isEnabled != self.isCacheExpiryEnabled else { return }
        self.isCacheExpiryEnabled = isEnabled
        self.watcher?.setAntigravityCacheExpiryEnabled(isEnabled)
    }

    public func markCacheExpiryNotified(id: String, lastTurnAtMillis: Int64, delivered: Bool) {
        self.watcher?.markAntigravityCacheExpiryNotified(
            id: id,
            lastTurnAtMillis: lastTurnAtMillis,
            delivered: delivered)
    }

    public func stop() {
        self.watcher?.stop()
        self.watcher = nil
        self.tasks = [:]
        self.running = [:]
        self.rawRunning = [:]
        self.hiddenFromRecent = [:]
        self.pinnedAssistant = nil
        self.assistantManagedTasks = []
        self.pinnedAssistantsByPlatform = [:]
        self.assistantTasksByPlatform = [:]
        self.openedAssistantAt = [:]
        self.assistantGate = AssistantGateSnapshot()
        self.reported = [:]
        self.held = [:]
        self.existing = [:]
        self.openedAt = [:]
        self.opens = [:]
        self.antigravityFocus = []
        self.claudeFocusCache = nil
        for check in self.releaseChecks.values {
            check.cancel()
        }
        self.releaseChecks = [:]
        for check in self.openLagChecks.values {
            check.cancel()
        }
        self.openLagChecks = [:]
        for check in self.gateExpiryChecks.values {
            check.cancel()
        }
        self.gateExpiryChecks = [:]
    }

    public func refresh() {
        self.watcher?.refresh()
    }

    /// Holds the tasks the app no longer reports, unless opened from TokenBar.
    private func accept(
        _ tasks: [DesktopUnreadTask],
        existing: Set<String>?,
        focus: [DesktopFocusChange]? = nil,
        for platform: TokenPlatform)
    {
        guard self.watcher != nil, self.enabledPlatforms.contains(platform) else { return }
        let now = Date()
        if platform == .antigravity, let focus {
            self.antigravityFocus = focus
        }
        let ids = Set(tasks.map(\.id))
        let opened = (self.openedAt[platform] ?? [:]).filter { now.timeIntervalSince($0.value) < Self.readLag }
        self.openedAt[platform] = opened
        for task in self.reported[platform] ?? []
            where task.askQuestion == nil && !ids.contains(task.id) && opened[task.id] == nil
        {
            self.held[platform, default: [:]][task.id] = HeldTask(task: task, since: now)
        }
        self.reported[platform] = tasks
        self.existing[platform] = existing
        self.releaseHeld(for: platform, now: now)
        self.publishTasks(for: platform)
    }

    private func acceptRunning(_ tasks: [DesktopRunningTask], for platform: TokenPlatform) {
        guard self.watcher != nil,
              self.enabledPlatforms.contains(platform),
              self.rawRunning[platform] != tasks
        else {
            return
        }
        self.rawRunning[platform] = tasks
        self.publishTasks(for: platform)
    }

    private func acceptAssistantGate(_ gate: AssistantGateSnapshot) {
        guard self.watcher != nil, self.assistantGate != gate else { return }
        self.assistantGate = gate
        for platform in self.enabledPlatforms {
            self.publishTasks(for: platform)
        }
    }

    private func acceptHiddenFromRecent(_ ids: Set<String>, for platform: TokenPlatform) {
        guard self.watcher != nil,
              self.enabledPlatforms.contains(platform),
              self.hiddenFromRecent[platform, default: []] != ids
        else {
            return
        }
        if ids.isEmpty {
            self.hiddenFromRecent.removeValue(forKey: platform)
        } else {
            self.hiddenFromRecent[platform] = ids
        }
    }

    private func recomputePinnedAssistant() {
        let activePlatform = [TokenPlatform.claude, .antigravity].first {
            self.enabledPlatforms.contains($0) && self.pinnedAssistantsByPlatform[$0] != nil
        }
        var nextAssistant = activePlatform.flatMap { self.pinnedAssistantsByPlatform[$0] }
        if let assistant = nextAssistant,
           let noticeAt = assistant.unreadNoticeAt,
           let platform = activePlatform,
           let openedAt = self.openedAssistantAt[platform],
           openedAt >= noticeAt
        {
            nextAssistant = DesktopPinnedAssistant(
                platform: assistant.platform,
                id: assistant.id,
                title: assistant.title,
                workspacePath: assistant.workspacePath,
                isRunning: assistant.isRunning,
                isInBackground: assistant.isInBackground,
                startedAt: assistant.startedAt,
                activity: assistant.activity,
                unreadNotice: nil,
                unreadDetail: nil,
                unreadNoticeAt: nil,
                lastPatrolLabel: assistant.lastPatrolLabel)
        }
        let nextTasks = activePlatform.flatMap { self.assistantTasksByPlatform[$0] } ?? []
        if self.pinnedAssistant != nextAssistant {
            self.pinnedAssistant = nextAssistant
        }
        if self.assistantManagedTasks != nextTasks {
            self.assistantManagedTasks = nextTasks
        }
    }

    private func acceptPinnedAssistant(_ assistant: DesktopPinnedAssistant?, for platform: TokenPlatform) {
        guard self.watcher != nil else { return }
        if let assistant {
            self.pinnedAssistantsByPlatform[platform] = assistant
        } else {
            self.pinnedAssistantsByPlatform.removeValue(forKey: platform)
        }
        self.recomputePinnedAssistant()
    }

    private func acceptAssistantTasks(_ tasks: [DesktopAssistantManagedTask], for platform: TokenPlatform) {
        guard self.watcher != nil else { return }
        if tasks.isEmpty {
            self.assistantTasksByPlatform.removeValue(forKey: platform)
        } else {
            self.assistantTasksByPlatform[platform] = tasks
        }
        self.recomputePinnedAssistant()
    }

    private func claudeFocusChanges() -> [DesktopFocusChange]? {
        guard let size = (try? FileManager.default.attributesOfItem(
            atPath: self.reader.claudeMainLog.path))?[.size] as? NSNumber
        else {
            return nil
        }
        if let cache = self.claudeFocusCache, cache.logSize == size.uint64Value {
            return cache.changes
        }
        guard let changes = self.reader.claudeFocusChanges() else { return nil }
        self.claudeFocusCache = (size.uint64Value, changes)
        return changes
    }

    /// Whether a visit that ended after the task finished read it. Without
    /// focus history, a visit reads every task once it lasts `readDwell`.
    private func seen(
        _ task: DesktopUnreadTask,
        on platform: TokenPlatform,
        focus: [DesktopFocusChange]?,
        now: Date) -> Bool
    {
        let finishedAt = task.updatedAt ?? .distantPast
        return (self.visits[platform] ?? []).contains { visit in
            guard (visit.end ?? now) >= finishedAt else { return false }
            guard let focus else {
                return (visit.end ?? now).timeIntervalSince(visit.start) >= Self.readDwell
            }
            return self.claudeVisitRead(task.parentID ?? task.id, on: platform, visit: visit, focus: focus, now: now)
        }
    }

    private func claudeVisitRead(
        _ id: String,
        on platform: TokenPlatform,
        visit: Visit,
        focus: [DesktopFocusChange],
        now: Date) -> Bool
    {
        var shown = focus.last { $0.at <= visit.start.addingTimeInterval(-1) }?.sessionID
        var shownSince = visit.start
        var duration: TimeInterval = 0
        for change in Self.changes(during: visit, focus: focus, now: now) {
            let at = max(change.at, visit.start)
            if shown == id {
                duration += at.timeIntervalSince(shownSince)
            }
            if shown == id || change.sessionID == id, !self.isOpenSwitch(change, on: platform) {
                return true
            }
            shown = change.sessionID
            shownSince = at
        }
        if shown == id {
            duration += (visit.end ?? now).timeIntervalSince(shownSince)
        }
        return duration >= Self.readDwell
    }

    private func isOpenSwitch(_ change: DesktopFocusChange, on platform: TokenPlatform) -> Bool {
        (self.opens[platform] ?? []).contains { open in
            (change.sessionID == nil || change.sessionID == open.id)
                && change.at > open.at.addingTimeInterval(-1)
                && change.at < open.at.addingTimeInterval(Self.claudeOpenSwitchLag)
        }
    }

    private static func changes(
        during visit: Visit,
        focus: [DesktopFocusChange],
        now: Date) -> [DesktopFocusChange]
    {
        focus.filter { $0.at > visit.start.addingTimeInterval(-1) && $0.at <= (visit.end ?? now) }
    }

    private func releaseHeld(for platform: TokenPlatform, now: Date) {
        guard let held = self.held[platform], !held.isEmpty else { return }
        let focus: [DesktopFocusChange]? = switch platform {
        case .claude:
            self.claudeFocusChanges()
        case .antigravity:
            self.antigravityFocus.isEmpty ? nil : self.antigravityFocus
        default:
            nil
        }
        let existing = self.existing[platform]
        self.held[platform] = held.filter { id, hold in
            now.timeIntervalSince(hold.since) < Self.holdLimit
                && existing?.contains(id) != false
                && !self.seen(hold.task, on: platform, focus: focus, now: now)
        }
    }

    private func scheduleReleaseCheck(for platform: TokenPlatform) {
        guard let held = self.held[platform], !held.isEmpty,
              let visit = self.visits[platform]?.last,
              visit.end == nil
        else {
            return
        }
        let remaining = Self.readDwell - Date().timeIntervalSince(visit.start)
        guard remaining > 0 else { return }
        let delay = remaining + 0.1
        self.releaseChecks[platform]?.cancel()
        self.releaseChecks[platform] = Task { @MainActor [weak self] in
            try? await Task.sleep(for: .seconds(delay))
            guard !Task.isCancelled, let self, self.enabledPlatforms.contains(platform) else { return }
            self.releaseChecks[platform] = nil
            self.releaseHeld(for: platform, now: Date())
            self.publishTasks(for: platform)
        }
    }

    private func publishTasks(for platform: TokenPlatform) {
        guard self.enabledPlatforms.contains(platform) else { return }
        let now = Date()
        let nowMs = Int64((now.timeIntervalSince1970 * 1_000).rounded())
        let opened = (self.openedAt[platform] ?? [:]).filter {
            now.timeIntervalSince($0.value) < Self.readLag
        }
        self.openedAt[platform] = opened
        let reported = (self.reported[platform] ?? []).filter { task in
            if task.askQuestion != nil {
                return true
            }
            guard let openedAt = opened[task.id] else { return true }
            return (task.updatedAt ?? .distantPast) > openedAt
        }
        let baseRunning = self.rawRunning[platform] ?? []
        let foregroundRunningIDs = baseRunning
            .filter { !$0.isInBackground }
            .map(\.id)
        let activeRunningIDs = Set(
            baseRunning
                .filter(\.blocksTurnCompletion)
                .map(\.id))
        let excluded = Set((self.reported[platform] ?? []).map(\.id) + foregroundRunningIDs)
        let held = (self.held[platform] ?? [:]).filter { !excluded.contains($0.key) && opened[$0.key] == nil }
        self.held[platform] = held
        let combined = held.isEmpty ? reported : (reported + held.values.map(\.task)).sorted {
            ($0.updatedAt ?? .distantPast, $0.id) > ($1.updatedAt ?? .distantPast, $1.id)
        }
        var tasks = combined.filter {
            $0.askQuestion != nil || !activeRunningIDs.contains($0.id)
        }
        if !held.isEmpty {
            self.scheduleReleaseCheck(for: platform)
        }

        var syntheticRunning: [DesktopRunningTask] = []
        var earliestExpiryMs: Int64?
        if self.assistantGate.assistant.enabled {
            let fgSet = Set(foregroundRunningIDs)
            tasks = tasks.filter { task in
                let key = "\(platform.rawValue)/\(task.id)"
                guard let entry = self.assistantGate.gates[key] else { return true }
                let taskMs = task.updatedAt.map { Int64(($0.timeIntervalSince1970 * 1_000).rounded()) } ?? 0
                if entry.status == "silent", taskMs <= entry.updatedAtMs + 30_000 {
                    return false
                }
                let isReviewing = entry.status == "reviewing"
                    && nowMs < entry.expiresAtMs
                    && taskMs <= entry.updatedAtMs + 30_000
                    && task.askQuestion == nil
                guard isReviewing else { return true }
                earliestExpiryMs = earliestExpiryMs.map { min($0, entry.expiresAtMs) } ?? entry.expiresAtMs
                if !fgSet.contains(task.id) {
                    let startedAt = entry.turnCompletedAtMs.map {
                        Date(timeIntervalSince1970: TimeInterval($0) / 1_000)
                    } ?? task.updatedAt
                    let trimmedActivity = entry.activity?.trimmingCharacters(in: .whitespacesAndNewlines)
                    let activity = (trimmedActivity?.isEmpty == false ? trimmedActivity : nil) ?? "助手审阅中…"
                    syntheticRunning.append(DesktopRunningTask(
                        platform: platform,
                        id: task.id,
                        title: task.title,
                        startedAt: startedAt,
                        activity: activity,
                        isInBackground: false))
                }
                return false
            }
        }
        self.scheduleGateExpiryCheck(for: platform, earliestExpiryMs: earliestExpiryMs, nowMs: nowMs)

        let effectiveRunning = syntheticRunning.isEmpty
            ? baseRunning
            : (baseRunning + syntheticRunning).sorted {
                ($0.startedAt ?? .distantPast, $0.id) > ($1.startedAt ?? .distantPast, $1.id)
            }
        if self.running[platform] != effectiveRunning {
            self.running[platform] = effectiveRunning
        }
        if self.tasks[platform] != tasks {
            self.tasks[platform] = tasks
        }
    }

    private func scheduleGateExpiryCheck(for platform: TokenPlatform, earliestExpiryMs: Int64?, nowMs: Int64) {
        self.gateExpiryChecks.removeValue(forKey: platform)?.cancel()
        guard let earliestExpiryMs else { return }
        let delay = max(0.1, TimeInterval(earliestExpiryMs - nowMs) / 1_000 + 0.1)
        self.gateExpiryChecks[platform] = Task { @MainActor [weak self] in
            try? await Task.sleep(for: .seconds(delay))
            guard !Task.isCancelled, let self, self.enabledPlatforms.contains(platform) else { return }
            self.gateExpiryChecks[platform] = nil
            self.publishTasks(for: platform)
        }
    }

    private func scheduleOpenLagCheck(for platform: TokenPlatform) {
        guard let latest = self.openedAt[platform]?.values.max() else { return }
        let remaining = max(0.1, Self.readLag - Date().timeIntervalSince(latest) + 0.1)
        self.openLagChecks[platform]?.cancel()
        self.openLagChecks[platform] = Task { @MainActor [weak self] in
            try? await Task.sleep(for: .seconds(remaining))
            guard !Task.isCancelled, let self, self.enabledPlatforms.contains(platform) else { return }
            self.openLagChecks[platform] = nil
            self.publishTasks(for: platform)
        }
    }
}

struct DesktopUnreadTaskReader: Sendable {
    static let platforms: [TokenPlatform] = [.codex, .claude, .antigravity, .workbuddy, .with, .opencode]

    struct ClaudeLaunch: Equatable, Sendable {
        let pid: pid_t
        let startedAt: Date
    }

    let codexHome: URL
    let claudeSupportDirectory: URL
    let claudeProjectsDirectory: URL
    let claudeMainLog: URL
    let antigravityHome: URL
    let assistantStateURL: URL
    let assistantGateURL: URL
    let backgroundTasksDirectory: URL
    let hosted: DesktopHostedTaskReader

    init(
        codexHome: URL,
        claudeSupportDirectory: URL,
        claudeProjectsDirectory: URL,
        claudeMainLog: URL,
        antigravityHome: URL = AntigravityQuotaService.antigravityHomeURL(environment: [:]),
        assistantStateURL: URL? = nil,
        assistantGateURL: URL? = nil,
        backgroundTasksDirectory: URL = ExternalBackgroundTaskReader.directory(environment: [:]),
        hosted: DesktopHostedTaskReader = DesktopHostedTaskReader(environment: [:]))
    {
        self.codexHome = codexHome
        self.claudeSupportDirectory = claudeSupportDirectory
        self.claudeProjectsDirectory = claudeProjectsDirectory
        self.claudeMainLog = claudeMainLog
        self.antigravityHome = antigravityHome
        self.assistantStateURL = assistantStateURL
            ?? antigravityHome
                .appendingPathComponent("assistant", isDirectory: true)
                .appendingPathComponent("state.json", isDirectory: false)
        self.assistantGateURL = assistantGateURL
            ?? backgroundTasksDirectory
                .deletingLastPathComponent()
                .appendingPathComponent("assistant-gate.json", isDirectory: false)
        self.backgroundTasksDirectory = backgroundTasksDirectory
        self.hosted = hosted
    }

    init(environment: [String: String]) {
        let fileManager = FileManager.default
        let applicationSupport = fileManager
            .urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? fileManager.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Application Support", isDirectory: true)
        let claudeConfigDirectory = environment["CLAUDE_CONFIG_DIR"]
            .flatMap { $0.isEmpty ? nil : URL(fileURLWithPath: $0, isDirectory: true) }
            ?? fileManager.homeDirectoryForCurrentUser
            .appendingPathComponent(".claude", isDirectory: true)
        let antigravityHome = AntigravityQuotaService.antigravityHomeURL(environment: environment)
        let backgroundTasksDirectory = ExternalBackgroundTaskReader.directory(environment: environment)
        let assistantStateURL = environment["AGENT_ASSISTANT_HOME"]
            .flatMap { $0.isEmpty ? nil : URL(fileURLWithPath: $0, isDirectory: true).appendingPathComponent("state.json", isDirectory: false) }
        let assistantGateURL = environment["TOKENBAR_ASSISTANT_GATE_PATH"]
            .flatMap { $0.isEmpty ? nil : URL(fileURLWithPath: $0, isDirectory: false) }
        self.init(
            codexHome: CodexAuthStore.codexHomeURL(environment: environment),
            claudeSupportDirectory: applicationSupport
                .appendingPathComponent("Claude", isDirectory: true),
            claudeProjectsDirectory: claudeConfigDirectory
                .appendingPathComponent("projects", isDirectory: true),
            claudeMainLog: fileManager.homeDirectoryForCurrentUser
                .appendingPathComponent("Library/Logs/Claude/main.log", isDirectory: false),
            antigravityHome: antigravityHome,
            assistantStateURL: assistantStateURL,
            assistantGateURL: assistantGateURL,
            backgroundTasksDirectory: backgroundTasksDirectory,
            hosted: DesktopHostedTaskReader(environment: environment))
    }

    func claudeLaunch(reusing known: ClaudeLaunch?) -> ClaudeLaunch? {
        Self.appLaunch(executableName: "Claude", reusing: known)
    }

    func antigravityLaunch(reusing known: ClaudeLaunch?) -> ClaudeLaunch? {
        Self.appLaunch(executableName: "Antigravity", reusing: known)
    }

    /// `bundleName` tells apart apps that share an executable name, such as
    /// the `Electron` of every Electron app.
    static func appLaunch(
        executableName: String,
        bundleName: String? = nil,
        reusing known: ClaudeLaunch?) -> ClaudeLaunch?
    {
        if let known, Self.processStartedAt(known.pid) == known.startedAt {
            return known
        }
        var mib = [CTL_KERN, KERN_PROC, KERN_PROC_UID, Int32(getuid())]
        var size = 0
        guard sysctl(&mib, u_int(mib.count), nil, &size, nil, 0) == 0 else { return nil }
        var processes = [kinfo_proc](repeating: kinfo_proc(), count: size / MemoryLayout<kinfo_proc>.stride + 16)
        size = processes.count * MemoryLayout<kinfo_proc>.stride
        guard sysctl(&mib, u_int(mib.count), &processes, &size, nil, 0) == 0 else { return nil }
        var path = [CChar](repeating: 0, count: Int(MAXPATHLEN))
        let suffix = "\(bundleName.map { "/\($0)" } ?? "").app/Contents/MacOS/\(executableName)"
        for process in processes.prefix(size / MemoryLayout<kinfo_proc>.stride) {
            let name = withUnsafeBytes(of: process.kp_proc.p_comm) { String(decoding: $0.prefix { $0 != 0 }, as: UTF8.self) }
            guard name == executableName,
                  proc_pidpath(process.kp_proc.p_pid, &path, UInt32(path.count)) > 0,
                  String(decoding: path.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }, as: UTF8.self)
                      .hasSuffix(suffix)
            else {
                continue
            }
            return ClaudeLaunch(pid: process.kp_proc.p_pid, startedAt: Self.startedAt(process))
        }
        return nil
    }

    private static func processStartedAt(_ pid: pid_t) -> Date? {
        var mib = [CTL_KERN, KERN_PROC, KERN_PROC_PID, pid]
        var process = kinfo_proc()
        var size = MemoryLayout<kinfo_proc>.stride
        guard sysctl(&mib, u_int(mib.count), &process, &size, nil, 0) == 0, size > 0 else { return nil }
        return self.startedAt(process)
    }

    private static func startedAt(_ process: kinfo_proc) -> Date {
        let started = process.kp_proc.p_starttime
        return Date(timeIntervalSince1970: TimeInterval(started.tv_sec) + TimeInterval(started.tv_usec) / 1_000_000)
    }

    static func columnNames(of table: String, in database: OpaquePointer?) -> Set<String> {
        var statement: OpaquePointer?
        defer { sqlite3_finalize(statement) }
        guard sqlite3_prepare_v2(database, "PRAGMA table_info(\(table))", -1, &statement, nil) == SQLITE_OK else {
            return []
        }
        var names = Set<String>()
        while sqlite3_step(statement) == SQLITE_ROW {
            if let name = Self.text(statement, 1) {
                names.insert(name)
            }
        }
        return names
    }

    static func text(_ statement: OpaquePointer?, _ column: Int32) -> String? {
        guard let value = sqlite3_column_text(statement, column) else { return nil }
        let text = String(cString: value)
        return text.isEmpty ? nil : text
    }

    static var sqliteTransient: sqlite3_destructor_type {
        unsafeBitCast(-1, to: sqlite3_destructor_type.self)
    }

    static func openReadonlySQLite(
        at url: URL,
        probeTable: String,
        into handle: inout OpaquePointer?) -> Bool
    {
        let openCode = sqlite3_open_v2(url.path, &handle, SQLITE_OPEN_READONLY, nil)
        if openCode == SQLITE_OK {
            sqlite3_busy_timeout(handle, 1000)
            if !self.columnNames(of: probeTable, in: handle).isEmpty {
                return true
            }
            let prepareCode = sqlite3_errcode(handle)
            sqlite3_close(handle)
            handle = nil
            // Only fall back to `immutable=1` when a sandbox blocks `-shm` access;
            // falling back on transient lock errors would hide fresh `-wal` frames.
            guard prepareCode == SQLITE_CANTOPEN || prepareCode == SQLITE_READONLY else {
                return false
            }
        } else {
            sqlite3_close(handle)
            handle = nil
            guard openCode == SQLITE_CANTOPEN || openCode == SQLITE_READONLY else {
                return false
            }
        }
        let immutableURI = url.absoluteString + "?immutable=1"
        guard sqlite3_open_v2(
            immutableURI,
            &handle,
            SQLITE_OPEN_READONLY | SQLITE_OPEN_URI,
            nil) == SQLITE_OK
        else {
            sqlite3_close(handle)
            handle = nil
            return false
        }
        return true
    }
}

typealias DesktopPlatformPublish = @Sendable (
    TokenPlatform,
    [DesktopUnreadTask],
    Set<String>?,
    [DesktopFocusChange]?
) -> Void

typealias DesktopPlatformPublishRunning = @Sendable (TokenPlatform, [DesktopRunningTask]) -> Void
typealias DesktopPlatformPublishHidden = @Sendable (TokenPlatform, Set<String>) -> Void
typealias DesktopPlatformPublishPinnedAssistant = @Sendable (TokenPlatform, DesktopPinnedAssistant?) -> Void
typealias DesktopPlatformPublishAssistantTasks = @Sendable (TokenPlatform, [DesktopAssistantManagedTask]) -> Void
typealias DesktopAssistantGatePublish = @Sendable (AssistantGateSnapshot) -> Void

enum DesktopEventMatch: Comparable {
    case none
    case runningOnly
    case full
}

/// Per-platform desktop task watcher confined to `DesktopUnreadTaskWatcher.queue`.
protocol DesktopPlatformTaskSource: AnyObject {
    var platform: TokenPlatform { get }
    func start()
    func stopWatching()
    func watchRoots() -> [String]
    func matchEvent(path: String) -> DesktopEventMatch
    func handleEvent(_ match: DesktopEventMatch)
    func handleExternalBackgroundChange()
    func recountFull()
    func recountPeriodic()
    func setAppActive(_ isActive: Bool)
    func markViewed(id: String, at date: Date)
}

/// Watches the enabled desktop platforms' local directories and dispatches
/// recounts to the matching `DesktopPlatformTaskSource`. All mutable state
/// stays on `queue`.
final class DesktopUnreadTaskWatcher: @unchecked Sendable {
    static let runningRefreshInterval: TimeInterval = 60
    static let appendCoalescingDelay: TimeInterval = 0.3

    private let queue = DispatchQueue(label: "TokenBar.DesktopUnreadTasks", qos: .utility)
    private let reader: DesktopUnreadTaskReader
    private let turns = DesktopUnreadTurnReader()
    private let antigravitySource: AntigravityDesktopTaskSource
    private var sources: [TokenPlatform: any DesktopPlatformTaskSource] = [:]
    private var enabledPlatforms: Set<TokenPlatform>

    private var stream: FSEventStreamRef?
    private var backgroundTasksRoot: String?
    private var backgroundTasksPrefix: String?
    private var assistantGateDirectoryRoot: String?
    private var assistantGatePath: String?
    private var publishGate: DesktopAssistantGatePublish?
    private var externalTaskFilePlatforms: [String: TokenPlatform] = [:]

    private var refreshGeneration: UInt64 = 0
    private var refreshScheduled = false
    private var isStarted = false
    private var isStopped = false

    init(
        reader: DesktopUnreadTaskReader,
        enabledPlatforms: Set<TokenPlatform> = Set(DesktopUnreadTaskReader.platforms),
        claudeTrackerStateURL: URL?,
        antigravityTrackerStateURL: URL? = nil,
        publish: @escaping DesktopPlatformPublish,
        publishRunning: @escaping DesktopPlatformPublishRunning,
        publishHiddenFromRecent: @escaping DesktopPlatformPublishHidden = { _, _ in },
        publishPinnedAssistant: @escaping DesktopPlatformPublishPinnedAssistant = { _, _ in },
        publishAssistantTasks: @escaping DesktopPlatformPublishAssistantTasks = { _, _ in },
        publishCacheExpiryAlerts: @escaping DesktopPlatformPublishCacheExpiry = { _ in },
        publishGate: DesktopAssistantGatePublish? = nil)
    {
        self.reader = reader
        self.publishGate = publishGate
        self.enabledPlatforms = enabledPlatforms.intersection(DesktopUnreadTaskReader.platforms)
        let antigravitySource = AntigravityDesktopTaskSource(
            queue: self.queue,
            reader: reader,
            turns: self.turns,
            stateURL: antigravityTrackerStateURL,
            publish: publish,
            publishRunning: publishRunning,
            publishHiddenFromRecent: publishHiddenFromRecent,
            publishPinnedAssistant: publishPinnedAssistant,
            publishAssistantTasks: publishAssistantTasks,
            publishCacheExpiryAlerts: publishCacheExpiryAlerts)
        self.antigravitySource = antigravitySource
        let allSources: [any DesktopPlatformTaskSource] = [
            CodexDesktopTaskSource(
                queue: self.queue,
                reader: reader,
                turns: self.turns,
                publish: publish,
                publishRunning: publishRunning),
            ClaudeDesktopTaskSource(
                queue: self.queue,
                reader: reader,
                turns: self.turns,
                stateURL: claudeTrackerStateURL,
                publish: publish,
                publishRunning: publishRunning,
                publishHiddenFromRecent: publishHiddenFromRecent,
                publishPinnedAssistant: publishPinnedAssistant,
                publishAssistantTasks: publishAssistantTasks),
            antigravitySource,
            WorkBuddyDesktopTaskSource(
                queue: self.queue,
                reader: reader,
                publish: publish,
                publishRunning: publishRunning),
            WithDesktopTaskSource(
                queue: self.queue,
                reader: reader,
                publish: publish,
                publishRunning: publishRunning),
            OpenCodeDesktopTaskSource(
                queue: self.queue,
                reader: reader,
                publish: publish,
                publishRunning: publishRunning),
        ]
        self.sources = Dictionary(uniqueKeysWithValues: allSources.map { ($0.platform, $0) })
    }

    func start() {
        self.queue.async {
            guard !self.isStopped, !self.isStarted else { return }
            self.isStarted = true
            self.rebuildStream()
            for platform in DesktopUnreadTaskReader.platforms where self.enabledPlatforms.contains(platform) {
                self.sources[platform]?.start()
            }
            if !self.enabledPlatforms.isEmpty {
                self.scheduleRunningRefresh()
            }
        }
    }

    func stop() {
        self.queue.sync {
            self.isStopped = true
            self.isStarted = false
            self.refreshGeneration &+= 1
            self.refreshScheduled = false
            for source in self.sources.values {
                source.stopWatching()
            }
            self.stopStream()
        }
    }

    func setEnabledPlatforms(_ platforms: Set<TokenPlatform>) {
        let next = platforms.intersection(DesktopUnreadTaskReader.platforms)
        self.queue.async {
            guard !self.isStopped, next != self.enabledPlatforms else { return }
            let previous = self.enabledPlatforms
            self.enabledPlatforms = next
            guard self.isStarted else { return }

            for disabled in previous.subtracting(next) {
                self.sources[disabled]?.stopWatching()
            }
            self.rebuildStream()
            for added in DesktopUnreadTaskReader.platforms
                where next.contains(added) && !previous.contains(added)
            {
                self.sources[added]?.start()
            }
            if next.isEmpty {
                self.refreshGeneration &+= 1
                self.refreshScheduled = false
            } else if !self.refreshScheduled {
                self.scheduleRunningRefresh()
            }
        }
    }

    func refresh() {
        self.queue.async {
            guard !self.isStopped, self.isStarted else { return }
            self.publishGate?(AssistantGateSnapshot.load(from: self.reader.assistantGateURL))
            for platform in DesktopUnreadTaskReader.platforms where self.enabledPlatforms.contains(platform) {
                self.sources[platform]?.recountFull()
            }
        }
    }

    func markViewed(platform: TokenPlatform, id: String, at date: Date) {
        self.queue.async {
            guard !self.isStopped, self.enabledPlatforms.contains(platform) else { return }
            self.sources[platform]?.markViewed(id: id, at: date)
        }
    }

    func setAppActive(_ isActive: Bool, for platform: TokenPlatform) {
        self.queue.async {
            guard !self.isStopped else { return }
            self.sources[platform]?.setAppActive(isActive)
        }
    }

    func setAntigravityCacheExpiryEnabled(_ isEnabled: Bool) {
        self.queue.async {
            guard !self.isStopped else { return }
            self.antigravitySource.setCacheExpiryEnabled(isEnabled)
        }
    }

    func markAntigravityCacheExpiryNotified(id: String, lastTurnAtMillis: Int64, delivered: Bool) {
        self.queue.async {
            guard !self.isStopped else { return }
            self.antigravitySource.markCacheExpiryNotified(
                id: id,
                lastTurnAtMillis: lastTurnAtMillis,
                delivered: delivered)
        }
    }

    private func stopStream() {
        guard let stream = self.stream else { return }
        FSEventStreamStop(stream)
        FSEventStreamInvalidate(stream)
        FSEventStreamRelease(stream)
        self.stream = nil
    }

    private func rebuildStream() {
        self.stopStream()
        self.backgroundTasksRoot = nil
        self.backgroundTasksPrefix = nil
        self.assistantGateDirectoryRoot = nil
        self.assistantGatePath = nil
        self.externalTaskFilePlatforms = [:]

        guard !self.enabledPlatforms.isEmpty else { return }

        var roots: [String] = []
        do {
            try FileManager.default.createDirectory(
                at: self.reader.backgroundTasksDirectory,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700])
            if let root = Self.canonicalPath(self.reader.backgroundTasksDirectory) {
                roots.append(root)
                self.backgroundTasksRoot = root
                self.backgroundTasksPrefix = root + "/"
                self.externalTaskFilePlatforms = ExternalBackgroundTaskReader(
                    directory: self.reader.backgroundTasksDirectory).filePlatforms()
            }
        } catch {
            NSLog("TokenBar could not watch background task snapshots: %@", String(describing: error))
        }
        let gateDirectory = self.reader.assistantGateURL.deletingLastPathComponent()
        try? FileManager.default.createDirectory(
            at: gateDirectory,
            withIntermediateDirectories: true,
            attributes: [.posixPermissions: 0o700])
        if let canonicalGateDir = Self.canonicalPath(gateDirectory) {
            if !roots.contains(canonicalGateDir) {
                roots.append(canonicalGateDir)
            }
            self.assistantGateDirectoryRoot = canonicalGateDir
            self.assistantGatePath = canonicalGateDir + "/" + self.reader.assistantGateURL.lastPathComponent
        }

        for platform in DesktopUnreadTaskReader.platforms where self.enabledPlatforms.contains(platform) {
            if let source = self.sources[platform] {
                roots.append(contentsOf: source.watchRoots())
            }
        }
        guard !roots.isEmpty else { return }

        var context = FSEventStreamContext(
            version: 0,
            info: Unmanaged.passUnretained(self).toOpaque(),
            retain: { info in
                guard let info else { return nil }
                _ = Unmanaged<DesktopUnreadTaskWatcher>.fromOpaque(info).retain()
                return info
            },
            release: { info in
                guard let info else { return }
                Unmanaged<DesktopUnreadTaskWatcher>.fromOpaque(info).release()
            },
            copyDescription: nil)
        let callback: FSEventStreamCallback = { _, info, count, paths, flags, _ in
            guard let info else { return }
            let watcher = Unmanaged<DesktopUnreadTaskWatcher>.fromOpaque(info).takeUnretainedValue()
            let changedPaths = Unmanaged<CFArray>.fromOpaque(paths).takeUnretainedValue() as? [String] ?? []
            watcher.handle(changedPaths, flags: UnsafeBufferPointer(start: flags, count: count))
        }
        guard let stream = FSEventStreamCreate(
            kCFAllocatorDefault,
            callback,
            &context,
            roots as CFArray,
            FSEventStreamEventId(kFSEventStreamEventIdSinceNow),
            0.3,
            FSEventStreamCreateFlags(kFSEventStreamCreateFlagUseCFTypes | kFSEventStreamCreateFlagFileEvents))
        else {
            return
        }
        FSEventStreamSetDispatchQueue(stream, self.queue)
        guard FSEventStreamStart(stream) else {
            FSEventStreamInvalidate(stream)
            FSEventStreamRelease(stream)
            return
        }
        self.stream = stream
    }

    private func handle(_ paths: [String], flags: UnsafeBufferPointer<FSEventStreamEventFlags>) {
        guard !self.isStopped, !self.enabledPlatforms.isEmpty else { return }
        let rescanFlags = FSEventStreamEventFlags(
            kFSEventStreamEventFlagMustScanSubDirs
                | kFSEventStreamEventFlagRootChanged
                | kFSEventStreamEventFlagUserDropped
                | kFSEventStreamEventFlagKernelDropped)

        var matches: [TokenPlatform: DesktopEventMatch] = [:]
        var externalChanged = Set<TokenPlatform>()
        var gateChanged = false

        for (index, path) in paths.enumerated() {
            if index < flags.count, flags[index] & rescanFlags != 0 {
                for platform in self.enabledPlatforms {
                    matches[platform] = .full
                }
                self.externalTaskFilePlatforms = ExternalBackgroundTaskReader(
                    directory: self.reader.backgroundTasksDirectory).filePlatforms()
                gateChanged = true
                break
            }

            if path == self.assistantGatePath || path == self.assistantGateDirectoryRoot {
                gateChanged = true
            }

            if let prefix = self.backgroundTasksPrefix,
               path.hasPrefix(prefix) || path == self.backgroundTasksRoot
            {
                if path.hasSuffix(".json") {
                    if let platform = ExternalBackgroundTaskReader.platform(atFilePath: path) {
                        if let previous = self.externalTaskFilePlatforms[path], previous != platform {
                            externalChanged.insert(previous)
                        }
                        self.externalTaskFilePlatforms[path] = platform
                        externalChanged.insert(platform)
                    } else if let previous = self.externalTaskFilePlatforms.removeValue(forKey: path) {
                        externalChanged.insert(previous)
                    } else {
                        externalChanged.formUnion(self.enabledPlatforms)
                    }
                } else if path == self.backgroundTasksRoot {
                    externalChanged.formUnion(self.enabledPlatforms)
                }
                continue
            }

            for platform in DesktopUnreadTaskReader.platforms where self.enabledPlatforms.contains(platform) {
                guard let source = self.sources[platform] else { continue }
                let match = source.matchEvent(path: path)
                guard match != .none else { continue }
                matches[platform] = max(matches[platform] ?? .none, match)
            }
        }

        if gateChanged {
            self.publishGate?(AssistantGateSnapshot.load(from: self.reader.assistantGateURL))
        }

        for platform in DesktopUnreadTaskReader.platforms where self.enabledPlatforms.contains(platform) {
            guard let source = self.sources[platform] else { continue }
            if let match = matches[platform], match != .none {
                source.handleEvent(match)
            } else if externalChanged.contains(platform) {
                source.handleExternalBackgroundChange()
            }
        }
    }

    private func scheduleRunningRefresh() {
        guard !self.isStopped, !self.enabledPlatforms.isEmpty, !self.refreshScheduled else { return }
        self.refreshScheduled = true
        let token = self.refreshGeneration
        self.queue.asyncAfter(deadline: .now() + Self.runningRefreshInterval) { [weak self] in
            guard let self,
                  !self.isStopped,
                  !self.enabledPlatforms.isEmpty,
                  self.refreshGeneration == token
            else {
                return
            }
            self.refreshScheduled = false
            self.publishGate?(AssistantGateSnapshot.load(from: self.reader.assistantGateURL))
            for platform in DesktopUnreadTaskReader.platforms where self.enabledPlatforms.contains(platform) {
                self.sources[platform]?.recountPeriodic()
            }
            self.scheduleRunningRefresh()
        }
    }

    static func canonicalPath(_ url: URL) -> String? {
        guard let resolved = realpath(url.path, nil) else { return nil }
        defer { free(resolved) }
        return String(cString: resolved)
    }
}

/// Watches files that an app appends to while keeping them open, such as Codex
/// rollouts. FSEvents reports those writes only once the file is closed, while a
/// vnode source sees each one.
final class AppendedFileWatcher {
    private let queue: DispatchQueue
    private let onChange: () -> Void
    private var sources: [String: DispatchSourceFileSystemObject] = [:]

    init(queue: DispatchQueue, onChange: @escaping () -> Void) {
        self.queue = queue
        self.onChange = onChange
    }

    /// Watches exactly `paths`. Call on `queue`.
    func watch(_ paths: Set<String>) {
        for (path, source) in self.sources where !paths.contains(path) {
            source.cancel()
            self.sources[path] = nil
        }
        for path in paths where self.sources[path] == nil {
            let descriptor = open(path, O_EVTONLY)
            guard descriptor >= 0 else { continue }
            let source = DispatchSource.makeFileSystemObjectSource(
                fileDescriptor: descriptor,
                eventMask: [.write, .extend, .attrib, .delete, .rename],
                queue: self.queue)
            source.setEventHandler { [weak self, weak source] in
                guard let self, let source else { return }
                // A replaced file is watched again by path on the next call.
                if !source.data.isDisjoint(with: [.delete, .rename]) {
                    source.cancel()
                    self.sources[path] = nil
                }
                self.onChange()
            }
            source.setCancelHandler {
                close(descriptor)
            }
            source.resume()
            self.sources[path] = source
        }
    }
}
