import AppKit
import SwiftUI
import TokenBarCore

/// The desktop card's content: unread tasks with their replies, then running
/// tasks, tasks whose work runs on in the background, and the tasks read last,
/// laid out for the card's widget size so nothing scrolls or is cut off. While
/// anything is unread the card breathes with a soft red glow, and each running
/// task turns a ring.
struct DesktopCardView: View {
    enum DragPhase {
        case changed
        case ended
    }

    /// Room around the card for the glow, which a window would otherwise clip.
    static let glowRoom: CGFloat = 22
    /// The corner radius of macOS desktop widgets.
    static let cornerRadius: CGFloat = 27.88
    /// Claude's cream (`#FAF9F5`) in the light appearance, the window color
    /// in the dark one.
    private static let background = Color(nsColor: NSColor(name: nil) { appearance in
        appearance.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua
            ? .windowBackgroundColor
            : NSColor(srgbRed: 0xFA / 255, green: 0xF9 / 255, blue: 0xF5 / 255, alpha: 1)
    })
    private static let padding: CGFloat = 14

    let state: DesktopCardState
    let sessionInfo: (String, String) -> DesktopSessionInfo
    let open: (String, String) -> Void
    let openNewSession: (TokenPlatform) -> Void
    let drag: (DragPhase) -> Void
    let resize: (DragPhase) -> Void
    let setSize: (DesktopCardSize) -> Void
    let hide: () -> Void
    @State private var isHovered = false

    /// The height that shows every row of `snapshot` in the two-column layout,
    /// from the minimum height of `automatic` up to `maxHeight`.
    static func automaticHeight(
        for snapshot: UnreadWidgetSnapshot,
        maxHeight: CGFloat = .greatestFiniteMagnitude) -> CGFloat
    {
        let minHeight = DesktopCardSize.automatic.points.height
        let overhead = Self.padding * 2 + CardMetrics.headerHeight + CardMetrics.headerSpacing
        let available = max(0, maxHeight - overhead)
        let needed = overhead + CardMetrics.columnHeight(for: snapshot, maxHeight: available)
        return maxHeight >= minHeight ? min(maxHeight, max(minHeight, needed)) : maxHeight
    }

    var body: some View {
        let snapshot = self.state.snapshot
        let size = self.state.points
        let inner = CGSize(width: size.width - Self.padding * 2, height: size.height - Self.padding * 2)
        // The rows are laid out for the size the card is heading to, while the
        // card itself follows its window as that resizes. Without the minimum,
        // rows wider than a growing window would widen the card past it, and
        // the window would center the card, moving its left edge.
        self.content(snapshot, in: inner)
            .frame(width: inner.width, height: inner.height, alignment: .topLeading)
            .padding(Self.padding)
            .frame(minWidth: 0, maxWidth: .infinity, minHeight: 0, maxHeight: .infinity, alignment: .topLeading)
            .clipShape(RoundedRectangle(cornerRadius: Self.cornerRadius, style: .continuous))
            .background {
                // Opaque like a full-color desktop widget. `BreathingGlow` draws
                // the drop shadow once in Core Animation; a SwiftUI shadow would
                // be re-rendered with every redraw.
                let shape = RoundedRectangle(cornerRadius: Self.cornerRadius, style: .continuous)
                ZStack {
                    shape.fill(Self.background)
                    shape.strokeBorder(Color.primary.opacity(0.08), lineWidth: 0.5)
                }
            }
            .overlay {
                BreathingGlow(
                    cornerRadius: Self.cornerRadius,
                    inset: Self.glowRoom,
                    isActive: !snapshot.tasks.isEmpty,
                    animates: self.state.isVisible)
                    .padding(-Self.glowRoom)
            }
            .overlay(alignment: .bottomTrailing) {
                ResizeGrip(resize: self.resize)
                    .opacity(self.isHovered ? 1 : 0)
            }
            .contentShape(RoundedRectangle(cornerRadius: Self.cornerRadius, style: .continuous))
            .onHover { self.isHovered = $0 }
            .animation(.easeOut(duration: 0.2), value: self.isHovered)
            .gesture(
                DragGesture(minimumDistance: 3, coordinateSpace: .global)
                    .onChanged { _ in self.drag(.changed) }
                    .onEnded { _ in self.drag(.ended) })
            .contextMenu {
                Picker("Size", selection: Binding(get: { self.state.size }, set: self.setSize)) {
                    ForEach(DesktopCardSize.allCases) { size in
                        Text(size.title).tag(size)
                    }
                }
                .pickerStyle(.inline)
                Divider()
                Button("Hide Desktop Card", action: self.hide)
            }
            .padding(Self.glowRoom)
    }

    private static let rowTransition = AnyTransition.asymmetric(
        insertion: .opacity.combined(with: .move(edge: .top)),
        removal: .opacity)

    @ViewBuilder
    private func content(_ snapshot: UnreadWidgetSnapshot, in inner: CGSize) -> some View {
        switch self.state.size {
        case .small:
            self.smallContent(snapshot)
        case .medium:
            self.mediumContent(snapshot)
        case .large:
            VStack(alignment: .leading, spacing: CardMetrics.headerSpacing) {
                CardHeader(
                    snapshot: snapshot,
                    pinnedChip: nil,
                    animates: self.state.isVisible,
                    open: self.open,
                    openNewSession: self.openNewSession,
                    assistantContextMenu: { self.sessionContextAnchor(for: $0) })
                self.listContent(
                    snapshot,
                    height: inner.height - CardMetrics.headerHeight - CardMetrics.headerSpacing)
            }
        case .automatic, .extraLarge:
            VStack(alignment: .leading, spacing: CardMetrics.headerSpacing) {
                CardHeader(
                    snapshot: snapshot,
                    pinnedChip: nil,
                    animates: self.state.isVisible,
                    open: self.open,
                    openNewSession: self.openNewSession,
                    assistantContextMenu: { self.sessionContextAnchor(for: $0) })
                self.columnContent(
                    snapshot,
                    height: inner.height - CardMetrics.headerHeight - CardMetrics.headerSpacing,
                    showsUnread: inner.width > CardMetrics.columnWidth)
            }
        }
    }

