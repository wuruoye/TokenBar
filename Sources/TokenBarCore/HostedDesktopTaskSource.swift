import Foundation

final class WorkBuddyDesktopTaskSource: DesktopPlatformTaskSource, @unchecked Sendable {
    let platform = TokenPlatform.workbuddy

    private let queue: DispatchQueue
    private let reader: DesktopUnreadTaskReader
    private let publish: DesktopPlatformPublish
    private let publishRunning: DesktopPlatformPublishRunning

    private var databasePath: String?
    private var projectsPrefix: String?
    private var launch: DesktopUnreadTaskReader.ClaudeLaunch?
    private var generation: UInt64 = 0
    private var isEnabled = false
    private var recountScheduled = false

    init(
        queue: DispatchQueue,
        reader: DesktopUnreadTaskReader,
        publish: @escaping DesktopPlatformPublish,
        publishRunning: @escaping DesktopPlatformPublishRunning)
    {
        self.queue = queue
        self.reader = reader
        self.publish = publish
        self.publishRunning = publishRunning
    }

    func start() {
        self.isEnabled = true
        self.recountFull()
    }

    func stopWatching() {
        self.isEnabled = false
        self.generation &+= 1
        self.recountScheduled = false
    }

    func watchRoots() -> [String] {
        guard let root = DesktopUnreadTaskWatcher.canonicalPath(self.reader.hosted.workBuddyHome) else {
            self.databasePath = nil
            self.projectsPrefix = nil
            return []
        }
        self.databasePath = root + "/workbuddy.db"
        self.projectsPrefix = root + "/projects/"
        return [root]
    }

    func matchEvent(path: String) -> DesktopEventMatch {
        if let database = self.databasePath, path == database || path.hasPrefix(database + "-") {
            return .full
        }
        if let projects = self.projectsPrefix, path.hasPrefix(projects), path.hasSuffix(".jsonl") {
            return .full
        }
        return .none
    }

    func handleEvent(_ match: DesktopEventMatch) {
        guard self.isEnabled, match != .none else { return }
        self.scheduleRecount()
    }

    func handleExternalBackgroundChange() {
        guard self.isEnabled else { return }
        self.recountFull()
    }

    func recountFull() {
        guard self.isEnabled else { return }
        let now = Date()
        let hosted = self.reader.hosted
        let sessions = hosted.workBuddySessions(now: now)
        let externalBackground = ExternalBackgroundTaskReader(directory: self.reader.backgroundTasksDirectory)
            .tasks(platform: TokenPlatform.workbuddy.rawValue, now: now)
        self.launch = DesktopUnreadTaskReader.appLaunch(
            executableName: "Electron",
            bundleName: "WorkBuddy",
            reusing: self.launch)
        let isAppRunning = self.launch != nil
        let transcripts = hosted.workBuddyTranscripts()
        var unread: [DesktopUnreadTask] = []
        var running: [DesktopRunningTask] = []
        for session in sessions {
            let externalTask = externalBackground[session.id].map { task in
                DesktopRunningTask(
                    platform: .workbuddy,
                    id: session.id,
                    title: session.title ?? task.name,
                    startedAt: task.startedAt,
                    activity: task.activity,
                    isInBackground: true,
                    isInterrupted: task.isInterrupted)
            }
            let transcript = transcripts[session.id]
            let modifiedAt = transcript.flatMap {
                (try? FileManager.default.attributesOfItem(atPath: $0.path))?[.modificationDate] as? Date
            }
            let isLive = isAppRunning
                && modifiedAt.map { now.timeIntervalSince($0) < DesktopRunningTaskLiveness.quietLimit } == true
            if !session.unread && !isLive {
                if let externalTask {
                    running.append(externalTask)
                }
                continue
            }
            guard let transcript else {
                if let externalTask {
                    running.append(externalTask)
                }
                continue
            }
            let turn = hosted.workBuddyLastTurn(transcript: transcript)
            if isLive, let turn, turn.isOpen {
                running.append(DesktopRunningTask(
                    platform: .workbuddy,
                    id: session.id,
                    title: session.title ?? turn.prompt,
                    startedAt: turn.startedAt,
                    activity: turn.activity))
                continue
            }
            if let externalTask {
                running.append(externalTask)
            }
            guard session.unread else { continue }
            let duration: TimeInterval? = {
                guard let startedAt = turn?.startedAt, let endedAt = turn?.endedAt else { return nil }
                return endedAt.timeIntervalSince(startedAt)
            }()
            unread.append(DesktopUnreadTask(
                platform: .workbuddy,
                id: session.id,
                title: session.title,
                prompt: turn?.prompt,
                reply: turn?.reply,
                turnDuration: duration.flatMap { $0 > 0 ? $0 : nil },
                workspacePath: session.workspacePath,
                updatedAt: turn?.endedAt ?? session.lastActivityAt))
        }
        unread.sort { ($0.updatedAt ?? .distantPast) > ($1.updatedAt ?? .distantPast) }
        running.sort { ($0.startedAt ?? .distantPast) > ($1.startedAt ?? .distantPast) }
        self.publish(.workbuddy, unread, Set(sessions.map(\.id)), nil)
        self.publishRunning(.workbuddy, running)
    }

