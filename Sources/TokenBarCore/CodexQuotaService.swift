import Foundation

public protocol QuotaProviding: Sendable {
    var platform: TokenPlatform { get }
    func fetchQuota() async throws -> QuotaSnapshot
    func normalizeQuota(
        _ snapshot: QuotaSnapshot,
        mergingFrom previous: QuotaSnapshot?,
        now: Date,
        calendar: Calendar) -> QuotaSnapshot
}

public extension QuotaProviding {
    func normalizeQuota(
        _ snapshot: QuotaSnapshot,
        mergingFrom previous: QuotaSnapshot?,
        now: Date,
        calendar _: Calendar) -> QuotaSnapshot
    {
        snapshot.mergingMissingMetadata(from: previous, now: now)
    }
}

extension QuotaSnapshot {
    func mergingMissingMetadata(
        from previous: QuotaSnapshot?,
        now: Date,
        inferResetOnDrop: Bool = false,
        rollPeriodicReset: Bool = false,
        fallbackWeeklyReset: (() -> Date?)? = nil) -> QuotaSnapshot
    {
        let previousSnapshotUpdatedAt = previous?.updatedAt ?? .distantPast
        func merge(
            _ window: QuotaWindowSnapshot?,
            previous: QuotaWindowSnapshot?) -> QuotaWindowSnapshot?
        {
            guard let window else { return nil }
            let windowMinutes = window.windowMinutes ?? previous?.windowMinutes
            let inferredReset: Date? = {
                guard inferResetOnDrop,
                      window.resetsAt == nil,
                      let previous,
                      previous.usedPercent > QuotaResetDetector.resetUsageThreshold,
                      window.usedPercent <= QuotaResetDetector.resetUsageThreshold,
                      self.updatedAt > previousSnapshotUpdatedAt,
                      let windowMinutes,
                      windowMinutes > 0
                else {
                    return nil
                }
                return self.updatedAt.addingTimeInterval(TimeInterval(windowMinutes) * 60)
            }()
            let inheritedReset: Date? = {
                guard window.resetsAt == nil,
                      inferredReset == nil,
                      let reset = previous?.resetsAt,
                      let windowMinutes,
                      windowMinutes > 0
                else {
                    return nil
                }
                if let currentMinutes = window.windowMinutes,
                   let previousMinutes = previous?.windowMinutes,
                   currentMinutes != previousMinutes
                {
                    return nil
                }
                let duration = TimeInterval(windowMinutes) * 60
                if reset > now,
                   reset > self.updatedAt,
                   reset.timeIntervalSince(self.updatedAt) <= duration
                {
                    return reset
                }
                guard rollPeriodicReset else { return nil }
                return Self.nextPeriodicReset(from: reset, every: duration, after: now)
            }()
            let scheduledWeeklyReset: Date? = {
                guard let fallbackWeeklyReset,
                      window.resetsAt == nil,
                      inferredReset == nil,
                      inheritedReset == nil,
                      windowMinutes == 7 * 24 * 60
                else {
                    return nil
                }
                return fallbackWeeklyReset()
            }()
            let resetsAt = window.resetsAt
                ?? inferredReset
                ?? inheritedReset
                ?? scheduledWeeklyReset
            let rolledOverAcrossSample: Bool = {
                guard window.resetsAt == nil,
                      let inheritedReset,
                      let windowMinutes,
                      windowMinutes > 0
                else {
                    return false
                }
                let windowStart = inheritedReset.addingTimeInterval(-TimeInterval(windowMinutes) * 60)
                return self.updatedAt < windowStart
            }()
            let inheritedUsage = Self.inheritedUsage(
                for: window,
                from: previous,
                resetsAt: resetsAt)
            return QuotaWindowSnapshot(
                usedPercent: rolledOverAcrossSample ? 0 : (inheritedUsage ?? window.usedPercent),
                windowMinutes: windowMinutes,
                resetsAt: resetsAt,
                usageKnown: rolledOverAcrossSample ? true : (inheritedUsage == nil ? window.usageKnown : true))
        }
        return QuotaSnapshot(
            session: merge(self.session, previous: previous?.session),
            weekly: merge(self.weekly, previous: previous?.weekly),
            resetCredits: self.resetCredits,
            updatedAt: self.updatedAt,
            origin: self.origin,
            secondaryGroup: self.secondaryGroup)
    }

    /// Keeps a percentage sampled in the same quota window when a newer provider
    /// payload repeats the reset time but omits usage.
    private static func inheritedUsage(
        for window: QuotaWindowSnapshot,
        from previous: QuotaWindowSnapshot?,
        resetsAt: Date?) -> Double?
    {
        guard !window.usageKnown,
              let previous,
              previous.usageKnown,
              previous.usedPercent.isFinite,
              let resetsAt,
              let previousReset = previous.resetsAt,
              abs(previousReset.timeIntervalSince(resetsAt)) <= 1
        else {
            return nil
        }
        return previous.usedPercent
    }

    static func nextPeriodicReset(
        from reset: Date,
        every duration: TimeInterval,
        after referenceDate: Date) -> Date?
    {
        guard reset.timeIntervalSinceReferenceDate.isFinite,
              referenceDate.timeIntervalSinceReferenceDate.isFinite,
              duration.isFinite,
              duration > 0
        else {
            return nil
        }
        if reset > referenceDate { return reset }
        let elapsed = referenceDate.timeIntervalSince(reset)
        let intervals = floor(elapsed / duration) + 1
        let candidate = reset.addingTimeInterval(intervals * duration)
        return candidate.timeIntervalSinceReferenceDate.isFinite ? candidate : nil
    }
}

public enum CodexQuotaServiceError: LocalizedError, Sendable {
    case noQuotaWindows
    case localQuotaUnavailable
    case localQuotaExpired

    public var errorDescription: String? {
        switch self {
        case .noQuotaWindows:
            "Codex did not return a 5-hour or weekly quota window."
        case .localQuotaUnavailable:
            "No Codex quota was found in local session logs. Use Codex to update local quota data."
        case .localQuotaExpired:
            "The quota windows recorded in Codex's local session logs have expired. Use Codex to update local quota data."
        }
    }
}

public struct CodexQuotaService: QuotaProviding, Sendable {
    public let platform = TokenPlatform.codex

    private let loadQuota: @Sendable () async throws -> QuotaSnapshot
    private let loadResetCredits: @Sendable () async throws -> QuotaResetCreditsSnapshot?

    public init(environment: [String: String] = ProcessInfo.processInfo.environment) {
        let quotaClient = CodexLocalQuotaClient(environment: environment)
        self.loadQuota = {
            try quotaClient.fetchQuota()
        }
        self.loadResetCredits = { nil }
    }

    init(loadQuota: @escaping @Sendable () async throws -> QuotaSnapshot) {
        self.loadQuota = loadQuota
        self.loadResetCredits = { nil }
    }

    init(
        loadQuota: @escaping @Sendable () async throws -> QuotaSnapshot,
        loadResetCredits: @escaping @Sendable () async throws -> QuotaResetCreditsSnapshot?)
    {
        self.loadQuota = loadQuota
        self.loadResetCredits = loadResetCredits
    }

    public func fetchQuota() async throws -> QuotaSnapshot {
        let quota = try await self.loadQuota()
        do {
            let resetCredits = try await self.loadResetCredits()
            try Task.checkCancellation()
            return QuotaSnapshot(
                session: quota.session,
                weekly: quota.weekly,
                resetCredits: resetCredits,
                updatedAt: quota.updatedAt)
        } catch is CancellationError {
            throw CancellationError()
        } catch {
            return quota
        }
    }
}