    /// The count, then the newest unread task, with running tasks, or else
    /// background ones, summed up at the bottom.
    @ViewBuilder
    private func smallContent(_ snapshot: UnreadWidgetSnapshot) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 6) {
                BreathingBadge(count: snapshot.unreadCount, animates: self.state.isVisible)
                Text("Unread")
                    .font(CardFont.sans(13, .semibold))
                    .foregroundStyle(snapshot.unreadCount > 0 ? .primary : .secondary)
                    .lineLimit(1)
                    .fixedSize()
                Spacer(minLength: 2)
                if let assistant = snapshot.pinnedAssistant {
                    PinnedAssistantChip(
                        assistant: assistant,
                        managedCount: snapshot.assistantTasks.count,
                        showsTitle: false,
                        animates: self.state.isVisible)
                    {
                        self.open(assistant.platform, assistant.taskID)
                    }
                    .background(self.sessionContextAnchor(for: assistant))
                }
            }
            if let task = snapshot.tasks.first {
                Button { self.open(task.platform, task.taskID) } label: {
                    VStack(alignment: .leading, spacing: 2) {
                        HStack(spacing: 5) {
                            UnreadPlatformIcon(platform: task.platform, size: 11)
                            CardTimeText(date: task.updatedAt)
                        }
                        Text(task.title)
                            .font(CardFont.sans(12, .semibold))
                            .lineLimit(
                                snapshot.running.isEmpty && snapshot.background.isEmpty && snapshot.assistantTasks.isEmpty
                                    ? 3 : 2)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .background(self.sessionContextAnchor(for: task, isUnread: true))
            } else {
                Label("All caught up", systemImage: "checkmark.circle")
                    .font(CardFont.sans(12, .medium))
                    .foregroundStyle(.secondary)
            }
            Spacer(minLength: 0)
            self.summaryRow(snapshot)
        }
    }

    /// Two short unread rows, or one and a running summary. With nothing
    /// unread, the tasks read last take their place.
    @ViewBuilder
    private func mediumContent(_ snapshot: UnreadWidgetSnapshot) -> some View {
        let hasSummary = !snapshot.running.isEmpty || !snapshot.background.isEmpty || !snapshot.assistantTasks.isEmpty
        let limit = hasSummary ? 1 : 2
        let rows = Array(snapshot.tasks.prefix(limit))
        let showsPinnedRow = snapshot.pinnedAssistant != nil && rows.isEmpty
        let recentLimit = showsPinnedRow ? (hasSummary ? 0 : 1) : limit
        VStack(alignment: .leading, spacing: CardMetrics.headerSpacing) {
            CardHeader(
                snapshot: snapshot,
                pinnedChip: showsPinnedRow ? nil : snapshot.pinnedAssistant,
                animates: self.state.isVisible,
                open: self.open,
                openNewSession: self.openNewSession,
                assistantContextMenu: { self.sessionContextAnchor(for: $0) })
            if let assistant = snapshot.pinnedAssistant, showsPinnedRow {
                self.pinnedAssistantRow(assistant, managedCount: snapshot.assistantTasks.count)
            }
            if rows.isEmpty {
                if snapshot.recent.isEmpty {
                    if !showsPinnedRow || !hasSummary {
                        CaughtUpRow()
                    }
                } else if recentLimit > 0 {
                    self.compactSection(
                        "Recently read",
                        rows: Array(snapshot.recent.prefix(recentLimit)),
                        isUnread: false)
                }
            }
            VStack(alignment: .leading, spacing: 0) {
                ForEach(Array(rows.enumerated()), id: \.element.id) { index, task in
                    VStack(spacing: 0) {
                        if index > 0 {
                            Divider().padding(.leading, CardGrid.textInset)
                        }
                        UnreadCardRow(task: task, replyLines: 1, showsDetails: false) {
                            self.open(task.platform, task.taskID)
                        }
                        .background(self.sessionContextAnchor(for: task, isUnread: true))
                    }
                    .transition(Self.rowTransition)
                }
            }
            Spacer(minLength: 0)
            self.summaryRow(snapshot)
        }
    }

    @ViewBuilder
    private func summaryRow(_ snapshot: UnreadWidgetSnapshot) -> some View {
        let isInBackground = snapshot.running.isEmpty
        let tasks = isInBackground ? snapshot.background : snapshot.running
        if let task = tasks.first {
            RunningSummaryRow(running: tasks, isInBackground: isInBackground, animates: self.state.isVisible) {
                self.open(task.platform, task.taskID)
            }
            .background(SessionContextMenuAnchor {
                DesktopSessionMenuBuilder.makeSummaryMenu(
                    tasks: tasks,
                    isInBackground: isInBackground,
                    sessionInfo: self.sessionInfo)
            })
        } else if let managed = snapshot.assistantTasks.first {
            let summaryItems = snapshot.assistantTasks.map {
                UnreadWidgetSnapshot.RunningItem(
                    platform: $0.platform,
                    taskID: $0.originTaskID ?? snapshot.pinnedAssistant?.taskID ?? $0.id,
                    title: "Assistant · \($0.name)",
                    startedAt: $0.startedAt,
                    activity: $0.subtitle)
            }
            RunningSummaryRow(running: summaryItems, isInBackground: false, animates: self.state.isVisible) {
                self.openAssistantTask(managed, fallbackAssistant: snapshot.pinnedAssistant)
            }
            .background(self.sessionContextAnchor(for: managed, fallbackAssistant: snapshot.pinnedAssistant))
        }
    }

    /// Full unread rows, then the running tasks, assistant-managed tasks, the
    /// background ones, and the tasks read last, as many of each as fit.
    @ViewBuilder
    private func listContent(_ snapshot: UnreadWidgetSnapshot, height: CGFloat) -> some View {
        let fit = CardMetrics.fit(
            hasPinned: snapshot.pinnedAssistant != nil,
            unread: snapshot.tasks.count,
            running: snapshot.running.count,
            assistantTasks: snapshot.assistantTasks.count,
            background: snapshot.background.count,
            recent: snapshot.recent.count,
            height: height)
        VStack(alignment: .leading, spacing: CardMetrics.sectionGap) {
            if let assistant = snapshot.pinnedAssistant {
                self.pinnedAssistantRow(assistant, managedCount: snapshot.assistantTasks.count)
            }
            if snapshot.tasks.isEmpty,
               snapshot.recent.isEmpty,
               snapshot.running.isEmpty,
               snapshot.assistantTasks.isEmpty,
               snapshot.background.isEmpty
            {
                CaughtUpRow()
            }
            if fit.unread > 0 {
                self.unreadRows(Array(snapshot.tasks.prefix(fit.unread)))
            }
            if fit.running > 0 {
                self.runningSection(snapshot.running, rows: fit.running, isInBackground: false)
            }
            if fit.assistantTasks > 0 {
                self.assistantTasksSection(
                    snapshot.assistantTasks,
                    rows: fit.assistantTasks,
                    fallbackAssistant: snapshot.pinnedAssistant)
            }
            if fit.background > 0 {
                self.runningSection(snapshot.background, rows: fit.background, isInBackground: true)
            }
            if fit.recent > 0 {
                self.compactSection("Recently read", rows: Array(snapshot.recent.prefix(fit.recent)), isUnread: false)
            }
        }
    }

    /// Running tasks, assistant-managed tasks, background ones, the unread
    /// titles without room for a full row, and the tasks read last in a column
    /// a medium widget wide, then the unread rows beside it while the card is
    /// wide enough. Sections later in the column give way first.
    @ViewBuilder
    private func columnContent(_ snapshot: UnreadWidgetSnapshot, height: CGFloat, showsUnread: Bool) -> some View {
        let unreadCount = showsUnread
            ? min(snapshot.tasks.count, CardMetrics.rows(fitting: height, rowHeight: CardMetrics.unreadRowHeight))
            : 0
        let more = Array(snapshot.tasks.dropFirst(unreadCount))
        let pinnedUsed: CGFloat = snapshot.pinnedAssistant != nil ? CardMetrics.pinnedRowHeight : 0
        let fit = CardMetrics.sections(
            [
                (snapshot.running.count, CardMetrics.runningRowHeight),
                (snapshot.assistantTasks.count, CardMetrics.runningRowHeight),
                (snapshot.background.count, CardMetrics.runningRowHeight),
                (more.count, CardMetrics.compactRowHeight),
                (snapshot.recent.count, CardMetrics.compactRowHeight),
            ],
            height: height,
            used: pinnedUsed)
        HStack(alignment: .top, spacing: CardMetrics.columnGap) {
            VStack(alignment: .leading, spacing: CardMetrics.sectionGap) {
                if let assistant = snapshot.pinnedAssistant {
                    self.pinnedAssistantRow(assistant, managedCount: snapshot.assistantTasks.count)
                }
                if snapshot.running.isEmpty,
                   snapshot.assistantTasks.isEmpty,
                   snapshot.background.isEmpty,
                   more.isEmpty,
                   snapshot.recent.isEmpty
                {
                    CaughtUpRow(isCaughtUp: snapshot.tasks.isEmpty)
                }
                if fit[0] > 0 {
                    self.runningSection(snapshot.running, rows: fit[0], isInBackground: false)
                }
                if fit[1] > 0 {
                    self.assistantTasksSection(
                        snapshot.assistantTasks,
                        rows: fit[1],
                        fallbackAssistant: snapshot.pinnedAssistant)
                }
                if fit[2] > 0 {
                    self.runningSection(snapshot.background, rows: fit[2], isInBackground: true)
                }
                if fit[3] > 0 {
                    self.compactSection("More unread", rows: Array(more.prefix(fit[3])), isUnread: true)
                }
                if fit[4] > 0 {
                    self.compactSection("Recently read", rows: Array(snapshot.recent.prefix(fit[4])), isUnread: false)
                }
            }
            .frame(width: CardMetrics.columnWidth, alignment: .topLeading)
            .frame(maxHeight: .infinity, alignment: .top)
            if showsUnread {
                self.unreadRows(Array(snapshot.tasks.prefix(unreadCount)))
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            }
        }
    }

    @ViewBuilder
    private func pinnedAssistantRow(
        _ assistant: UnreadWidgetSnapshot.PinnedItem,
        managedCount: Int) -> some View
    {
        PinnedAssistantRow(
            assistant: assistant,
            managedCount: managedCount,
            animates: self.state.isVisible)
        {
            self.open(assistant.platform, assistant.taskID)
        }
        .background(self.sessionContextAnchor(for: assistant))
        .transition(Self.rowTransition)
    }

    private func openAssistantTask(
        _ task: UnreadWidgetSnapshot.AssistantTaskItem,
        fallbackAssistant: UnreadWidgetSnapshot.PinnedItem?)
    {
        if let originTaskID = task.originTaskID, !originTaskID.isEmpty {
            self.open(task.platform, originTaskID)
        } else if let fallbackAssistant {
            self.open(fallbackAssistant.platform, fallbackAssistant.taskID)
        }
    }

    @ViewBuilder
    private func unreadRows(_ rows: [UnreadWidgetSnapshot.Item]) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            ForEach(Array(rows.enumerated()), id: \.element.id) { index, task in
                VStack(spacing: 0) {
                    if index > 0 {
                        Divider().padding(.leading, CardGrid.textInset)
                    }
                    UnreadCardRow(task: task, replyLines: 2, showsDetails: true) {
                        self.open(task.platform, task.taskID)
                    }
                    .background(self.sessionContextAnchor(for: task, isUnread: true))
                }
                .transition(Self.rowTransition)
            }
        }
    }

    @ViewBuilder
    private func compactSection(
        _ title: String,
        rows: [UnreadWidgetSnapshot.Item],
        isUnread: Bool) -> some View
    {
        VStack(alignment: .leading, spacing: 0) {
            SectionLabel(text: title)
            ForEach(rows) { task in
                CompactTaskRow(task: task, isUnread: isUnread) {
                    self.open(task.platform, task.taskID)
                }
                .background(self.sessionContextAnchor(for: task, isUnread: isUnread))
                .transition(Self.rowTransition)
            }
        }
    }

    @ViewBuilder
    private func runningSection(
        _ tasks: [UnreadWidgetSnapshot.RunningItem],
        rows: Int,
        isInBackground: Bool) -> some View
    {
        let title = isInBackground ? "Background" : "Running"
        VStack(alignment: .leading, spacing: 0) {
            SectionLabel(text: tasks.count > rows ? "\(title) · \(tasks.count)" : title)
            ForEach(tasks.prefix(rows)) { task in
                RunningCardRow(task: task, isInBackground: isInBackground, animates: self.state.isVisible) {
                    self.open(task.platform, task.taskID)
                }
                .background(self.sessionContextAnchor(for: task, isInBackground: isInBackground))
                .transition(Self.rowTransition)
            }
        }
    }

    @ViewBuilder
    private func assistantTasksSection(
        _ tasks: [UnreadWidgetSnapshot.AssistantTaskItem],
        rows: Int,
        fallbackAssistant: UnreadWidgetSnapshot.PinnedItem?) -> some View
    {
        let title = "Assistant tasks"
        VStack(alignment: .leading, spacing: 0) {
            SectionLabel(text: tasks.count > rows ? "\(title) · \(tasks.count)" : title)
            ForEach(tasks.prefix(rows)) { task in
                let rowItem = UnreadWidgetSnapshot.RunningItem(
                    platform: task.platform,
                    taskID: task.originTaskID ?? fallbackAssistant?.taskID ?? task.id,
                    title: task.name,
                    startedAt: task.startedAt,
                    activity: task.subtitle)
                RunningCardRow(task: rowItem, isInBackground: false, animates: self.state.isVisible) {
                    self.openAssistantTask(task, fallbackAssistant: fallbackAssistant)
                }
                .background(self.sessionContextAnchor(for: task, fallbackAssistant: fallbackAssistant))
                .transition(Self.rowTransition)
            }
        }
    }

    private func sessionContextAnchor(
        for task: UnreadWidgetSnapshot.Item,
        isUnread: Bool) -> some View
    {
        SessionContextMenuAnchor {
            DesktopSessionMenuBuilder.makeMenu(
                for: DesktopSessionMenuBuilder.presentation(
                    for: task,
                    isUnread: isUnread,
                    info: self.sessionInfo(task.platform, task.taskID)))
        }
    }

    private func sessionContextAnchor(
        for task: UnreadWidgetSnapshot.RunningItem,
        isInBackground: Bool) -> some View
    {
        SessionContextMenuAnchor {
            DesktopSessionMenuBuilder.makeMenu(
                for: DesktopSessionMenuBuilder.presentation(
                    for: task,
                    isInBackground: isInBackground,
                    info: self.sessionInfo(task.platform, task.taskID)))
        }
    }

    private func sessionContextAnchor(
        for assistant: UnreadWidgetSnapshot.PinnedItem) -> some View
    {
        SessionContextMenuAnchor {
            DesktopSessionMenuBuilder.makeMenu(
                for: DesktopSessionMenuBuilder.presentation(
                    for: assistant,
                    info: self.sessionInfo(assistant.platform, assistant.taskID)))
        }
    }

    private func sessionContextAnchor(
        for task: UnreadWidgetSnapshot.AssistantTaskItem,
        fallbackAssistant: UnreadWidgetSnapshot.PinnedItem?) -> some View
    {
        let sessionID = task.originTaskID ?? fallbackAssistant?.taskID ?? task.id
        return SessionContextMenuAnchor {
            DesktopSessionMenuBuilder.makeMenu(
                for: DesktopSessionMenuBuilder.presentation(
                    for: task,
                    info: self.sessionInfo(task.platform, sessionID)),
                logPath: task.logPath)
        }
    }
}