    func recountPeriodic() {
        self.recountFull()
    }

    func setAppActive(_ isActive: Bool) {}

    func markViewed(id: String, at date: Date) {}

    private func scheduleRecount() {
        guard self.isEnabled, !self.recountScheduled else { return }
        self.recountScheduled = true
        let token = self.generation
        self.queue.asyncAfter(deadline: .now() + 0.5) { [weak self] in
            guard let self, self.isEnabled, self.generation == token else { return }
            self.recountScheduled = false
            self.recountFull()
        }
    }
}

final class WithDesktopTaskSource: DesktopPlatformTaskSource, @unchecked Sendable {
    let platform = TokenPlatform.with

    private let queue: DispatchQueue
    private let reader: DesktopUnreadTaskReader
    private let publish: DesktopPlatformPublish
    private let publishRunning: DesktopPlatformPublishRunning

    private var databasePath: String?
    private var launch: DesktopUnreadTaskReader.ClaudeLaunch?
    private var generation: UInt64 = 0
    private var isEnabled = false
    private var recountScheduled = false

    init(
        queue: DispatchQueue,
        reader: DesktopUnreadTaskReader,
        publish: @escaping DesktopPlatformPublish,
        publishRunning: @escaping DesktopPlatformPublishRunning)
    {
        self.queue = queue
        self.reader = reader
        self.publish = publish
        self.publishRunning = publishRunning
    }

    func start() {
        self.isEnabled = true
        self.recountFull()
    }

    func stopWatching() {
        self.isEnabled = false
        self.generation &+= 1
        self.recountScheduled = false
    }

    func watchRoots() -> [String] {
        guard let root = DesktopUnreadTaskWatcher.canonicalPath(self.reader.hosted.withSupportDirectory) else {
            self.databasePath = nil
            return []
        }
        self.databasePath = root + "/data.db"
        return [root]
    }

    func matchEvent(path: String) -> DesktopEventMatch {
        if let database = self.databasePath, path == database || path.hasPrefix(database + "-") {
            return .full
        }
        return .none
    }

    func handleEvent(_ match: DesktopEventMatch) {
        guard self.isEnabled, match != .none else { return }
        self.scheduleRecount()
    }

    func handleExternalBackgroundChange() {
        guard self.isEnabled else { return }
        self.recountFull()
    }

