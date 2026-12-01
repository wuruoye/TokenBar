import Foundation
import Observation
import TokenBarCore

/// Builds the snapshot the desktop card shows and keeps the last tasks the
/// user read.
@MainActor
@Observable
final class UnreadWidgetPublisher {
    /// Providers publish separately when a task finishes or is read, so a
    /// short delay lets one update cover them together.
    private static let coalescingDelay: Duration = .milliseconds(150)
    static let recentLimit = 2
    /// Read tasks kept beyond the ones shown, so one that runs again comes back
    /// once it is done.
    private static let readHistoryLimit = 10
    private static let readHistoryKey = "TokenBar.unreadWidget.readHistory"
    /// A turn that ends in the window the user is looking at never becomes
    /// unread, while the unread mark of one that ends elsewhere can trail the
    /// end of the turn by a moment.
    private static let finishGrace: Duration = .seconds(3)
    private static let activityRefreshDelay: Duration = .seconds(1)
    private static let minimumActivityRefreshSpacing: Duration = .seconds(4)

    private(set) var snapshot = UnreadWidgetSnapshot(platforms: [], tasks: [], running: [])

    @ObservationIgnored private let unreadTasks: DesktopUnreadTaskMonitor
    @ObservationIgnored private let model: DashboardModel
    @ObservationIgnored private let settings: TokenBarSettings
    @ObservationIgnored private var pendingPublish: Task<Void, Never>?
    /// Tasks the user read, most recently read first, kept across launches.
    @ObservationIgnored private var readHistory: [UnreadWidgetSnapshot.Item] = []
    /// Tasks whose turn ended without becoming unread yet.
    @ObservationIgnored private var finishedTurns: [String: (item: UnreadWidgetSnapshot.Item, at: ContinuousClock.Instant)] = [:]
    @ObservationIgnored private var pendingSettle: Task<Void, Never>?
    @ObservationIgnored private var pendingActivityRefreshPlatforms: Set<TokenPlatform> = []
    @ObservationIgnored private var pendingActivityRefresh: Task<Void, Never>?
    @ObservationIgnored private var lastActivityRefreshAt: ContinuousClock.Instant?
    @ObservationIgnored private var hasPublishedInitialSnapshot = false
    @ObservationIgnored private var isStarted = false

    init(unreadTasks: DesktopUnreadTaskMonitor, model: DashboardModel, settings: TokenBarSettings) {
        self.unreadTasks = unreadTasks
        self.model = model
        self.settings = settings
    }

    func start() {
        guard !self.isStarted else { return }
        self.isStarted = true
        self.readHistory = UserDefaults.standard.data(forKey: Self.readHistoryKey)
            .flatMap { try? JSONDecoder().decode([UnreadWidgetSnapshot.Item].self, from: $0) } ?? []
        self.observe()
        self.schedulePublish()
    }

    func stop() {
        guard self.isStarted else { return }
        self.isStarted = false
        self.hasPublishedInitialSnapshot = false
        self.pendingPublish?.cancel()
        self.pendingPublish = nil
        self.pendingSettle?.cancel()
        self.pendingSettle = nil
        self.pendingActivityRefresh?.cancel()
        self.pendingActivityRefresh = nil
        self.pendingActivityRefreshPlatforms.removeAll()
    }

    func sessionInfo(platform: String, taskID: String) -> DesktopSessionInfo {
        DesktopSessionInfo(
            platform: TokenPlatform(rawValue: platform),
            taskID: taskID,
            sessions: self.model.activitySnapshot?.sessions ?? [],
            usageDate: self.model.activitySnapshot?.days.map(\.date).max())
    }

    private func observe() {
        withObservationTracking {
            _ = self.unreadTasks.tasks
            _ = self.unreadTasks.running
            _ = self.unreadTasks.hiddenFromRecent
            _ = self.unreadTasks.pinnedAssistant
            _ = self.unreadTasks.assistantManagedTasks
            _ = self.model.activity
            _ = self.model.weeklyQuotaUsageHistories
            _ = self.settings.enabledPlatformSet
        } onChange: { [weak self] in
            Task { @MainActor [weak self] in
                guard let self, self.isStarted else { return }
                self.observe()
                self.schedulePublish()
            }
        }
    }