/// Fixed row heights, so each widget size shows only whole rows.
private enum CardMetrics {
    static let headerHeight: CGFloat = 26
    static let headerSpacing: CGFloat = 8
    static let pinnedRowHeight: CGFloat = 32
    /// A title, two reply lines, the prompt and project line, and a divider.
    static let unreadRowHeight: CGFloat = 86
    /// A title and what the task is doing.
    static let runningRowHeight: CGFloat = 40
    static let compactRowHeight: CGFloat = 28
    static let sectionLabelHeight: CGFloat = 18
    static let sectionGap: CGFloat = 10
    static let caughtUpHeight: CGFloat = 28
    /// A medium widget's width inside the card's padding, so the column keeps
    /// its width when the card widens beside it.
    static let columnWidth: CGFloat = 316
    static let columnGap: CGFloat = 28

    static func rows(fitting height: CGFloat, rowHeight: CGFloat) -> Int {
        guard height > 0, rowHeight > 0 else { return 0 }
        let raw = floor((height + 0.001) / rowHeight)
        return raw >= CGFloat(Int.max) ? Int.max : Int(raw)
    }

    static func sectionHeight(rows: Int, rowHeight: CGFloat) -> CGFloat {
        self.sectionLabelHeight + CGFloat(rows) * rowHeight
    }