    func recountFull() {
        guard self.isEnabled else { return }
        let now = Date()
        let hosted = self.reader.hosted
        let externalBackground = ExternalBackgroundTaskReader(directory: self.reader.backgroundTasksDirectory)
            .tasks(platform: TokenPlatform.with.rawValue, now: now)
        self.launch = DesktopUnreadTaskReader.appLaunch(
            executableName: "With",
            bundleName: "With",
            reusing: self.launch)
        let isAppRunning = self.launch != nil
        var unread: [DesktopUnreadTask] = []
        var running: [DesktopRunningTask] = []
        for session in hosted.withSessions(now: now) {
            let turn = session.latestMessageID.flatMap(hosted.withTurn(messageID:))
            if session.isStreaming {
                let isLive = isAppRunning && session.lastActivityAt.map {
                    now.timeIntervalSince($0) < DesktopRunningTaskLiveness.quietLimit
                } == true
                if isLive {
                    running.append(DesktopRunningTask(
                        platform: .with,
                        id: session.id,
                        title: turn?.prompt,
                        startedAt: session.requestedAt))
                } else if let task = externalBackground[session.id] {
                    running.append(DesktopRunningTask(
                        platform: .with,
                        id: session.id,
                        title: turn?.prompt ?? task.name,
                        startedAt: task.startedAt,
                        activity: task.activity,
                        isInBackground: true,
                        isInterrupted: task.isInterrupted))
                }
                continue
            }
            if let task = externalBackground[session.id] {
                running.append(DesktopRunningTask(
                    platform: .with,
                    id: session.id,
                    title: turn?.prompt ?? task.name,
                    startedAt: task.startedAt,
                    activity: task.activity,
                    isInBackground: true,
                    isInterrupted: task.isInterrupted))
            }
            guard session.unread else { continue }
            unread.append(DesktopUnreadTask(
                platform: .with,
                id: session.id,
                title: nil,
                prompt: turn?.prompt,
                reply: turn?.reply,
                turnDuration: turn?.duration,
                workspacePath: nil,
                updatedAt: session.lastActivityAt))
        }
        unread.sort { ($0.updatedAt ?? .distantPast) > ($1.updatedAt ?? .distantPast) }
        running.sort { ($0.startedAt ?? .distantPast) > ($1.startedAt ?? .distantPast) }
        self.publish(.with, unread, nil, nil)
        self.publishRunning(.with, running)
    }

    func recountPeriodic() {
        self.recountFull()
    }

    func setAppActive(_ isActive: Bool) {}

    func markViewed(id: String, at date: Date) {}

    private func scheduleRecount() {
        guard self.isEnabled, !self.recountScheduled else { return }
        self.recountScheduled = true
        let token = self.generation
        self.queue.asyncAfter(deadline: .now() + 0.5) { [weak self] in
            guard let self, self.isEnabled, self.generation == token else { return }
            self.recountScheduled = false
            self.recountFull()
        }
    }
}

final class OpenCodeDesktopTaskSource: DesktopPlatformTaskSource, @unchecked Sendable {
    let platform = TokenPlatform.opencode

    private let queue: DispatchQueue
    private let reader: DesktopUnreadTaskReader
    private let publish: DesktopPlatformPublish
    private let publishRunning: DesktopPlatformPublishRunning

    private var databasePath: String?
    private var generation: UInt64 = 0
    private var isEnabled = false
    private var recountScheduled = false

    init(
        queue: DispatchQueue,
        reader: DesktopUnreadTaskReader,
        publish: @escaping DesktopPlatformPublish,
        publishRunning: @escaping DesktopPlatformPublishRunning)
    {
        self.queue = queue
        self.reader = reader
        self.publish = publish
        self.publishRunning = publishRunning
    }

    func start() {
        self.isEnabled = true
        self.recountFull()
    }

    func stopWatching() {
        self.isEnabled = false
        self.generation &+= 1
        self.recountScheduled = false
    }

    func watchRoots() -> [String] {
        guard let root = DesktopUnreadTaskWatcher.canonicalPath(self.reader.hosted.openCodeDataDirectory) else {
            self.databasePath = nil
            return []
        }
        self.databasePath = root + "/opencode.db"
        return [root]
    }

    func matchEvent(path: String) -> DesktopEventMatch {
        if let database = self.databasePath, path == database || path.hasPrefix(database + "-") {
            return .full
        }
        return .none
    }