    private func schedulePublish() {
        guard self.pendingPublish == nil else { return }
        self.pendingPublish = Task { @MainActor [weak self] in
            try? await Task.sleep(for: Self.coalescingDelay)
            guard let self, !Task.isCancelled, self.isStarted else { return }
            self.pendingPublish = nil
            let previous = self.snapshot
            let next = Self.snapshot(of: self.unreadTasks, model: self.model, settings: self.settings)
            self.snapshot = self.recordingReads(from: previous, in: next)
            if self.hasPublishedInitialSnapshot {
                let nextActiveIDs = Set(
                    next.running.map(\.id)
                        + next.background.filter { !$0.isInterrupted }.map(\.id)
                        + (next.pinnedAssistant.flatMap { $0.isRunning ? [$0.id] : nil } ?? []))
                let previousActive = previous.running + previous.background.filter { !$0.isInterrupted }
                let previousTasksByID = Dictionary(
                    uniqueKeysWithValues: previous.tasks.map { ($0.id, $0) })
                let finishedPlatforms = previousActive
                    .filter { !nextActiveIDs.contains($0.id) && !$0.isInterrupted }
                    .compactMap { TokenPlatform(rawValue: $0.platform) }
                let newUnreadPlatforms = next.tasks
                    .filter { task in
                        guard let prev = previousTasksByID[task.id] else { return true }
                        return prev.updatedAt != task.updatedAt
                    }
                    .compactMap { TokenPlatform(rawValue: $0.platform) }
                let refreshPlatforms = Set(finishedPlatforms).union(newUnreadPlatforms)
                if !refreshPlatforms.isEmpty {
                    self.scheduleActivityRefresh(platforms: refreshPlatforms)
                }
            } else {
                self.hasPublishedInitialSnapshot = true
            }
        }
    }

    private func scheduleActivityRefresh(platforms: Set<TokenPlatform>) {
        self.pendingActivityRefreshPlatforms.formUnion(platforms)
        guard self.pendingActivityRefresh == nil else { return }
        let now = ContinuousClock.now
        var delay = Self.activityRefreshDelay
        if let last = self.lastActivityRefreshAt {
            let elapsed = now - last
            if elapsed < Self.minimumActivityRefreshSpacing {
                let remaining = Self.minimumActivityRefreshSpacing - elapsed
                if remaining > delay {
                    delay = remaining
                }
            }
        }
        self.pendingActivityRefresh = Task { @MainActor [weak self] in
            try? await Task.sleep(for: delay)
            guard let self, !Task.isCancelled, self.isStarted else { return }
            let platforms = self.pendingActivityRefreshPlatforms
            self.pendingActivityRefreshPlatforms.removeAll()
            self.pendingActivityRefresh = nil
            self.lastActivityRefreshAt = ContinuousClock.now
            await self.model.refreshActivity()
            for platform in platforms
                where self.settings.isPlatformEnabled(platform)
                    && self.model.providesQuota(for: platform)
            {
                await self.model.refreshQuotaIfNeeded(
                    for: platform,
                    minimumAge: DashboardModel.taskCompletionQuotaRefreshMinimumAge)
            }
        }
    }