    /// The content height the two-column layout uses within `maxHeight`.
    static func columnHeight(for snapshot: UnreadWidgetSnapshot, maxHeight: CGFloat) -> CGFloat {
        let unreadRows = min(
            snapshot.tasks.count,
            self.rows(fitting: maxHeight, rowHeight: self.unreadRowHeight))
        let moreCount = snapshot.tasks.count - unreadRows
        let pinnedSpace: CGFloat = snapshot.pinnedAssistant != nil ? self.pinnedRowHeight : 0
        let leftSections: [(count: Int, rowHeight: CGFloat)] = [
            (snapshot.running.count, self.runningRowHeight),
            (snapshot.assistantTasks.count, self.runningRowHeight),
            (snapshot.background.count, self.runningRowHeight),
            (moreCount, self.compactRowHeight),
            (snapshot.recent.count, self.compactRowHeight),
        ]
        let fit = self.sections(leftSections, height: maxHeight, used: pinnedSpace)
        let parts = zip(fit, leftSections).compactMap { rows, section in
            rows > 0 ? self.sectionHeight(rows: rows, rowHeight: section.rowHeight) : nil
        }
        let bodyHeight = parts.isEmpty
            ? self.caughtUpHeight
            : parts.reduce(0, +) + CGFloat(parts.count - 1) * self.sectionGap
        let leftHeight = pinnedSpace > 0
            ? pinnedSpace + self.sectionGap + bodyHeight
            : bodyHeight
        let rightHeight = CGFloat(unreadRows) * self.unreadRowHeight
        return max(leftHeight, rightHeight)
    }

    /// Splits the height between the pinned entry, unread rows, the running and
    /// background sections, and the tasks read last. Unread rows come first,
    /// while the pinned entry and up to two running rows always keep their place.
    static func fit(
        hasPinned: Bool,
        unread: Int,
        running: Int,
        assistantTasks: Int,
        background: Int,
        recent: Int,
        height: CGFloat) -> (unread: Int, running: Int, assistantTasks: Int, background: Int, recent: Int)
    {
        let pinnedSpace = hasPinned ? self.pinnedRowHeight : 0
        let reservedRunning = min(running, 2)
        let runningSpace = reservedRunning > 0
            ? self.sectionGap + self.sectionHeight(rows: reservedRunning, rowHeight: self.runningRowHeight)
            : 0
        let unreadBudget = height - pinnedSpace - (hasPinned ? self.sectionGap : 0) - runningSpace
        let unreadRows = min(unread, self.rows(fitting: unreadBudget, rowHeight: self.unreadRowHeight))
        var used = pinnedSpace
        if unread == 0, recent == 0, running == 0, assistantTasks == 0, background == 0 {
            used += (used > 0 ? self.sectionGap : 0) + self.caughtUpHeight
        } else if unreadRows > 0 {
            used += (used > 0 ? self.sectionGap : 0) + CGFloat(unreadRows) * self.unreadRowHeight
        }
        let sections = self.sections(
            [
                (running, self.runningRowHeight),
                (assistantTasks, self.runningRowHeight),
                (background, self.runningRowHeight),
                (recent, self.compactRowHeight),
            ],
            height: height,
            used: used)
        return (unreadRows, sections[0], sections[1], sections[2], sections[3])
    }

    /// How many rows of each titled section fit below `used`, in order.
    static func sections(
        _ sections: [(count: Int, rowHeight: CGFloat)],
        height: CGFloat,
        used: CGFloat = 0) -> [Int]
    {
        var used = used
        return sections.map { section in
            guard section.count > 0 else { return 0 }
            let gap = used > 0 ? self.sectionGap : 0
            let rows = min(
                section.count,
                self.rows(fitting: height - used - gap - self.sectionLabelHeight, rowHeight: section.rowHeight))
            if rows > 0 {
                used += gap + self.sectionHeight(rows: rows, rowHeight: section.rowHeight)
            }
            return rows
        }
    }
}

private struct SectionLabel: View {
    let text: String

    var body: some View {
        Text(self.text)
            .font(CardFont.sans(11, .semibold))
            .foregroundStyle(.secondary)
            .padding(.leading, CardGrid.textInset)
            .frame(height: CardMetrics.sectionLabelHeight, alignment: .leading)
    }
}

private struct CaughtUpRow: View {
    /// False when tasks are unread but none runs.
    var isCaughtUp = true

    var body: some View {
        HStack(spacing: CardGrid.spacing) {
            Image(systemName: self.isCaughtUp ? "checkmark.circle" : "pause.circle")
                .frame(width: CardGrid.iconColumn)
            Text(self.isCaughtUp ? "All caught up" : "Nothing running")
        }
        .font(CardFont.sans(12, .medium))
        .foregroundStyle(.secondary)
        .frame(height: CardMetrics.caughtUpHeight)
    }
}

/// The first running task's title with a spinning ring, and how many more run.
private struct RunningSummaryRow: View {
    let running: [UnreadWidgetSnapshot.RunningItem]
    let isInBackground: Bool
    let animates: Bool
    let action: () -> Void

