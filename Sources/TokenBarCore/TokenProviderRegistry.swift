import Foundation

public struct TokenProviderDescriptor: Equatable, Identifiable, Sendable {
    public let platform: TokenPlatform
    public let displayName: String
    public let settingsTitle: String
    public let statusAccessibilityName: String
    public let shortLabel: String
    public let settingsKeySuffix: String
    public let defaultEnabled: Bool
    public let appBundleIdentifier: String?
    public let weeklyResetHelperFlag: String?
    public let showsStatusWeeklyQuota: Bool
    public let supportsDesktopTasks: Bool
    public let supportsMemoryTelemetry: Bool

    public var id: TokenPlatform { self.platform }

    public init(
        platform: TokenPlatform,
        displayName: String,
        settingsTitle: String,
        statusAccessibilityName: String,
        shortLabel: String,
        settingsKeySuffix: String,
        defaultEnabled: Bool = true,
        appBundleIdentifier: String? = nil,
        weeklyResetHelperFlag: String? = nil,
        showsStatusWeeklyQuota: Bool,
        supportsDesktopTasks: Bool,
        supportsMemoryTelemetry: Bool = false)
    {
        self.platform = platform
        self.displayName = displayName
        self.settingsTitle = settingsTitle
        self.statusAccessibilityName = statusAccessibilityName
        self.shortLabel = shortLabel
        self.settingsKeySuffix = settingsKeySuffix
        self.defaultEnabled = defaultEnabled
        self.appBundleIdentifier = appBundleIdentifier
        self.weeklyResetHelperFlag = weeklyResetHelperFlag
        self.showsStatusWeeklyQuota = showsStatusWeeklyQuota
        self.supportsDesktopTasks = supportsDesktopTasks
        self.supportsMemoryTelemetry = supportsMemoryTelemetry
    }
}

public enum TokenProviderRegistry {
    public static let all: [TokenProviderDescriptor] = [
        TokenProviderDescriptor(
            platform: .codex,
            displayName: "Codex",
            settingsTitle: "Show Codex",
            statusAccessibilityName: "Codex",
            shortLabel: "C",
            settingsKeySuffix: "showsCodex",
            appBundleIdentifier: "com.openai.codex",
            weeklyResetHelperFlag: "--weekly-reset-ms",
            showsStatusWeeklyQuota: true,
            supportsDesktopTasks: true,
            supportsMemoryTelemetry: true),
        TokenProviderDescriptor(
            platform: .claude,
            displayName: "Claude",
            settingsTitle: "Show Claude Code",
            statusAccessibilityName: "Claude Code",
            shortLabel: "A",
            settingsKeySuffix: "showsClaude",
            appBundleIdentifier: "com.anthropic.claudefordesktop",
            weeklyResetHelperFlag: "--claude-weekly-reset-ms",
            showsStatusWeeklyQuota: true,
            supportsDesktopTasks: true),
        TokenProviderDescriptor(
            platform: .grok,
            displayName: "Grok",
            settingsTitle: "Show Grok Build",
            statusAccessibilityName: "Grok Build",
            shortLabel: "G",
            settingsKeySuffix: "showsGrok",
            weeklyResetHelperFlag: "--grok-weekly-reset-ms",
            showsStatusWeeklyQuota: true,
            supportsDesktopTasks: false),
        TokenProviderDescriptor(
            platform: .antigravity,
            displayName: "Antigravity",
            settingsTitle: "Show Antigravity",
            statusAccessibilityName: "Antigravity",
            shortLabel: "AG",
            settingsKeySuffix: "showsAntigravity",
            appBundleIdentifier: "com.google.antigravity",
            weeklyResetHelperFlag: "--antigravity-weekly-reset-ms",
            showsStatusWeeklyQuota: true,
            supportsDesktopTasks: true),
        TokenProviderDescriptor(
            platform: .workbuddy,
            displayName: "WorkBuddy",
            settingsTitle: "Show WorkBuddy",
            statusAccessibilityName: "WorkBuddy",
            shortLabel: "WB",
            settingsKeySuffix: "showsWorkBuddy",
            appBundleIdentifier: "com.tencent.workbuddy.mac",
            showsStatusWeeklyQuota: false,
            supportsDesktopTasks: true),
        TokenProviderDescriptor(
            platform: .with,
            displayName: "With",
            settingsTitle: "Show With",
            statusAccessibilityName: "With",
            shortLabel: "W",
            settingsKeySuffix: "showsWith",
            appBundleIdentifier: "com.tencent.with",
            showsStatusWeeklyQuota: false,
            supportsDesktopTasks: true),
        TokenProviderDescriptor(
            platform: .opencode,
            displayName: "OpenCode",
            settingsTitle: "Show OpenCode",
            statusAccessibilityName: "OpenCode",
            shortLabel: "OC",
            settingsKeySuffix: "showsOpenCode",
            appBundleIdentifier: "ai.opencode.desktop",
            showsStatusWeeklyQuota: false,
            supportsDesktopTasks: true),
        TokenProviderDescriptor(
            platform: .pi,
            displayName: "Pi",
            settingsTitle: "Show Pi",
            statusAccessibilityName: "Pi",
            shortLabel: "Pi",
            settingsKeySuffix: "showsPi",
            showsStatusWeeklyQuota: false,
            supportsDesktopTasks: false),
    ]

    public static let platforms: [TokenPlatform] = Self.all.map(\.platform)

    private static let byPlatform: [TokenPlatform: TokenProviderDescriptor] = Dictionary(
        uniqueKeysWithValues: Self.all.map { ($0.platform, $0) })

    private static let byBundleIdentifier: [String: TokenPlatform] = Dictionary(
        uniqueKeysWithValues: Self.all.compactMap { descriptor in
            descriptor.appBundleIdentifier.map { ($0, descriptor.platform) }
        })

    public static func descriptor(for platform: TokenPlatform) -> TokenProviderDescriptor? {
        self.byPlatform[platform]
    }

    public static func platform(forBundleIdentifier bundleIdentifier: String) -> TokenPlatform? {
        self.byBundleIdentifier[bundleIdentifier]
    }

    public static func supportsDesktopTasks(_ platform: TokenPlatform) -> Bool {
        self.byPlatform[platform]?.supportsDesktopTasks ?? false
    }

    public static func supportsMemoryTelemetry(_ platform: TokenPlatform) -> Bool {
        self.byPlatform[platform]?.supportsMemoryTelemetry ?? false
    }
}
