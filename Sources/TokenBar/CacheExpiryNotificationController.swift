import Foundation
import OSLog
import TokenBarCore
@preconcurrency import UserNotifications

@MainActor
final class CacheExpiryNotificationController: NSObject, UNUserNotificationCenterDelegate {
    nonisolated private static let logger = Logger(subsystem: "com.wuruoye.TokenBar", category: "CacheExpiry")
    nonisolated private static let categoryIdentifier = "TOKENBAR_AGY_CACHE_EXPIRY"
    nonisolated private static let sessionIDKey = "sessionID"
    nonisolated private static let platformKey = "platform"

    private let openSession: @MainActor (TokenPlatform, String) -> Void
    private let onDeliveryResult: @MainActor (String, Int64, Bool) -> Void
    private var isStarted = false
    private var didConfigureDelegate = false

    init(
        openSession: @escaping @MainActor (TokenPlatform, String) -> Void,
        onDeliveryResult: @escaping @MainActor (String, Int64, Bool) -> Void)
    {
        self.openSession = openSession
        self.onDeliveryResult = onDeliveryResult
        super.init()
    }

    private static var supportsSystemNotifications: Bool {
        let env = ProcessInfo.processInfo.environment
        if env["TOKENBAR_DEMO_MODE"] == "1"
            || env.keys.contains(where: { $0.hasPrefix("TOKENBAR_RENDER_") })
        {
            return false
        }
        return Bundle.main.bundleURL.pathExtension.lowercased() == "app"
    }

    func start(requestAuthorizationIfEnabled: Bool) {
        guard !self.isStarted else { return }
        self.isStarted = true
        guard Self.supportsSystemNotifications else {
            Self.logger.info("Skipping UNUserNotificationCenter setup outside .app bundle")
            return
        }
        UNUserNotificationCenter.current().delegate = self
        self.didConfigureDelegate = true
        if requestAuthorizationIfEnabled {
            self.ensureAuthorizationIfNeeded()
        }
    }

    func stop() {
        self.isStarted = false
        if self.didConfigureDelegate, Self.supportsSystemNotifications {
            let center = UNUserNotificationCenter.current()
            if center.delegate === self {
                center.delegate = nil
            }
        }
        self.didConfigureDelegate = false
    }

    func ensureAuthorizationIfNeeded() {
        guard Self.supportsSystemNotifications else { return }
        Task { @MainActor in
            let center = UNUserNotificationCenter.current()
            let settings = await center.notificationSettings()
            guard settings.authorizationStatus == .notDetermined else { return }
            do {
                let granted = try await center.requestAuthorization(options: [.alert, .sound])
                Self.logger.info("Notification authorization granted=\(granted, privacy: .public)")
            } catch {
                Self.logger.error("Notification authorization request failed: \(error.localizedDescription, privacy: .public)")
            }
        }
    }

    func deliver(_ alerts: [DesktopCacheExpiryAlert]) {
        guard !alerts.isEmpty else { return }
        guard Self.supportsSystemNotifications else {
            for alert in alerts {
                self.onDeliveryResult(alert.id, alert.lastTurnAtMillis, false)
            }
            return
        }
        Task { @MainActor [weak self] in
            guard let self else { return }
            for alert in alerts {
                await self.postAlert(alert)
            }
        }
    }

    private func postAlert(_ alert: DesktopCacheExpiryAlert) async {
        let center = UNUserNotificationCenter.current()
        let settings = await center.notificationSettings()
        let allowed: Bool
        switch settings.authorizationStatus {
        case .authorized, .provisional, .ephemeral:
            allowed = true
        case .notDetermined:
            allowed = (try? await center.requestAuthorization(options: [.alert, .sound])) ?? false
        case .denied:
            Self.logger.warning("Skipping cache expiry reminder because notifications are denied: session=\(alert.id, privacy: .public)")
            allowed = false
        @unknown default:
            allowed = false
        }
        guard allowed else {
            self.onDeliveryResult(alert.id, alert.lastTurnAtMillis, false)
            return
        }

        let kTokens = Int((Double(alert.promptTokens) / 1_000.0).rounded())
        let shortTitle = String(alert.title.prefix(36))
        let content = UNMutableNotificationContent()
        content.title = "AGY 会话缓存即将过期"
        content.subtitle = "\(shortTitle)（\(kTokens)k tokens）"
        content.body = "已闲置 \(alert.idleMinutes) 分钟（约 \(alert.approxRemainingMinutes) 分钟后缓存失效），点击可直接打开会话。"
        content.sound = .default
        content.categoryIdentifier = Self.categoryIdentifier
        content.threadIdentifier = "agy-cache-\(alert.id.prefix(8))"
        content.userInfo = [
            Self.platformKey: alert.platform.rawValue,
            Self.sessionIDKey: alert.id,
        ]
        let identifier = "agy-cache-\(alert.id)-\(alert.lastTurnAtMillis)"
        let request = UNNotificationRequest(identifier: identifier, content: content, trigger: nil)
        do {
            try await center.add(request)
            Self.logger.info("Posted cache expiry notification: session=\(alert.id, privacy: .public) tokens=\(alert.promptTokens, privacy: .public) idle=\(alert.idleMinutes, privacy: .public)m")
            self.onDeliveryResult(alert.id, alert.lastTurnAtMillis, true)
        } catch {
            Self.logger.error("Failed to post cache expiry notification for \(alert.id, privacy: .public): \(error.localizedDescription, privacy: .public)")
            self.onDeliveryResult(alert.id, alert.lastTurnAtMillis, false)
        }
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void)
    {
        completionHandler([.banner, .list, .sound])
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void)
    {
        let userInfo = response.notification.request.content.userInfo
        let rawPlatform = userInfo[Self.platformKey] as? String
        let sessionID = (userInfo[Self.sessionIDKey] as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        completionHandler()
        guard let sessionID, !sessionID.isEmpty else { return }
        let platform = rawPlatform.flatMap(TokenPlatform.init(rawValue:)) ?? .antigravity
        Self.logger.info("User clicked cache expiry notification: platform=\(platform.rawValue, privacy: .public) session=\(sessionID, privacy: .public)")
        Task { @MainActor [weak self] in
            self?.openSession(platform, sessionID)
        }
    }
}