    /// A task that leaves the unread list without starting another turn was
    /// read, and so was a turn that ended in the window the user was looking
    /// at, which never becomes unread. A read task is listed while it is
    /// neither unread nor running, until newer reads push it out.
    private func recordingReads(
        from previous: UnreadWidgetSnapshot,
        in next: UnreadWidgetSnapshot) -> UnreadWidgetSnapshot
    {
        let hiddenKeys = Set(self.unreadTasks.hiddenFromRecent.flatMap { platform, ids in
            ids.map { "\(platform.rawValue)/\($0)" }
        })
        let current = Set(next.tasks.map(\.id) + next.running.map(\.id) + next.background.map(\.id))
        let platforms = Set(next.platforms.map(\.id))
        let now = ContinuousClock.now
        for task in previous.running + previous.background.filter({ !$0.isInterrupted })
            where !current.contains(task.id) && !hiddenKeys.contains(task.id)
        {
            let item = UnreadWidgetSnapshot.Item(
                platform: task.platform,
                taskID: task.taskID,
                title: task.title,
                prompt: nil,
                reply: nil,
                turnDuration: nil,
                workspaceName: nil,
                updatedAt: Date())
            self.finishedTurns[task.id] = (item, now)
        }
        self.finishedTurns = self.finishedTurns.filter { id, finished in
            !current.contains(id) && !hiddenKeys.contains(id) && platforms.contains(finished.item.platform)
        }
        let settled = self.finishedTurns.values
            .filter { now - $0.at >= Self.finishGrace }
            .map(\.item)
        for item in settled {
            self.finishedTurns[item.id] = nil
        }
        if !self.finishedTurns.isEmpty {
            self.scheduleSettle()
        }
        let read = (previous.tasks.filter {
            !current.contains($0.id) && !hiddenKeys.contains($0.id) && platforms.contains($0.platform)
        } + settled).map { item in
            var copy = item
            copy.askQuestion = nil
            return copy
        }
        let hadHiddenInHistory = !hiddenKeys.isEmpty && self.readHistory.contains { hiddenKeys.contains($0.id) }
        if !read.isEmpty || hadHiddenInHistory {
            let excludedIDs = Set(read.map(\.id)).union(hiddenKeys)
            self.readHistory = Array((read + self.readHistory.filter { !excludedIDs.contains($0.id) })
                .prefix(Self.readHistoryLimit))
            UserDefaults.standard.set(try? JSONEncoder().encode(self.readHistory), forKey: Self.readHistoryKey)
        }
        let recent = self.readHistory
            .filter { !current.contains($0.id) && !hiddenKeys.contains($0.id) && platforms.contains($0.platform) }
            .prefix(Self.recentLimit)
        return UnreadWidgetSnapshot(
            platforms: next.platforms,
            pinnedAssistant: next.pinnedAssistant,
            assistantTasks: next.assistantTasks,
            tasks: next.tasks,
            running: next.running,
            background: next.background,
            recent: Array(recent))
    }

    private func scheduleSettle() {
        guard self.pendingSettle == nil else { return }
        self.pendingSettle = Task { @MainActor [weak self] in
            try? await Task.sleep(for: Self.finishGrace)
            guard let self, !Task.isCancelled, self.isStarted else { return }
            self.pendingSettle = nil
            self.schedulePublish()
        }
    }