    var body: some View {
        if let first = self.running.first {
            Button(action: self.action) {
                HStack(spacing: 6) {
                    ZStack {
                        SpinningRing(
                            tint: CardAccent.ringTint(for: first.platform, isInBackground: self.isInBackground),
                            animates: self.animates && !first.isInterrupted)
                            .frame(width: 18, height: 18)
                        CardPlatformIcon(platform: first.platform, size: 12)
                    }
                    Text(self.isInBackground ? "Background · \(first.title)" : first.title)
                        .font(CardFont.sans(11))
                        .lineLimit(1)
                    if self.running.count > 1 {
                        Text("+\(self.running.count - 1)")
                            .font(CardFont.sans(11, .medium))
                            .foregroundStyle(.secondary)
                    }
                    Spacer(minLength: 0)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
        }
    }
}

/// Fixed pinned entry for the active AGY assistant session. Keeps a constant
/// single-line height whether idle or running so background review turns never
/// shift the rows below it.
private struct PinnedAssistantRow: View {
    let assistant: UnreadWidgetSnapshot.PinnedItem
    let managedCount: Int
    let animates: Bool
    let action: () -> Void
    @State private var isHovered = false

    var body: some View {
        Button(action: self.action) {
            HStack(spacing: CardGrid.spacing) {
                ZStack {
                    if self.assistant.isRunning {
                        SpinningRing(
                            tint: CardAccent.ringTint(
                                for: self.assistant.platform,
                                isInBackground: self.assistant.isInBackground),
                            animates: self.animates)
                            .frame(width: 20, height: 20)
                    }
                    CardPlatformIcon(platform: self.assistant.platform, size: 13)
                }
                .frame(width: CardGrid.iconColumn)
                HStack(spacing: 5) {
                    if !self.assistant.isRunning, self.assistant.unreadNotice != nil {
                        Circle()
                            .fill(CardAccent.tint(for: self.assistant.platform))
                            .frame(width: 6.5, height: 6.5)
                    }
                    Text(self.assistant.title)
                        .font(CardFont.sans(12, .semibold))
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                        .layoutPriority(1)
                    if self.assistant.isRunning, let activity = self.assistant.activity {
                        Text("· \(activity)")
                            .font(CardFont.sans(11))
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    } else if let notice = self.assistant.unreadNotice {
                        Text("· \(notice)")
                            .font(CardFont.sans(11, .medium))
                            .foregroundStyle(.primary.opacity(0.88))
                            .lineLimit(1)
                    } else if self.managedCount > 0 {
                        Text("· \(self.managedCount) managed")
                            .font(CardFont.sans(11))
                            .monospacedDigit()
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    } else if let patrolLabel = self.assistant.lastPatrolLabel {
                        Text("· \(patrolLabel)")
                            .font(CardFont.sans(11))
                            .monospacedDigit()
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                }
                Spacer(minLength: 4)
                if self.assistant.isRunning, let startedAt = self.assistant.startedAt {
                    ElapsedMinutesText(since: startedAt)
                        .foregroundStyle(.secondary)
                }
                Image(systemName: "pin.fill")
                    .font(.system(size: 9.5, weight: .semibold))
                    .rotationEffect(.degrees(35))
                    .foregroundStyle(CardAccent.tint(for: self.assistant.platform).opacity(0.8))
            }
            .frame(height: CardMetrics.pinnedRowHeight)
            .padding(.horizontal, CardGrid.highlightOutset)
            .background {
                let shape = RoundedRectangle(cornerRadius: 10, style: .continuous)
                let hasNotice = !self.assistant.isRunning && self.assistant.unreadNotice != nil
                let tint = CardAccent.tint(for: self.assistant.platform)
                ZStack {
                    shape.fill(hasNotice
                        ? tint.opacity(self.isHovered ? 0.14 : 0.08)
                        : Color.primary.opacity(self.isHovered ? 0.08 : 0.04))
                    shape.strokeBorder(hasNotice ? tint.opacity(0.28) : Color.primary.opacity(0.06), lineWidth: 0.5)
                }
            }
            .padding(.horizontal, -CardGrid.highlightOutset)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help("Open pinned \(self.assistant.title)")
        .onHover { self.isHovered = $0 }
        .animation(.easeOut(duration: 0.15), value: self.isHovered)
    }
}

/// Compact pinned assistant pill shown in the header of small/medium cards when
/// there is no room for the full pinned row.
private struct PinnedAssistantChip: View {
    let assistant: UnreadWidgetSnapshot.PinnedItem
    let managedCount: Int
    let showsTitle: Bool
    let animates: Bool
    let action: () -> Void
    @State private var isHovered = false

    var body: some View {
        Button(action: self.action) {
            HStack(spacing: 4) {
                ZStack {
                    if self.assistant.isRunning {
                        SpinningRing(
                            tint: CardAccent.ringTint(
                                for: self.assistant.platform,
                                isInBackground: self.assistant.isInBackground),
                            animates: self.animates)
                            .frame(width: 15, height: 15)
                    }
                    CardPlatformIcon(platform: self.assistant.platform, size: 11)
                }
                if !self.assistant.isRunning, self.assistant.unreadNotice != nil {
                    Circle()
                        .fill(CardAccent.tint(for: self.assistant.platform))
                        .frame(width: 5.5, height: 5.5)
                }
                if self.showsTitle {
                    Text(self.assistant.title)
                        .font(CardFont.sans(11, .semibold))
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                }
                if self.managedCount > 0 {
                    Text(self.showsTitle ? "· \(self.managedCount)" : "\(self.managedCount)")
                        .font(CardFont.sans(10.5, .medium))
                        .monospacedDigit()
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                Image(systemName: "pin.fill")
                    .font(.system(size: 8.5, weight: .semibold))
                    .rotationEffect(.degrees(35))
                    .foregroundStyle(CardAccent.tint(for: self.assistant.platform).opacity(0.85))
            }
            .padding(.horizontal, 7)
            .frame(height: 22)
            .background {
                Capsule(style: .continuous)
                    .fill(Color.primary.opacity(self.isHovered ? 0.09 : 0.045))
                    .overlay {
                        Capsule(style: .continuous)
                            .strokeBorder(Color.primary.opacity(0.07), lineWidth: 0.5)
                    }
            }
            .fixedSize()
            .contentShape(Capsule(style: .continuous))
        }
        .buttonStyle(.plain)
        .help("Open pinned \(self.assistant.title)")
        .onHover { self.isHovered = $0 }
        .animation(.easeOut(duration: 0.15), value: self.isHovered)
    }
}

/// An unread task beyond the full rows, or a task read last: its icon, title,
/// and when the reply came.
private struct CompactTaskRow: View {
    let task: UnreadWidgetSnapshot.Item
    let isUnread: Bool
    let action: () -> Void
    @State private var isHovered = false

    var body: some View {
        Button(action: self.action) {
            HStack(spacing: CardGrid.spacing) {
                Group {
                    if self.isUnread {
                        UnreadPlatformIcon(platform: self.task.platform, size: 12)
                    } else {
                        CardPlatformIcon(platform: self.task.platform, size: 12)
                    }
                }
                .frame(width: CardGrid.iconColumn)
                Text(self.task.title)
                    .font(CardFont.sans(12))
                    .foregroundStyle(self.isUnread ? .primary : .secondary)
                    .lineLimit(1)
                Spacer(minLength: 4)
                CardTimeText(date: self.task.updatedAt)
            }
            .frame(height: CardMetrics.compactRowHeight)
            .modifier(RowHighlight(isHovered: self.isHovered))
        }
        .buttonStyle(.plain)
        .onHover { self.isHovered = $0 }
        .animation(.easeOut(duration: 0.15), value: self.isHovered)
    }
}

/// A platform icon with the red unread dot.
private struct UnreadPlatformIcon: View {
    let platform: String
    let size: CGFloat

    var body: some View {
        CardPlatformIcon(platform: self.platform, size: self.size)
            .overlay(alignment: .topTrailing) {
                Circle()
                    .fill(CardAccent.unread)
                    .frame(width: self.size * 0.5, height: self.size * 0.5)
                    .offset(x: self.size * 0.2, y: -self.size * 0.2)
            }
    }
}

/// Drags the card's bottom-right corner to resize it.
private struct ResizeGrip: View {
    let resize: (DesktopCardView.DragPhase) -> Void

    var body: some View {
        Canvas { context, size in
            for offset in [4.0, 8.0, 12.0] {
                var line = Path()
                line.move(to: CGPoint(x: size.width - offset, y: size.height - 2))
                line.addLine(to: CGPoint(x: size.width - 2, y: size.height - offset))
                context.stroke(line, with: .color(.secondary), style: StrokeStyle(lineWidth: 1.2, lineCap: .round))
            }
        }
        .frame(width: 18, height: 18)
        .padding(5)
        .contentShape(Rectangle())
        .highPriorityGesture(
            DragGesture(minimumDistance: 1, coordinateSpace: .global)
                .onChanged { _ in self.resize(.changed) }
                .onEnded { _ in self.resize(.ended) })
        .help("Drag to resize")
    }
}

/// Every row puts its badge, icon, or ring in one column and starts its text
/// at the same edge after it.
private enum CardGrid {
    static let iconColumn: CGFloat = 26
    static let spacing: CGFloat = 9
    static var textInset: CGFloat {
        self.iconColumn + self.spacing
    }

    /// Room a hover highlight extends past the rows without moving them.
    static let highlightOutset: CGFloat = 6
}

/// A highlight behind a hovered row that reaches past the row's edges, so the
/// row's contents stay on the card's grid.
private struct RowHighlight: ViewModifier {
    let isHovered: Bool

    func body(content: Content) -> some View {
        content
            .padding(.horizontal, CardGrid.highlightOutset)
            .background(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(Color.primary.opacity(self.isHovered ? 0.06 : 0)))
            .padding(.horizontal, -CardGrid.highlightOutset)
            .contentShape(Rectangle())
    }
}

/// The unread count, then what each agent used today. The usage drops its
/// last figures first when the card is too narrow.
private struct CardHeader<AssistantMenu: View>: View {
    let snapshot: UnreadWidgetSnapshot
    let pinnedChip: UnreadWidgetSnapshot.PinnedItem?
    let animates: Bool
    let open: (String, String) -> Void
    let openNewSession: (TokenPlatform) -> Void
    let assistantContextMenu: (UnreadWidgetSnapshot.PinnedItem) -> AssistantMenu

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: CardGrid.spacing) {
            BreathingBadge(count: self.snapshot.unreadCount, animates: self.animates)
            Text("Unread")
                .font(CardFont.sans(13, .semibold))
                .foregroundStyle(self.snapshot.unreadCount > 0 ? .primary : .secondary)
                .fixedSize()
            if let assistant = self.pinnedChip {
                PinnedAssistantChip(
                    assistant: assistant,
                    managedCount: self.snapshot.assistantTasks.count,
                    showsTitle: true,
                    animates: self.animates)
                {
                    self.open(assistant.platform, assistant.taskID)
                }
                .alignmentGuide(.firstTextBaseline) { $0[.bottom] - 5 }
                .background(self.assistantContextMenu(assistant))
            }
            Spacer(minLength: 8)
            ViewThatFits(in: .horizontal) {
                self.usage(figures: 3)
                self.usage(figures: 2)
                self.usage(figures: 1)
                self.usage(figures: 1, spacing: 6)
                self.usage(figures: 0, spacing: 6)
            }
        }
        .frame(height: CardMetrics.headerHeight)
    }

    /// Every piece of text shares one size and baseline; each icon sits on
    /// the same line, centered on the digits.
    private func usage(figures: Int, spacing: CGFloat = 10) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: spacing) {
            ForEach(self.snapshot.platforms) { platform in
                let provider = TokenPlatform(rawValue: platform.id)
                let canOpenNewSession = SessionLauncher.newSessionURL(for: provider) != nil
                let visibleFigures = (platform.today?.figures ?? []).prefix(figures)
                if canOpenNewSession || !visibleFigures.isEmpty {
                    let label = HStack(alignment: .firstTextBaseline, spacing: 3) {
                        CardPlatformIcon(platform: platform.id, size: 12)
                            .alignmentGuide(.firstTextBaseline) { $0[.bottom] - 1.7 }
                            .padding(.trailing, 2)
                        ForEach(Array(visibleFigures.enumerated()), id: \.offset) { index, figure in
                            if index > 0 {
                                Text("·").foregroundStyle(.tertiary)
                            }
                            Text(figure)
                        }
                    }
                    let usageHelp = platform.today.map { "\(platform.name) today: \($0.summary)" }
                    if canOpenNewSession {
                        let title = "New \(platform.name) session"
                        Button {
                            self.openNewSession(provider)
                        } label: {
                            label
                                .frame(height: CardMetrics.headerHeight)
                                .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel(title)
                        .help(usageHelp.map { "\(title)\n\($0)" } ?? title)
                    } else {
                        label.help(usageHelp ?? "")
                    }
                }
            }
        }
        .foregroundStyle(.secondary)
        .font(CardFont.sans(12))
        .monospacedDigit()
        .lineLimit(1)
        .fixedSize()
    }
}

extension UnreadWidgetSnapshot.Usage {
    /// Cost, the weekly quota used today, and generation speed, with whole
    /// dollars from $10 on. Token totals stay in the tooltip.
    var figures: [String] {
        var figures: [String] = []
        if self.costUsd > 0 {
            figures.append(self.costUsd < 10 ? self.costUsd.usdText : Self.wholeDollarText(self.costUsd))
        }
        if let quota = self.weeklyQuotaUsedToday {
            figures.append("+\(Self.percentText(quota))")
        }
        if let speed = self.tokensPerSecond {
            figures.append("\(Int(speed.rounded())) tps")
        }
        return figures
    }

    var summary: String {
        var parts = ["\(self.tokens.formatted()) tokens"]
        if self.costUsd > 0 {
            parts.append(self.costUsd.usdText)
        }
        if let quota = self.weeklyQuotaUsedToday {
            parts.append("\(Self.percentText(quota)) of the weekly quota")
        }
        if let speed = self.tokensPerSecond {
            parts.append("\(Int(speed.rounded())) tokens/s")
        }
        return parts.joined(separator: " · ")
    }

    private static func wholeDollarText(_ amount: Double) -> String {
        amount >= 1_000
            ? String(format: "$%.1fK", locale: Locale(identifier: "en_US_POSIX"), amount / 1_000)
            : String(format: "$%.0f", locale: Locale(identifier: "en_US_POSIX"), amount)
    }

    private static func percentText(_ points: Double) -> String {
        String(
            format: points < 10 ? "%.1f%%" : "%.0f%%",
            locale: Locale(identifier: "en_US_POSIX"),
            max(0, points))
    }
}

/// The title and when the reply came, then the reply itself, then what the
/// user asked with the project and how long the turn ran.
private struct UnreadCardRow: View {
    let task: UnreadWidgetSnapshot.Item
    let replyLines: Int
    let showsDetails: Bool
    let action: () -> Void
    @State private var isHovered = false

    var body: some View {
        Button(action: self.action) {
            HStack(alignment: .top, spacing: CardGrid.spacing) {
                UnreadPlatformIcon(platform: self.task.platform, size: 14)
                    .padding(.top, 2)
                    .frame(width: CardGrid.iconColumn)
                VStack(alignment: .leading, spacing: 3) {
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        Text(self.task.title)
                            .font(CardFont.sans(13, .semibold))
                            .lineLimit(1)
                        Spacer(minLength: 6)
                        CardTimeText(date: self.task.updatedAt)
                    }
                    if let reply = self.task.askQuestion.map({ "Ask · \($0)" })
                        ?? self.task.reply
                    {
                        Text(reply)
                            .font(CardFont.sans(12))
                            .foregroundStyle(.primary)
                            .lineLimit(self.replyLines)
                    }
                    if self.showsDetails {
                        self.details
                    }
                }
            }
            .padding(.vertical, 8)
            .modifier(RowHighlight(isHovered: self.isHovered))
        }
        .buttonStyle(.plain)
        .onHover { self.isHovered = $0 }
        .animation(.easeOut(duration: 0.15), value: self.isHovered)
    }

    @ViewBuilder
    private var details: some View {
        let duration = self.task.turnDuration.flatMap { $0 >= 1 ? UnreadTaskFormat.duration($0) : nil }
        if self.task.distinctPrompt != nil || self.task.workspaceName != nil || duration != nil {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                if let prompt = self.task.distinctPrompt {
                    Label(prompt, systemImage: "person.fill")
                        .labelStyle(CompactLabelStyle())
                        .lineLimit(1)
                }
                Spacer(minLength: 0)
                if let workspace = self.task.workspaceName {
                    Text(workspace)
                        .lineLimit(1)
                        .frame(maxWidth: 96, alignment: .trailing)
                        .fixedSize(horizontal: self.task.distinctPrompt == nil, vertical: false)
                }
                if let duration {
                    Label(duration, systemImage: "timer")
                        .labelStyle(CompactLabelStyle())
                        .fixedSize()
                }
            }
            .font(CardFont.sans(10.5))
            .monospacedDigit()
            .foregroundStyle(.secondary)
        }
    }
}