    func handleEvent(_ match: DesktopEventMatch) {
        guard self.isEnabled, match != .none else { return }
        self.scheduleRecount()
    }

    func handleExternalBackgroundChange() {
        guard self.isEnabled else { return }
        self.recountFull()
    }

    func recountFull() {
        guard self.isEnabled else { return }
        let now = Date()
        let hosted = self.reader.hosted
        let sessions = hosted.openCodeSessions(now: now)
        let externalBackground = ExternalBackgroundTaskReader(directory: self.reader.backgroundTasksDirectory)
            .tasks(platform: TokenPlatform.opencode.rawValue, now: now)
        var unread: [DesktopUnreadTask] = []
        var running: [DesktopRunningTask] = []
        for session in sessions {
            let externalTask = externalBackground[session.id].map { task in
                DesktopRunningTask(
                    platform: .opencode,
                    id: session.id,
                    title: session.title ?? task.name,
                    startedAt: task.startedAt,
                    activity: task.activity,
                    isInBackground: true,
                    isInterrupted: task.isInterrupted)
            }
            if session.isRunning {
                let lastActive = session.updatedAt ?? session.busyAt
                let isLive = lastActive.map {
                    now.timeIntervalSince($0) < DesktopRunningTaskLiveness.quietLimit
                } == true
                guard isLive else {
                    if let externalTask {
                        running.append(externalTask)
                    }
                    continue
                }
                let turn = hosted.openCodeLastTurn(sessionID: session.id)
                if let askQuestion = turn?.askQuestion {
                    unread.append(DesktopUnreadTask(
                        platform: .opencode,
                        id: session.id,
                        title: session.title,
                        prompt: turn?.prompt,
                        reply: turn?.reply,
                        askQuestion: askQuestion,
                        turnDuration: nil,
                        workspacePath: session.workspacePath,
                        updatedAt: session.updatedAt ?? session.busyAt))
                    if let externalTask {
                        running.append(externalTask)
                    }
                } else {
                    running.append(DesktopRunningTask(
                        platform: .opencode,
                        id: session.id,
                        title: session.title ?? turn?.prompt,
                        startedAt: session.busyAt,
                        activity: turn?.activity))
                }
                continue
            }
            if let externalTask {
                running.append(externalTask)
            }
            guard session.unread else { continue }
            let turn = hosted.openCodeLastTurn(sessionID: session.id)
            let duration: TimeInterval? = {
                guard let busyAt = session.busyAt, let idleAt = session.idleAt else { return nil }
                let elapsed = idleAt.timeIntervalSince(busyAt)
                return elapsed > 0 ? elapsed : nil
            }()
            unread.append(DesktopUnreadTask(
                platform: .opencode,
                id: session.id,
                title: session.title,
                prompt: turn?.prompt,
                reply: turn?.reply,
                askQuestion: turn?.askQuestion,
                turnDuration: duration,
                workspacePath: session.workspacePath,
                updatedAt: session.idleAt ?? session.updatedAt))
        }
        unread.sort { ($0.updatedAt ?? .distantPast) > ($1.updatedAt ?? .distantPast) }
        running.sort { ($0.startedAt ?? .distantPast) > ($1.startedAt ?? .distantPast) }
        self.publish(.opencode, unread, Set(sessions.map(\.id)), nil)
        self.publishRunning(.opencode, running)
    }

    func recountPeriodic() {
        self.recountFull()
    }

    func setAppActive(_ isActive: Bool) {}

    func markViewed(id: String, at date: Date) {}

    private func scheduleRecount() {
        guard self.isEnabled, !self.recountScheduled else { return }
        self.recountScheduled = true
        let token = self.generation
        self.queue.asyncAfter(deadline: .now() + 0.5) { [weak self] in
            guard let self, self.isEnabled, self.generation == token else { return }
            self.recountScheduled = false
            self.recountFull()
        }
    }
}