    /// Matches the menu bar, which hides each optional provider's unread count
    /// with its section. A task that started another turn is listed as running,
    /// while one whose turn ended with tasks left in the background is listed
    /// under those once it is read.
    static func snapshot(
        of unreadTasks: DesktopUnreadTaskMonitor,
        model: DashboardModel,
        settings: TokenBarSettings) -> UnreadWidgetSnapshot
    {
        let platforms = settings.enabledPlatforms.filter {
            TokenProviderRegistry.supportsDesktopTasks($0)
        }
        let pinnedAssistant: UnreadWidgetSnapshot.PinnedItem? = if let assistant = unreadTasks.pinnedAssistant,
                                                                    platforms.contains(assistant.platform)
        {
            UnreadWidgetSnapshot.PinnedItem(
                platform: assistant.platform.rawValue,
                taskID: assistant.id,
                title: assistant.title,
                workspaceName: assistant.workspacePath.map {
                    URL(fileURLWithPath: $0).lastPathComponent
                },
                isRunning: assistant.isRunning,
                isInBackground: assistant.isInBackground,
                startedAt: assistant.startedAt,
                activity: assistant.activity,
                unreadNotice: assistant.unreadNotice,
                lastPatrolLabel: assistant.lastPatrolLabel)
        } else {
            nil
        }
        let assistantTasks: [UnreadWidgetSnapshot.AssistantTaskItem] = if pinnedAssistant != nil {
            unreadTasks.assistantManagedTasks.map { task in
                UnreadWidgetSnapshot.AssistantTaskItem(
                    id: task.id,
                    platform: task.platform.rawValue,
                    originTaskID: task.originSessionID,
                    name: task.name,
                    subtitle: task.detail,
                    workspaceName: task.workspacePath.map {
                        URL(fileURLWithPath: $0).lastPathComponent
                    },
                    logPath: task.logPath,
                    startedAt: task.startedAt)
            }
        } else {
            []
        }
        let assistantKey = pinnedAssistant?.id
        let unread = platforms.flatMap { unreadTasks.tasks[$0] ?? [] }
        let active = platforms
            .flatMap { unreadTasks.running[$0] ?? [] }
            .filter { "\($0.platform.rawValue)/\($0.id)" != assistantKey }
            .sorted { ($0.startedAt ?? .distantPast) > ($1.startedAt ?? .distantPast) }
        let running = active.filter { !$0.isInBackground }
        let activeRunningIDs = Set(
            active
                .filter(\.blocksTurnCompletion)
                .map { "\($0.platform.rawValue)/\($0.id)" })
        var tasks = unread
            .filter { task in
                let key = "\(task.platform.rawValue)/\(task.id)"
                guard key != assistantKey else { return false }
                return task.askQuestion != nil || !activeRunningIDs.contains(key)
            }
        if let assistant = unreadTasks.pinnedAssistant,
           platforms.contains(assistant.platform),
           !assistant.isRunning,
           let noticeTitle = assistant.unreadNotice
        {
            tasks.append(DesktopUnreadTask(
                platform: assistant.platform,
                id: assistant.id,
                title: "\(assistant.title) · \(noticeTitle)",
                prompt: nil,
                reply: assistant.unreadDetail ?? noticeTitle,
                askQuestion: nil,
                turnDuration: nil,
                workspacePath: assistant.workspacePath,
                updatedAt: assistant.unreadNoticeAt ?? Date()))
        }
        tasks.sort { ($0.updatedAt ?? .distantPast) > ($1.updatedAt ?? .distantPast) }
        let unreadKeys = Set(tasks.map { "\($0.platform.rawValue)/\($0.id)" })
        let background = active.filter {
            $0.isInBackground && !unreadKeys.contains("\($0.platform.rawValue)/\($0.id)")
        }
        return UnreadWidgetSnapshot(
            platforms: platforms.map { platform in
                UnreadWidgetSnapshot.Platform(
                    id: platform.rawValue,
                    name: platform.displayName,
                    unreadCount: tasks.count { $0.platform == platform },
                    today: model.activitySnapshot.map { activity in
                        let today = activity.scoped(to: platform).today
                        return UnreadWidgetSnapshot.Usage(
                            tokens: today.tokens.total,
                            costUsd: today.costUsd,
                            weeklyQuotaUsedToday: model.weeklyQuotaUsageToday(for: platform)?.usedPercentagePoints,
                            tokensPerSecond: today.averageGenerationTokensPerSecond)
                    })
            },
            pinnedAssistant: pinnedAssistant,
            assistantTasks: assistantTasks,
            tasks: tasks.map { task in
                UnreadWidgetSnapshot.Item(
                    platform: task.platform.rawValue,
                    taskID: task.id,
                    title: task.title ?? task.prompt ?? "\(task.platform.displayName) task",
                    prompt: task.prompt,
                    reply: task.reply,
                    turnDuration: task.turnDuration,
                    workspaceName: task.workspacePath.map {
                        URL(fileURLWithPath: $0).lastPathComponent
                    },
                    updatedAt: task.updatedAt,
                    askQuestion: task.askQuestion)
            },
            running: running.map(Self.runningItem),
            background: background.map(Self.runningItem))
    }

    private static func runningItem(_ task: DesktopRunningTask) -> UnreadWidgetSnapshot.RunningItem {
        UnreadWidgetSnapshot.RunningItem(
            platform: task.platform.rawValue,
            taskID: task.id,
            title: task.title ?? "\(task.platform.displayName) task",
            startedAt: task.startedAt,
            activity: task.activity,
            isInterrupted: task.isInterrupted)
    }
}