private struct RunningCardRow: View {
    let task: UnreadWidgetSnapshot.RunningItem
    let isInBackground: Bool
    let animates: Bool
    let action: () -> Void
    @State private var isHovered = false

    var body: some View {
        Button(action: self.action) {
            HStack(spacing: CardGrid.spacing) {
                ZStack {
                    if self.task.isInterrupted {
                        Image(systemName: "exclamationmark.circle")
                            .foregroundStyle(.secondary)
                            .frame(width: 20, height: 20)
                    } else {
                        SpinningRing(
                            tint: CardAccent.ringTint(for: self.task.platform, isInBackground: self.isInBackground),
                            animates: self.animates)
                            .frame(width: 20, height: 20)
                    }
                    CardPlatformIcon(platform: self.task.platform, size: 14)
                }
                .frame(width: CardGrid.iconColumn)
                VStack(alignment: .leading, spacing: 1) {
                    HStack(spacing: 4) {
                        Text(self.task.title)
                            .font(CardFont.sans(12))
                            .lineLimit(1)
                        Spacer(minLength: 4)
                        if let startedAt = self.task.startedAt {
                            ElapsedMinutesText(since: startedAt)
                                .foregroundStyle(.secondary)
                        }
                    }
                    if let activity = self.task.activity {
                        Text(activity)
                            .font(CardFont.sans(10.5))
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                }
            }
            .frame(height: CardMetrics.runningRowHeight)
            .modifier(RowHighlight(isHovered: self.isHovered))
        }
        .buttonStyle(.plain)
        .onHover { self.isHovered = $0 }
        .animation(.easeOut(duration: 0.15), value: self.isHovered)
    }
}

/// Elapsed time in whole minutes, such as `now`, `12m`, or `1h 5m`. Redrawing
/// the card once a minute instead of every second keeps it nearly idle.
private struct ElapsedMinutesText: View {
    let since: Date

