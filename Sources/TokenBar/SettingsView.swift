import AppKit
import SwiftUI
import TokenBarCore

struct TokenBarSettingsView: View {
    @Bindable var settings: TokenBarSettings
    @Bindable var loginItem: LoginItemController
    let memoryTelemetry: MemoryTelemetryController?
    let activitySync: ActivitySyncController?
    let syncNow: () -> Void
    let testResetAnimation: () -> Void

    init(
        settings: TokenBarSettings,
        loginItem: LoginItemController = .shared,
        memoryTelemetry: MemoryTelemetryController? = nil,
        activitySync: ActivitySyncController? = nil,
        syncNow: @escaping () -> Void = {},
        testResetAnimation: @escaping () -> Void = {})
    {
        self.settings = settings
        self.loginItem = loginItem
        self.memoryTelemetry = memoryTelemetry
        self.activitySync = activitySync
        self.syncNow = syncNow
        self.testResetAnimation = testResetAnimation
    }

    var body: some View {
        Form {
            Section("Appearance") {
                Picker("Theme color", selection: self.$settings.theme) {
                    ForEach(TokenBarTheme.allCases) { theme in
                        Label {
                            Text(theme.displayName)
                        } icon: {
                            Circle()
                                .fill(theme.color)
                                .frame(width: 9, height: 9)
                        }
                        .tag(theme)
                    }
                }
            }

            Section("Startup") {
                Toggle(
                    "Launch TokenBar at login",
                    isOn: Binding(
                        get: { self.loginItem.isEnabled },
                        set: { self.loginItem.setEnabled($0) }))
                    .disabled(!self.loginItem.isAvailable)

                Text(self.loginItem.detail)
                    .font(.caption)
                    .foregroundStyle(.secondary)

                if self.loginItem.requiresApproval {
                    Button("Open Login Items") {
                        self.loginItem.openSystemSettings()
                    }
                }

                if let errorMessage = self.loginItem.errorMessage {
                    Text(errorMessage)
                        .font(.caption)
                        .foregroundStyle(.red)
                }
            }

            Section("Platforms") {
                ForEach(TokenProviderRegistry.all) { descriptor in
                    Toggle(
                        descriptor.settingsTitle,
                        isOn: Binding(
                            get: { self.settings.isPlatformEnabled(descriptor.platform) },
                            set: { self.settings.setPlatformEnabled($0, for: descriptor.platform) }))
                }

                Text("Controls which providers appear in the menu bar, dashboard, and desktop card. Local activity logs are still read for multi-device sync when enabled.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Section("Desktop") {
                Toggle("Show desktop card", isOn: self.$settings.showsDesktopCard)

                Text("A card on the desktop, below your windows, lists unread and running tasks for enabled desktop platforms and glows while anything is unread. Drag it to move it; right-click it to hide it.")
                    .font(.caption)
                    .foregroundStyle(.secondary)

                if self.settings.isPlatformEnabled(.antigravity) {
                    Toggle(
                        "Notify before Antigravity cache expires",
                        isOn: self.$settings.notifiesAntigravityCacheExpiry)

                    Text("Sends a local notification during 09:30–22:30 when an unfinished Antigravity session with 100k+ tokens has been idle for 45–58 minutes. Clicking the notification opens the session.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }

            Section("Activity") {
                Picker("Statistics timezone", selection: self.$settings.statisticsTimeZone) {
                    ForEach(TokenBarStatisticsTimeZone.allCases) { timeZone in
                        Text(timeZone.displayName).tag(timeZone)
                    }
                }

                Text("UTC groups today and daily totals by Coordinated Universal Time instead of your Mac's local timezone.")
                    .font(.caption)
                    .foregroundStyle(.secondary)

                Picker("Recent sessions", selection: self.$settings.recentSessionCount) {
                    ForEach(TokenBarRecentSessionCount.allCases) { count in
                        Text("\(count.rawValue)").tag(count)
                    }
                }

                Toggle(
                    "Show full request content on hover",
                    isOn: self.$settings.showsFullRequestContentOnHover)
            }

            Section("Quota") {
                Toggle(
                    "Use weekdays only for weekly pace",
                    isOn: self.$settings.usesWeekdayWeeklyPacing)

                Text("Splits weekly pace into five workdays. Saturday and Sunday do not advance expected usage.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            if let activitySync = self.activitySync {
                Section("Multi-device sync") {
                    Toggle("Sync activity across devices", isOn: self.$settings.syncEnabled)

                    TextField(
                        "Server URL",
                        text: self.$settings.syncServerURL,
                        prompt: Text("https://sync.example.com"))

                    SecureField(
                        "Device access token",
                        text: Binding(
                            get: { activitySync.token },
                            set: { activitySync.token = $0 }))

                    TextField("Device name", text: self.$settings.syncDeviceName)

                    LabeledContent("Device ID") {
                        Text(self.settings.syncDeviceID)
                            .font(.system(.caption, design: .monospaced))
                            .textSelection(.enabled)
                    }

                    HStack(spacing: 8) {
                        Circle()
                            .fill(self.syncStatusColor(
                                self.syncDisplayPhase(activitySync.report)))
                            .frame(width: 7, height: 7)
                        Text(self.syncStatusTitle(activitySync.report))
                        Spacer()
                        Button("Sync Now") {
                            self.syncNow()
                        }
                        .disabled(
                            !self.settings.syncEnabled
                                || activitySync.report.phase == .syncing)
                    }

                    if self.settings.syncEnabled,
                       let message = activitySync.credentialMessage
                        ?? activitySync.configurationMessage
                        ?? activitySync.report.message,
                       !message.isEmpty
                    {
                        Text(message)
                            .font(.caption)
                            .foregroundStyle(
                                activitySync.report.phase == .success
                                    ? Color.secondary
                                    : Color.red)
                    }

                    Text("Uploads session names and IDs with token counts, models, and timing so synced sessions can be identified and copied. Prompt/output text, workspace details, absolute paths, and provider credentials are removed before transmission. Sync failures never replace local activity data.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }

            if let memoryTelemetry = self.memoryTelemetry,
               self.settings.isPlatformEnabled(.codex)
            {
                Section("Codex Memory") {
                    Toggle(
                        "Monitor Codex Memory usage",
                        isOn: self.$settings.monitorsCodexMemory)

                    Text("When off, TokenBar stops its local receiver, hides Memory usage, and excludes Memory telemetry from multi-device sync. This does not change Codex's memory setting.")
                        .font(.caption)
                        .foregroundStyle(.secondary)

                    if self.settings.monitorsCodexMemory {
                        LabeledContent("Receiver") {
                            HStack(spacing: 6) {
                                Circle()
                                    .fill(memoryTelemetry.receiverState.isListening ? Color.green : Color.orange)
                                    .frame(width: 7, height: 7)
                                Text(memoryTelemetry.receiverState.title)
                            }
                        }

                        Text(memoryTelemetry.receiverState.detail ?? "")
                            .font(.caption)
                            .foregroundStyle(.secondary)

                        LabeledContent("Codex config") {
                            Text(memoryTelemetry.configurationState.title)
                        }

                        Text(memoryTelemetry.configurationState.detail)
                            .font(.caption)
                            .foregroundStyle(.secondary)

                        if memoryTelemetry.configurationState.canInstall {
                            Button(
                                memoryTelemetry.configurationState == .needsAnalytics
                                    ? "Enable Codex Analytics"
                                    : "Enable Memory Metrics")
                            {
                                memoryTelemetry.installConfiguration()
                            }
                        }

                        if let message = memoryTelemetry.configurationErrorMessage {
                            Text(message)
                                .font(.caption)
                                .foregroundStyle(.red)
                        }

                        Text("Codex loads this setting when its local process starts. Restart Codex or ChatGPT once after enabling. Logs, traces, and prompt text stay disabled.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }

            Section("Updates") {
                Picker("Refresh in background", selection: self.$settings.refreshInterval) {
                    ForEach(TokenBarRefreshInterval.allCases) { interval in
                        Text(interval.displayName).tag(interval)
                    }
                }
            }

            Section("Celebrations") {
                LabeledContent("Confetti when quota resets") {
                    HStack(spacing: 8) {
                        Picker("", selection: self.$settings.resetCelebration) {
                            ForEach(TokenBarResetCelebration.allCases) { option in
                                Text(option.displayName).tag(option)
                            }
                        }
                        .labelsHidden()

                        Button("Test Animation") {
                            self.testResetAnimation()
                        }
                    }
                }

                Text("Plays a click-through animation from the provider's menu bar section.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            HStack {
                Spacer()
                Button("Restore Defaults") {
                    self.settings.resetToDefaults()
                    self.loginItem.setEnabled(false)
                }
            }
        }
        .formStyle(.grouped)
        .frame(
            width: self.activitySync == nil ? 440 : 480,
            height: self.activitySync == nil
                ? (self.memoryTelemetry == nil ? 620 : 760)
                : 820)
        .onAppear {
            self.loginItem.refresh()
        }
        .onReceive(NotificationCenter.default.publisher(
            for: NSApplication.didBecomeActiveNotification))
        { _ in
            self.loginItem.refresh()
        }
    }

    private func syncStatusTitle(_ report: ActivitySyncReport) -> String {
        switch self.syncDisplayPhase(report) {
        case .disabled:
            "Disabled"
        case .ready:
            "Ready"
        case .syncing:
            "Syncing…"
        case .success:
            report.deviceCount == 1 ? "1 device synced" : "\(report.deviceCount) devices synced"
        case .partial:
            "Partial sync"
        case .failure:
            "Sync failed"
        }
    }

    private func syncDisplayPhase(_ report: ActivitySyncReport) -> ActivitySyncPhase {
        guard self.settings.syncEnabled else { return .disabled }
        return report.phase == .disabled ? .ready : report.phase
    }

    private func syncStatusColor(_ phase: ActivitySyncPhase) -> Color {
        switch phase {
        case .success: .green
        case .syncing: .blue
        case .partial, .failure: .orange
        case .disabled, .ready: .secondary
        }
    }
}

extension TokenBarTheme {
    var color: Color {
        switch self {
        case .system: .accentColor
        case .blue: .blue
        case .purple: .purple
        case .green: .green
        case .orange: .orange
        case .pink: .pink
        }
    }
}