    var body: some View {
        TimelineView(.everyMinute) { context in
            // The schedule's date is the start of the minute, which can trail now.
            let minutes = max(0, Int(max(context.date, Date()).timeIntervalSince(self.since) / 60))
            Text(minutes == 0 ? "now" : UnreadTaskFormat.duration(TimeInterval(minutes * 60)))
                .font(CardFont.sans(11))
                .monospacedDigit()
                .lineLimit(1)
        }
    }
}

/// When the reply arrived: `now`, `5m ago`, `3h ago`, or a date before that.
private struct CardTimeText: View {
    let date: Date?

    var body: some View {
        if let date {
            TimelineView(.everyMinute) { context in
                let minutes = Int(max(context.date, Date()).timeIntervalSince(date) / 60)
                Group {
                    if minutes < 1 {
                        Text("now")
                    } else if minutes < 60 {
                        Text("\(minutes)m ago")
                    } else if minutes < 24 * 60 {
                        Text("\(minutes / 60)h ago")
                    } else {
                        Text(date, format: .dateTime.month(.abbreviated).day())
                    }
                }
                .font(CardFont.sans(11))
                .monospacedDigit()
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .fixedSize()
            }
        }
    }
}

// MARK: Animation

/// Core Animation runs these loops in the window server, so an always-on card
/// costs TokenBar no redraws. Each loop stops while the card is hidden.
private struct BreathingBadge: View {
    let count: Int
    let animates: Bool

    var body: some View {
        let isUnread = self.count > 0
        Text(self.count > 99 ? "99+" : "\(self.count)")
            .font(CardFont.sans(14, .bold))
            .monospacedDigit()
            .contentTransition(.numericText(value: Double(self.count)))
            .minimumScaleFactor(0.6)
            .lineLimit(1)
            .foregroundStyle(isUnread ? AnyShapeStyle(.white) : AnyShapeStyle(.secondary))
            .frame(width: 26, height: 26)
            .background {
                if isUnread {
                    ZStack {
                        PulseRings(color: NSColor(CardAccent.unread), animates: self.animates)
                            .frame(width: 26, height: 26)
                        Circle().fill(CardAccent.unread)
                    }
                }
            }
    }
}

/// A faint ring that slowly expands out of the badge and fades away.
private struct PulseRings: NSViewRepresentable {
    let color: NSColor
    let animates: Bool

    func makeNSView(context: Context) -> PulseRingsView {
        PulseRingsView()
    }

    func updateNSView(_ view: PulseRingsView, context: Context) {
        view.color = self.color
        view.animates = self.animates
    }
}

private final class PulseRingsView: NSView {
    private static let period: CFTimeInterval = 3.2
    private let rings = [CAShapeLayer()]

    var color = NSColor.systemRed {
        didSet { self.needsLayout = true }
    }

    var animates = false {
        didSet {
            guard self.animates != oldValue else { return }
            self.needsLayout = true
        }
    }

    override init(frame: NSRect) {
        super.init(frame: frame)
        self.wantsLayer = true
        self.layer?.masksToBounds = false
        for ring in self.rings {
            ring.fillColor = nil
            ring.lineWidth = 1.5
            ring.opacity = 0
            self.layer?.addSublayer(ring)
        }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override func layout() {
        super.layout()
        for (index, ring) in self.rings.enumerated() {
            ring.frame = self.bounds
            ring.path = CGPath(ellipseIn: self.bounds, transform: nil)
            ring.strokeColor = self.color.cgColor
            guard self.animates else {
                ring.removeAllAnimations()
                continue
            }
            guard ring.animation(forKey: "pulse") == nil else { continue }
            let scale = CABasicAnimation(keyPath: "transform.scale")
            scale.fromValue = 1
            scale.toValue = 1.45
            let fade = CABasicAnimation(keyPath: "opacity")
            fade.fromValue = 0.35
            fade.toValue = 0
            let pulse = CAAnimationGroup()
            pulse.animations = [scale, fade]
            pulse.duration = Self.period
            pulse.repeatCount = .infinity
            pulse.timingFunction = CAMediaTimingFunction(name: .easeOut)
            pulse.beginTime = CACurrentMediaTime() + Self.period / 2 * Double(index)
            ring.add(pulse, forKey: "pulse")
        }
    }
}

/// The card's soft drop shadow, plus a red border and glow that breathe while
/// anything is unread. The view is larger than the card by `inset` on every
/// side, so neither is clipped.
private struct BreathingGlow: NSViewRepresentable {
    let cornerRadius: CGFloat
    let inset: CGFloat
    let isActive: Bool
    let animates: Bool

    func makeNSView(context: Context) -> BreathingGlowView {
        BreathingGlowView()
    }

    func updateNSView(_ view: BreathingGlowView, context: Context) {
        view.cornerRadius = self.cornerRadius
        view.inset = self.inset
        view.isActive = self.isActive
        view.animates = self.animates
        view.needsLayout = true
    }
}

private final class BreathingGlowView: NSView {
    private static let period: CFTimeInterval = 3
    private let dropShadow = CAShapeLayer()
    private let dropShadowMask = CAShapeLayer()
    private let glow = CAShapeLayer()
    private let glowMask = CAShapeLayer()
    private let border = CAShapeLayer()

    var cornerRadius: CGFloat = 18
    var inset: CGFloat = 22
    var isActive = false
    var animates = false

    override init(frame: NSRect) {
        super.init(frame: frame)
        self.wantsLayer = true
        self.layer?.masksToBounds = false
        // Both shadows come from the card's shape and are masked to the outside
        // of the card, so they never tint its contents.
        self.dropShadow.shadowColor = NSColor.black.cgColor
        self.dropShadow.shadowOpacity = 0.18
        self.dropShadow.shadowRadius = 10
        self.dropShadow.shadowOffset = CGSize(width: 0, height: -4)
        self.glow.shadowOffset = .zero
        self.glow.shadowRadius = 8
        for mask in [self.dropShadowMask, self.glowMask] {
            mask.fillRule = .evenOdd
            mask.fillColor = NSColor.black.cgColor
        }
        self.dropShadow.mask = self.dropShadowMask
        self.glow.mask = self.glowMask
        self.border.fillColor = nil
        self.border.lineWidth = 1
        self.layer?.addSublayer(self.dropShadow)
        self.layer?.addSublayer(self.glow)
        self.layer?.addSublayer(self.border)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override func hitTest(_ point: NSPoint) -> NSView? {
        nil
    }

    override func layout() {
        super.layout()
        let card = self.bounds.insetBy(dx: self.inset, dy: self.inset)
        let path = CGPath(
            roundedRect: card,
            cornerWidth: self.cornerRadius,
            cornerHeight: self.cornerRadius,
            transform: nil)
        let red = NSColor(CardAccent.unread).cgColor
        let outside = CGMutablePath()
        outside.addRect(self.bounds)
        outside.addPath(path)
        for (layer, mask) in [(self.dropShadow, self.dropShadowMask), (self.glow, self.glowMask)] {
            layer.frame = self.bounds
            layer.shadowPath = path
            mask.frame = self.bounds
            mask.path = outside
        }
        self.glow.shadowColor = red
        self.border.frame = self.bounds
        self.border.path = CGPath(
            roundedRect: card.insetBy(dx: 0.75, dy: 0.75),
            cornerWidth: self.cornerRadius - 0.75,
            cornerHeight: self.cornerRadius - 0.75,
            transform: nil)
        // The card draws its own hairline while nothing is unread.
        self.border.strokeColor = self.isActive ? red : nil

        guard self.isActive else {
            self.glow.shadowOpacity = 0
            self.border.opacity = 1
            self.glow.removeAllAnimations()
            self.border.removeAllAnimations()
            return
        }
        self.glow.shadowOpacity = 0.15
        self.border.opacity = 0.35
        guard self.animates else {
            self.glow.removeAllAnimations()
            self.border.removeAllAnimations()
            return
        }
        if self.glow.animation(forKey: "breath") == nil {
            self.glow.add(Self.breath(keyPath: "shadowOpacity", from: 0.05, to: 0.25), forKey: "breath")
            self.border.add(Self.breath(keyPath: "opacity", from: 0.2, to: 0.5), forKey: "breath")
        }
    }

    private static func breath(keyPath: String, from: Float, to: Float) -> CABasicAnimation {
        let animation = CABasicAnimation(keyPath: keyPath)
        animation.fromValue = from
        animation.toValue = to
        animation.duration = self.period
        animation.autoreverses = true
        animation.repeatCount = .infinity
        animation.timingFunction = CAMediaTimingFunction(name: .easeInEaseOut)
        return animation
    }
}

/// A short, faint arc that slowly turns around a running task's icon, quieter
/// than the unread glow.
private struct SpinningRing: NSViewRepresentable {
    let tint: Color
    let animates: Bool

    func makeNSView(context: Context) -> SpinningRingView {
        SpinningRingView()
    }

    func updateNSView(_ view: SpinningRingView, context: Context) {
        view.tint = NSColor(self.tint)
        view.animates = self.animates
        view.needsLayout = true
    }
}

private final class SpinningRingView: NSView {
    private let arc = CAShapeLayer()

    var tint = NSColor.labelColor
    var animates = false

    override init(frame: NSRect) {
        super.init(frame: frame)
        self.wantsLayer = true
        self.arc.fillColor = nil
        self.arc.lineWidth = 1.5
        self.arc.lineCap = .round
        self.arc.strokeStart = 0
        self.arc.strokeEnd = 0.3
        self.arc.opacity = 0.55
        self.layer?.addSublayer(self.arc)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override func layout() {
        super.layout()
        self.arc.frame = self.bounds
        self.arc.path = CGPath(ellipseIn: self.bounds.insetBy(dx: 0.75, dy: 0.75), transform: nil)
        // Resolve dynamic colors for the card's light or dark appearance.
        self.effectiveAppearance.performAsCurrentDrawingAppearance {
            self.arc.strokeColor = self.tint.cgColor
        }
        guard self.animates else {
            self.arc.removeAllAnimations()
            return
        }
        guard self.arc.animation(forKey: "spin") == nil else { return }
        let spin = CABasicAnimation(keyPath: "transform.rotation.z")
        spin.fromValue = 0
        spin.toValue = -2 * Double.pi
        spin.duration = 3
        spin.repeatCount = .infinity
        self.arc.add(spin, forKey: "spin")
    }
}

// MARK: Pieces

/// Anthropic Sans from the app's resources, or the system font in a build
/// without it. The font is not open source, so the repository leaves it out
/// and a local copy is bundled at build time. The text cut of each weight
/// suits the card's small sizes.
@MainActor
enum CardFont {
    private static let isAvailable: Bool = {
        guard let file = PlatformStatusIcon.resourceBundle.url(forResource: "AnthropicSans", withExtension: "ttf") else {
            return false
        }
        CTFontManagerRegisterFontsForURL(file as CFURL, .process, nil)
        return NSFont(name: "AnthropicSansVariable-TextRegular", size: 12) != nil
    }()

    static func sans(_ size: CGFloat, _ weight: Font.Weight = .regular) -> Font {
        guard self.isAvailable else { return .system(size: size, weight: weight) }
        let style = switch weight {
        case .ultraLight, .thin, .light: "Light"
        case .medium: "Medium"
        case .semibold: "Semibold"
        case .bold: "Bold"
        case .heavy, .black: "Extrabold"
        default: "Regular"
        }
        return .custom("AnthropicSansVariable-Text\(style)", fixedSize: size)
    }
}

private struct CardPlatformIcon: View {
    let platform: String
    let size: CGFloat

    var body: some View {
        Group {
            if let image = PlatformStatusIcon.image(for: TokenPlatform(rawValue: self.platform)) {
                Image(nsImage: image)
                    .renderingMode(.template)
                    .resizable()
                    .aspectRatio(contentMode: .fit)
            } else {
                Image(systemName: "circle.fill")
                    .resizable()
            }
        }
        .frame(width: self.size, height: self.size)
        .foregroundStyle(CardAccent.tint(for: self.platform))
    }
}

private struct CompactLabelStyle: LabelStyle {
    func makeBody(configuration: Configuration) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 3) {
            configuration.icon
                .font(CardFont.sans(8, .semibold))
            configuration.title
        }
    }
}

private enum CardAccent {
    static let unread = Color(red: 1.0, green: 0.30, blue: 0.24)

    static func tint(for platform: String) -> Color {
        switch platform {
        case TokenPlatform.claude.rawValue:
            Color(red: 0.85, green: 0.47, blue: 0.34)
        case TokenPlatform.antigravity.rawValue:
            Color(red: 0.26, green: 0.52, blue: 0.96)
        default:
            .primary
        }
    }

    /// Work left in the background turns a muted ring.
    static func ringTint(for platform: String, isInBackground: Bool) -> Color {
        isInBackground ? Color(nsColor: .tertiaryLabelColor) : self.tint(for: platform)
    }
}
