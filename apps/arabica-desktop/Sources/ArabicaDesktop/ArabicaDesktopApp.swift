import SwiftUI

// MARK: - Design System Tokens & Palette (Theme Aware)

enum Palette {
    static var canvas: Color { ThemeManager.shared.currentColors.canvas }
    static var sidebar: Color { ThemeManager.shared.currentColors.sidebar }
    static var raised: Color { ThemeManager.shared.currentColors.raised }
    static var card: Color { ThemeManager.shared.currentColors.card }
    static var userBubble: Color { ThemeManager.shared.currentColors.userBubble }
    static var ink: Color { ThemeManager.shared.currentColors.ink }
    static var muted: Color { ThemeManager.shared.currentColors.muted }
    static var subtle: Color { ThemeManager.shared.currentColors.subtle }
    static var rule: Color { ThemeManager.shared.currentColors.rule }
    static var accent: Color { ThemeManager.shared.currentColors.accent }
    static var codeBg: Color { ThemeManager.shared.currentColors.codeBg }
    static var toolHeaderBg: Color { ThemeManager.shared.currentColors.toolHeaderBg }
    static var composerBg: Color { ThemeManager.shared.currentColors.composerBg }
    static var hoverBg: Color { ThemeManager.shared.currentColors.hoverBg }
    static var selectionBg: Color { ThemeManager.shared.currentColors.selectionBg }
}

@main
struct ArabicaDesktopApp: App {
    @NSApplicationDelegateAdaptor(NativeSettingsApplicationDelegate.self) private var applicationDelegate
    @StateObject private var windows: DesktopWindowRegistry
    @StateObject private var updater: AppUpdater
    @ObservedObject private var theme = ThemeManager.shared
    @FocusedObject private var model: DesktopModel?
    @FocusedBinding(\.projectSidebarVisible) private var sidebarVisible
    @FocusedValue(\.searchConversations) private var searchConversations
    @Environment(\.openWindow) private var openWindow
    @AppStorage("showEvaluationInspector") private var showEvaluation = false

    init() {
        let windows = DesktopWindowRegistry()
        _windows = StateObject(wrappedValue: windows)
        _updater = StateObject(wrappedValue: AppUpdater(windows: windows))
        _ = PermissionNotifications.shared
    }

    var body: some Scene {
        WindowGroup("Arabica", id: "conversation") {
            DesktopWindowView(windows: windows)
                .environmentObject(theme)
                .environmentObject(updater)
                .frame(minWidth: 540, minHeight: 480)
                .preferredColorScheme(theme.colorScheme)
        }
        .windowStyle(.titleBar)
        .windowToolbarStyle(.unified)
        .commands {
            CommandGroup(after: .appInfo) {
                Button("Check for Updates…") { updater.checkForUpdates() }
                    .disabled(!updater.canCheckForUpdates)
            }
            CommandGroup(replacing: .newItem) {
                Button("New Conversation") {
                    guard let model else { return }
                    Task { await model.newSession() }
                }
                .keyboardShortcut("n")
                .disabled(model?.isConnected != true || model?.isConnecting == true || model?.isCreatingSession == true)
                Button("New Window") { openWindow(id: "conversation") }
                    .keyboardShortcut("n", modifiers: [.command, .shift])
            }
            CommandGroup(replacing: .sidebar) {
                Button("Toggle Sidebar") {
                    sidebarVisible?.toggle()
                }
                .keyboardShortcut("s", modifiers: [.command, .option])
                .disabled(sidebarVisible == nil || model?.projectGroups.isEmpty != false)
                // Registered here rather than on the toolbar menu item, whose
                // shortcut only fires while that menu is open.
                Toggle("Show Blend Inspector", isOn: $showEvaluation)
                    .keyboardShortcut("i", modifiers: [.command, .option])
            }
            CommandGroup(after: .textEditing) {
                Button("Filter Conversations") { searchConversations?() }
                    .keyboardShortcut("f", modifiers: [.command, .shift])
                    .disabled(searchConversations == nil || model?.projectGroups.isEmpty != false)
            }
            CommandMenu("Workspace") {
                Button("Open Workspace…") { model?.chooseWorkspace() }
                    .keyboardShortcut("o")
                    .disabled(model == nil)
                Button("Stop Run") { model?.cancel() }
                    .keyboardShortcut(".")
                    .disabled(model?.isRunning != true || model?.isStopping == true)
            }
        }
        Settings {
            DesktopSettingsWindowView(windows: windows)
                .environmentObject(applicationDelegate)
                .environmentObject(updater)
                .environmentObject(theme)
                .frame(minWidth: 900, idealWidth: 1080, minHeight: 680, idealHeight: 760)
                .preferredColorScheme(theme.colorScheme)
        }
        .windowToolbarStyle(.automatic)
    }
}

private struct ProjectSidebarVisibleKey: FocusedValueKey {
    typealias Value = Binding<Bool>
}

private struct SearchConversationsKey: FocusedValueKey {
    typealias Value = () -> Void
}

extension FocusedValues {
    fileprivate var searchConversations: (() -> Void)? {
        get { self[SearchConversationsKey.self] }
        set { self[SearchConversationsKey.self] = newValue }
    }

    fileprivate var projectSidebarVisible: Binding<Bool>? {
        get { self[ProjectSidebarVisibleKey.self] }
        set { self[ProjectSidebarVisibleKey.self] = newValue }
    }
}

struct WindowConfigurator: NSViewRepresentable {
    @ObservedObject var theme = ThemeManager.shared

    func makeNSView(context: Context) -> WindowConfiguratorView {
        let view = WindowConfiguratorView()
        view.updateWindowAppearance()
        return view
    }

    func updateNSView(_ nsView: WindowConfiguratorView, context: Context) {
        nsView.updateWindowAppearance()
    }
}

final class WindowConfiguratorView: NSView {
    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        updateWindowAppearance()
    }

    func updateWindowAppearance() {
        guard let window = self.window else { return }
        window.titleVisibility = .visible
        window.titlebarAppearsTransparent = false
        window.isMovableByWindowBackground = false

        let theme = ThemeManager.shared
        // In System mode the window inherits the macOS appearance so it keeps
        // tracking changes; pinning it here would freeze the first value.
        window.appearance =
            theme.mode == .system ? nil : NSAppearance(named: theme.isDark ? .darkAqua : .aqua)
    }
}

struct DesktopView: View {
    @EnvironmentObject var model: DesktopModel
    @Environment(\.desktopWindowID) private var windowID
    @ObservedObject private var theme = ThemeManager.shared
    @AppStorage("showEvaluationInspector") private var showEvaluation = false
    @State private var sidebarVisible = true
    @State private var windowWidth: CGFloat = 900
    @State private var preferredSidebarWidth = SidebarLayout.defaultWidth
    @StateObject private var sidebarState = SidebarState()

    var body: some View {
        GeometryReader { geometry in
            HStack(spacing: 0) {
                if sidebarVisible && !model.projectGroups.isEmpty && SidebarLayout.canShowSidebar(availableWidth: geometry.size.width) {
                    ProjectsSidebarView(model: model, state: sidebarState)
                        .frame(
                            width: SidebarLayout.resolvedWidth(
                                preferredSidebarWidth, availableWidth: geometry.size.width)
                        )
                        .frame(maxHeight: .infinity)
                        .transition(.move(edge: .leading))

                    SidebarResizeHandle(preferredWidth: $preferredSidebarWidth, availableWidth: geometry.size.width)
                }

                conversation
                    .frame(maxWidth: .infinity)
            }
            .onChange(of: geometry.size.width, initial: true) { _, width in
                windowWidth = width
            }
        }
        .background(WindowConfigurator())
        .background(Palette.canvas)
        .focusedSceneValue(\.projectSidebarVisible, $sidebarVisible)
        .focusedSceneValue(\.searchConversations, presentConversationSearch)
        .toolbar {
            ToolbarItemGroup(placement: .navigation) {
                Button {
                    withAnimation(.easeInOut(duration: 0.18)) {
                        sidebarVisible.toggle()
                    }
                } label: {
                    Label("Toggle Sidebar", systemImage: "sidebar.left")
                }
                .disabled(model.projectGroups.isEmpty || !SidebarLayout.canShowSidebar(availableWidth: windowWidth))
                .help(
                    SidebarLayout.canShowSidebar(availableWidth: windowWidth)
                        ? "Toggle Sidebar (Cmd+Opt+S)" : "Widen the window to show the sidebar")

                Button(action: presentConversationSearch) {
                    Label("Filter Conversations", systemImage: "magnifyingglass")
                }
                .tint(sidebarState.hasSearchQuery ? .accentColor : nil)
                .accessibilityValue(sidebarState.hasSearchQuery ? "Filtering: \(sidebarState.searchText)" : "No filter")
                .disabled(model.projectGroups.isEmpty)
                .help("Filter Conversations (Cmd+Shift+F)")
                .popover(isPresented: $sidebarState.isSearchPresented, arrowEdge: .bottom) {
                    conversationSearch
                }

                workspaceChooser

                Image(
                    systemName: model.isConnecting
                        ? "arrow.triangle.2.circlepath"
                        : (model.isConnected ? "checkmark.circle.fill" : "exclamationmark.circle.fill")
                )
                .font(.system(size: 11))
                .foregroundStyle(model.isConnected ? Color.green : (model.errorText != nil ? Color.red : Color.orange))
                .symbolEffect(.pulse, isActive: model.isConnecting)
                .help(connectionStatus)
                .accessibilityLabel(connectionStatus)
            }
            ToolbarItemGroup(placement: .primaryAction) {
                buttonSection
            }
        }
        .sheet(item: Binding(get: { model.permission }, set: model.dismissPermission)) { prompt in
            PermissionView(prompt: prompt) { option in model.resolvePermission(option) }
                .frame(minWidth: 500)
        }
        .onChange(of: model.permission?.id) { _, _ in
            guard let prompt = model.permission,
                let sessionID = prompt.params["sessionId"] as? String
            else { return }
            PermissionNotifications.shared.post(
                sessionID: sessionID,
                windowID: windowID,
                title: prompt.title,
                detail: prompt.detail
            )
        }
        .inspector(isPresented: $showEvaluation) {
            EvaluationPanel(model: model.evaluation, isVisible: showEvaluation)
                .inspectorColumnWidth(min: 300, ideal: 350, max: 460)
        }
    }

    private var conversation: some View {
        VStack(spacing: 0) {
            if !model.plan.isEmpty {
                PlanProgressView(plan: model.plan)
            }

            if model.selectedSessionID == nil {
                emptyState
            } else {
                ConversationFeedView(model: model)
            }

            if let error = model.errorText {
                HStack(spacing: 6) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(.orange)
                        .accessibilityLabel("Error")
                    // Orange text fails contrast on light canvases; the icon
                    // carries the severity color instead.
                    ScrollView {
                        Text(error)
                            .font(AppFont.sans(13))
                            .foregroundStyle(Palette.ink)
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .frame(maxHeight: 88)
                    .fixedSize(horizontal: false, vertical: true)
                    Spacer(minLength: 8)
                    if !model.isConnected, let workspace = model.workspace {
                        Button("Reconnect") {
                            Task { await model.openWorkspace(workspace) }
                        }
                        .disabled(model.isConnecting)
                    } else if !model.isSessionReady, let sessionID = model.selectedSessionID {
                        Button("Retry") {
                            Task { await model.selectSession(sessionID) }
                        }
                        .disabled(model.isLoadingSession)
                    } else if model.canRetryLastPrompt {
                        Button("Retry") {
                            Task { await model.retryLastPrompt() }
                        }
                        .help("Send the last message again")
                    }
                    Button {
                        model.errorText = nil
                    } label: {
                        Label("Dismiss Error", systemImage: "xmark")
                            .labelStyle(.iconOnly)
                            .frame(width: 44, height: 44)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help("Dismiss error")
                }
                .help(error)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 24)
                .padding(.bottom, 6)
            }

            ComposerView(model: model)
        }
        .background(Palette.canvas)
    }

    private func presentConversationSearch() {
        sidebarVisible = true
        sidebarState.presentSearch()
    }

    private var conversationSearch: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("Filter Conversations")
                .font(.headline)
            ToolbarConversationSearchField(
                text: $sidebarState.searchText,
                onCommit: { sidebarState.focusConversationResults() },
                onEscape: { sidebarState.escapeSearch() }
            )
            .frame(height: 28)
            Text(
                "Filter by title, project name, path, or conversation ID. Press Return or Down Arrow to browse results."
            )
            .font(.caption)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
        }
        .padding(16)
        .frame(width: 320)
    }

    private var workspaceChooser: some View {
        Menu {
            if !model.projectGroups.isEmpty {
                Picker(
                    "Current Workspace",
                    selection: Binding(
                        get: { model.workspace?.standardizedFileURL.path ?? "" },
                        set: { model.activateProject($0) }
                    )
                ) {
                    ForEach(model.projectGroups) { project in
                        Text("\(project.name) — \(project.path)")
                            .tag(project.path)
                            .disabled(!model.selectProjectAvailability(project.path).isEnabled)
                            .help(model.selectProjectAvailability(project.path).explanation ?? project.path)
                    }
                }
                .pickerStyle(.inline)
                Divider()
            }
            Button("Open Other Workspace…", systemImage: "folder.badge.plus", action: model.chooseWorkspace)
            Button("Refresh Projects", systemImage: "arrow.clockwise") {
                Task { await model.refreshSessions() }
            }
            .disabled(!model.isConnected || model.isConnecting)
            .help(
                model.isConnected
                    ? "Refresh projects and conversation history." : "Connect to a workspace before refreshing.")
        } label: {
            Label {
                Text("Choose Workspace")
            } icon: {
                Image(
                    nsImage: NSImage(systemSymbolName: "folder", accessibilityDescription: "Choose Workspace")
                        ?? NSImage()
                )
                .accessibilityLabel("Choose Workspace")
            }
            .accessibilityLabel("Choose Workspace")
        }
        .accessibilityLabel("Choose Workspace")
        .accessibilityValue(model.workspace?.path ?? "No workspace selected")
        .help("Choose Workspace: \(model.workspace?.path ?? "None")")
    }

    private var connectionStatus: String {
        if model.isConnecting { return "Connecting to agent…" }
        if model.isConnected { return "Agent connected" }
        return model.errorText ?? "Agent disconnected. Open a workspace to reconnect."
    }

    private var buttonSection: some View {
        Group {
            if model.isRunning {
                Button(action: model.cancel) {
                    Label(model.isStopping ? "Stopping…" : "Stop Run", systemImage: "stop.fill")
                }
                .disabled(model.isStopping)
                .tint(.red)
                .help("Stop execution (Cmd+.)")
            }

            Button {
                Task { await model.newSession() }
            } label: {
                Label("New Conversation", systemImage: "square.and.pencil")
            }
            .disabled(!model.isConnected || model.isConnecting || model.isCreatingSession)
            .help("New Conversation (Cmd+N)")

            Button {
                showEvaluation.toggle()
            } label: {
                Label("Blend", systemImage: "slider.horizontal.2.square")
            }
            .tint(showEvaluation ? .accentColor : nil)
            .help("Toggle Blend Inspector (Cmd+Opt+I)")

            Menu {
                if let used = model.usage["used"] as? Int,
                    let size = model.usage["size"] as? Int,
                    size > 0
                {
                    let percent = min(100, Int((Double(used) / Double(size) * 100).rounded()))
                    Text("Context usage: \(used.formatted()) / \(size.formatted()) tokens (\(percent)%)")
                    Divider()
                }
                Toggle("Show Archived Conversations", isOn: Binding(
                    get: { sidebarState.showsArchived },
                    set: { sidebarState.showsArchived = $0; sidebarVisible = true }
                ))
                Divider()
                Toggle("Show Blend Inspector", isOn: $showEvaluation)
                Menu("Appearance") {
                    Picker("Appearance", selection: Binding(
                        get: { theme.mode },
                        set: { mode in withAnimation(.easeInOut(duration: 0.18)) { theme.mode = mode } }
                    )) {
                        ForEach(ThemeMode.allCases) { mode in
                            Label(mode.rawValue, systemImage: mode.icon).tag(mode)
                        }
                    }
                    .pickerStyle(.inline)
                    .labelsHidden()
                }
                Divider()
                SettingsLink {
                    Label("Settings…", systemImage: "gearshape")
                }
            } label: {
                Label {
                    Text("View Options")
                } icon: {
                    Image(
                        nsImage: NSImage(systemSymbolName: "ellipsis.circle", accessibilityDescription: "View Options")
                            ?? NSImage()
                    )
                    .accessibilityLabel("View Options")
                }
                .accessibilityLabel("View Options")
            }
            .accessibilityLabel("View Options")
            .help("View Options")
        }
    }

    private var emptyState: some View {
        ContentUnavailableView {
            if let image = ArabicaBrandAsset.image {
                Image(nsImage: image)
                    .resizable()
                    .renderingMode(.original)
                    .interpolation(.high)
                    .scaledToFit()
                    .frame(width: 48, height: 48)
                    .accessibilityLabel("Arabica")
            } else {
                Image(systemName: "bubble.left.and.bubble.right")
            }

            Text(
                model.isConnecting
                    ? "Connecting to workspace…"
                    : (model.workspace == nil ? "Open a workspace to begin" : "How can I help you today?")
            )
            .font(.title2.weight(.semibold))
        } description: {
            Text(
                model.workspace == nil
                    ? "Choose a project folder below. You can draft a message before opening it."
                    : "Ask a question, generate code, inspect files, or run tests."
            )
            .font(.subheadline)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .padding(.horizontal, 28)
    }
}

private struct ConversationScrollObserver: NSViewRepresentable {
    var onUserScroll: (Bool) -> Void

    func makeNSView(context: Context) -> ConversationScrollTrackingView {
        let view = ConversationScrollTrackingView()
        view.onUserScroll = onUserScroll
        return view
    }

    func updateNSView(_ nsView: ConversationScrollTrackingView, context: Context) {
        nsView.onUserScroll = onUserScroll
        nsView.observeScrollView()
    }
}

private final class ConversationScrollTrackingView: NSView {
    var onUserScroll: ((Bool) -> Void)?
    private weak var observedScrollView: NSScrollView?

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        observeScrollView()
    }

    override func viewDidMoveToSuperview() {
        super.viewDidMoveToSuperview()
        observeScrollView()
    }

    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    func observeScrollView() {
        let scrollView = window == nil ? nil : enclosingScrollView
        guard scrollView !== observedScrollView else { return }
        NotificationCenter.default.removeObserver(self)
        observedScrollView = scrollView
        guard let scrollView else { return }
        // AppKit sends this only for user-initiated scrolling. Content growth and
        // scrollTo must never change whether the reader wants to follow output.
        NotificationCenter.default.addObserver(
            self,
            selector: #selector(userScrolled(_:)),
            name: NSScrollView.didLiveScrollNotification,
            object: scrollView
        )
    }

    @objc private func userScrolled(_ notification: Notification) {
        guard let scrollView = observedScrollView,
            let document = scrollView.documentView
        else { return }
        let visible = scrollView.documentVisibleRect
        let distance =
            document.isFlipped
            ? document.bounds.maxY - visible.maxY
            : visible.minY - document.bounds.minY
        onUserScroll?(distance <= 2)
    }

    deinit {
        NotificationCenter.default.removeObserver(self)
    }
}

private struct ConversationFeedView: View {
    @ObservedObject var model: DesktopModel
    @State private var followsLatest = true
    @State private var messageQuery = ""
    private let endID = "conversation-end"

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView {
                VStack(spacing: 0) {
                    if model.isLoadingSession {
                        HStack(spacing: 8) {
                            ProgressView().controlSize(.small)
                            Text("Loading conversation…")
                                .font(AppFont.sans(12))
                                .foregroundStyle(Palette.muted)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.bottom, 16)
                    }
                    LazyVStack(alignment: .leading, spacing: 16) {
                        let feed = model.items.feed(matching: messageQuery)
                        if feed.isEmpty && !messageQuery.isEmpty && !model.isLoadingSession {
                            ContentUnavailableView.search(text: messageQuery)
                        }
                        ForEach(feed) { group in
                            // Only the newest group can still be streaming.
                            ChatGroupRow(
                                group: group, isRunning: messageQuery.isEmpty && model.isRunning && group.id == feed.last?.id,
                                onEdit: model.editAsNewMessage
                            )
                            .id(group.id)
                        }
                        // A streaming thought already says "Thinking…".
                        if model.isRunning, !(feed.last?.isThought ?? false) || model.isWaitingForPermission {
                            HStack(spacing: 8) {
                                ProgressView().controlSize(.small)
                                Text(model.isWaitingForPermission ? "Waiting for permission…" : "Working…")
                                    .foregroundStyle(Palette.muted)
                            }
                            .padding(.top, 4)
                        }
                    }
                    Color.clear
                        .frame(height: 1)
                        .id(endID)
                        .background(ConversationScrollObserver { followsLatest = $0 })
                }
                .frame(maxWidth: 772)
                .frame(maxWidth: .infinity)
                .padding(.horizontal, 24)
                .padding(.vertical, 20)
            }
            .searchable(text: $messageQuery, placement: .toolbar, prompt: "Filter messages")
            .overlay(alignment: .bottomTrailing) {
                if !followsLatest && messageQuery.isEmpty {
                    Button {
                        followsLatest = true
                        proxy.scrollTo(endID, anchor: .bottom)
                    } label: {
                        Label("Jump to Latest", systemImage: "arrow.down")
                    }
                    .buttonStyle(.bordered)
                    .background(Palette.canvas, in: Capsule())
                    .padding(16)
                }
            }
            .onAppear { proxy.scrollTo(endID, anchor: .bottom) }
            .onChange(of: model.selectedSessionID) { _, _ in
                messageQuery = ""
                followsLatest = true
                proxy.scrollTo(endID, anchor: .bottom)
            }
            .onChange(of: messageQuery) { _, query in
                if query.isEmpty { proxy.scrollTo(endID, anchor: .bottom) }
            }
            .onChange(of: [model.items.count, model.items.last?.text.count, model.items.last?.detail?.count]) { _, _ in
                if followsLatest && messageQuery.isEmpty { proxy.scrollTo(endID, anchor: .bottom) }
            }
        }
    }
}

/// Uses the system search field, including its standard clear button and search semantics.
private struct ToolbarConversationSearchField: NSViewRepresentable {
    @Binding var text: String
    let onCommit: () -> Void
    let onEscape: () -> Void

    func makeNSView(context: Context) -> ToolbarSearchField {
        let field = ToolbarSearchField()
        field.placeholderString = "Filter conversations"
        field.sendsSearchStringImmediately = true
        field.sendsWholeSearchString = false
        field.delegate = context.coordinator
        field.setAccessibilityLabel("Filter Conversations")
        field.toolTip = "Filter by conversation title, project name, path, or conversation ID"
        return field
    }

    func updateNSView(_ field: ToolbarSearchField, context: Context) {
        context.coordinator.parent = self
        if field.stringValue != text { field.stringValue = text }
    }

    func makeCoordinator() -> Coordinator { Coordinator(parent: self) }

    final class Coordinator: NSObject, NSSearchFieldDelegate {
        var parent: ToolbarConversationSearchField
        init(parent: ToolbarConversationSearchField) { self.parent = parent }

        func controlTextDidChange(_ notification: Notification) {
            guard let field = notification.object as? NSSearchField else { return }
            parent.text = field.stringValue
        }

        func control(_ control: NSControl, textView: NSTextView, doCommandBy commandSelector: Selector) -> Bool {
            switch commandSelector {
            case #selector(NSResponder.insertNewline(_:)), #selector(NSResponder.moveDown(_:)):
                parent.onCommit()
                return true
            case #selector(NSResponder.cancelOperation(_:)):
                parent.onEscape()
                return true
            default:
                return false
            }
        }
    }
}

private final class ToolbarSearchField: NSSearchField {
    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        guard let window else { return }
        DispatchQueue.main.async { [weak self, weak window] in
            guard let self, self.window === window else { return }
            window?.makeFirstResponder(self)
        }
    }
}

// MARK: - Projects Sidebar View

private struct ProjectsSidebarView: View {
    @ObservedObject var model: DesktopModel
    @ObservedObject var state: SidebarState
    @ObservedObject private var theme = ThemeManager.shared
    @State private var renamingSession: DesktopSession?

    private var archivedSessionIDs: Set<String> {
        Set(model.sessions.filter { model.sidebarLibrary.isArchived($0.id) }.map(\.id))
    }

    private var filteredProjects: [ProjectGroup] {
        let ordered = SidebarNavigation.orderedProjects(model.projectGroups, preferredOrder: state.projectOrder)
        let pinned = Set(model.sessions.filter { model.sidebarLibrary.isPinned($0.id) }.map(\.id))
        return SidebarNavigation.filteredProjects(
            ordered, query: state.searchText, archivedSessionIDs: archivedSessionIDs,
            showingArchived: state.showsArchived, pinnedSessionIDs: pinned
        )
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if state.showsArchived { archiveHeading }
            if state.hasSearchQuery { activeFilter }

            if filteredProjects.isEmpty {
                if state.hasSearchQuery {
                    ContentUnavailableView.search(text: state.searchText)
                } else {
                    ContentUnavailableView {
                        Label("No Archived Conversations", systemImage: "archivebox")
                    } description: {
                        Text("Archived conversations remain in your history and can be restored here.")
                    }
                }
            } else {
                SidebarOutlineView(
                    projects: SidebarOutlineContent.projects(
                        filteredProjects, model: model,
                        onSelectConversation: selectConversation,
                        onRenameConversation: { renamingSession = $0 },
                        onSelectProject: selectProject
                    ),
                    selectedProjectID: model.workspace?.standardizedFileURL.path,
                    selectedConversationID: state.navigationSessionID,
                    collapsedProjectIDs: state.collapsedProjects,
                    showsAllConversationProjectIDs: state.expandedProjects,
                    isSearching: state.hasSearchQuery,
                    focusRequest: state.isSearchPresented ? nil : state.conversationFocusRequest,
                    onSelectProject: selectProject,
                    onSelectConversation: selectConversation,
                    onSetProjectExpanded: { id, expanded in
                        guard !state.hasSearchQuery else { return }
                        if expanded { state.collapsedProjects.remove(id) } else { state.collapsedProjects.insert(id) }
                    },
                    onShowMore: { id in
                        if state.expandedProjects.contains(id) {
                            state.expandedProjects.remove(id)
                        } else {
                            state.expandedProjects.insert(id)
                        }
                    }
                )
                .padding(.top, 8)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Palette.sidebar)
        .sheet(item: $renamingSession) { session in
            RenameConversationSheet(model: model, session: session)
        }
        .onAppear {
            state.reconcileProjects(model.projectGroups.map(\.id))
            state.reconcileSelection(model.selectedSessionID)
            revealSelectedConversation()
        }
        .onChange(of: model.selectedSessionID) { _, selectedID in
            if let selectedID { state.showsArchived = model.sidebarLibrary.isArchived(selectedID) }
            state.reconcileSelection(selectedID)
            revealSelectedConversation()
        }
        .onChange(of: archivedSessionIDs) { _, archivedIDs in
            if let selectedID = model.selectedSessionID { state.showsArchived = archivedIDs.contains(selectedID) }
        }
        .onChange(of: model.projectGroups.map(\.id)) { _, ids in state.reconcileProjects(ids) }
    }

    private var archiveHeading: some View {
        HStack {
            Button {
                state.showsArchived = false
            } label: {
                Label("Conversations", systemImage: "chevron.left")
            }
            .buttonStyle(.borderless)
            .help("Back to active conversations")
            Spacer(minLength: 4)
            Text("Archived").foregroundStyle(Palette.muted)
        }
        .font(AppFont.sans(11.5))
        .padding(.horizontal, 12)
        .frame(height: 32)
    }

    private var activeFilter: some View {
        HStack(spacing: 6) {
            Image(systemName: "magnifyingglass").accessibilityHidden(true)
            Text(state.searchText).lineLimit(1)
            Spacer(minLength: 0)
            Button {
                state.searchText = ""
            } label: {
                Label("Clear Filter", systemImage: "xmark.circle.fill")
                    .labelStyle(.iconOnly)
            }
            .buttonStyle(.borderless)
            .help("Clear conversation filter")
        }
        .font(AppFont.sans(11.5))
        .foregroundStyle(Palette.muted)
        .padding(.horizontal, 12)
        .frame(height: 30)
        .help("Filtering conversations by: \(state.searchText)")
    }

    private func revealSelectedConversation() {
        state.revealSelection(state.navigationSessionID, in: filteredProjects)
    }

    private func selectProject(_ path: String) {
        guard model.selectProjectAvailability(path).isEnabled else { return }
        state.reconcileSelection(nil)
        model.activateProject(path)
    }

    private func selectConversation(_ sessionID: String) {
        let request = state.requestSelection(sessionID)
        Task {
            guard state.isCurrent(request) else { return }
            await model.selectSession(sessionID)
            state.completeSelection(request, selectedID: model.selectedSessionID)
        }
    }
}

private struct RenameConversationSheet: View {
    @ObservedObject var model: DesktopModel
    let session: DesktopSession
    @Environment(\.dismiss) private var dismiss
    @FocusState private var titleHasFocus: Bool
    @State private var title: String
    @State private var isSaving = false
    @State private var saveError: String?

    init(model: DesktopModel, session: DesktopSession) {
        self.model = model
        self.session = session
        _title = State(initialValue: session.title)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Rename Conversation").font(AppFont.sans(16, weight: .semibold))
            TextField("Conversation title", text: $title)
                .textFieldStyle(.roundedBorder)
                .focused($titleHasFocus)
                .disabled(isSaving)
                .onSubmit { save() }
            if let saveError {
                Text(saveError).font(AppFont.sans(12)).foregroundStyle(.red).textSelection(.enabled)
            }
            HStack {
                if isSaving { ProgressView().controlSize(.small) }
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction).disabled(isSaving)
                Button(isSaving ? "Saving…" : "Save", action: save)
                    .keyboardShortcut(.defaultAction)
                    .disabled(isSaving || title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
        .padding(24).frame(width: 380)
        .interactiveDismissDisabled(isSaving)
        .onAppear { titleHasFocus = true }
    }

    private func save() {
        let title = title.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !isSaving, !title.isEmpty else { return }
        isSaving = true
        saveError = nil
        Task {
            if await model.renameSession(session.id, title: title) {
                dismiss()
            } else {
                saveError = model.errorText ?? "The conversation could not be renamed. Try again."
                isSaving = false
            }
        }
    }
}

// MARK: - Feed Grouping & Rows

enum ChatFeedItem: Identifiable {
    case user(ChatItem)
    case assistant(ChatItem)
    case thought(ChatItem)
    case toolGroup(id: UUID, tools: [ChatItem])

    var isThought: Bool {
        if case .thought = self { return true }
        return false
    }

    var id: UUID {
        switch self {
        case .user(let item): return item.id
        case .assistant(let item): return item.id
        case .thought(let item): return item.id
        case .toolGroup(let id, _): return id
        }
    }
}

extension Array where Element == ChatItem {
    func feed(matching query: String) -> [ChatFeedItem] {
        guard !query.isEmpty else { return groupedForFeed }
        return filter { ($0.kind == .assistant || $0.kind == .user) && $0.text.localizedStandardContains(query) }
            .groupedForFeed
    }

    var groupedForFeed: [ChatFeedItem] {
        var feed: [ChatFeedItem] = []
        var currentTools: [ChatItem] = []

        func flushTools() {
            if !currentTools.isEmpty {
                feed.append(.toolGroup(id: currentTools.first!.id, tools: currentTools))
                currentTools.removeAll()
            }
        }

        for item in self {
            if item.kind == .tool {
                currentTools.append(item)
            } else {
                flushTools()
                switch item.kind {
                case .user: feed.append(.user(item))
                case .assistant: feed.append(.assistant(item))
                case .thought: feed.append(.thought(item))
                case .tool: break
                }
            }
        }
        flushTools()
        return feed
    }
}

private struct ChatGroupRow: View {
    let group: ChatFeedItem
    let isRunning: Bool
    let onEdit: (String) -> Void

    var body: some View {
        switch group {
        case .user(let item):
            UserMessageView(item: item, onEdit: onEdit)
        case .assistant(let item):
            AssistantMessageView(item: item)
        case .thought(let item):
            ThoughtCardView(item: item, isRunning: isRunning)
        case .toolGroup(_, let tools):
            ToolGroupCardView(tools: tools)
        }
    }
}

/// Hover-revealed button that copies a whole message.
private struct MessageCopyButton: View {
    let text: String
    let isVisible: Bool
    @State private var copied = false
    @FocusState private var hasFocus: Bool
    @AccessibilityFocusState private var hasAccessibilityFocus: Bool

    var body: some View {
        Button {
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(text, forType: .string)
            copied = true
            Task {
                try? await Task.sleep(for: .seconds(1.5))
                copied = false
            }
        } label: {
            Label(copied ? "Copied" : "Copy", systemImage: copied ? "checkmark" : "doc.on.doc")
                .font(AppFont.sans(11))
                .foregroundStyle(Palette.muted)
                .padding(.horizontal, 6)
                .frame(height: 20)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help("Copy message")
        .accessibilityLabel(copied ? "Copied" : "Copy message")
        .focused($hasFocus)
        .accessibilityFocused($hasAccessibilityFocus)
        .overlay {
            RoundedRectangle(cornerRadius: 4)
                .stroke(Palette.accent, lineWidth: 2)
                .opacity(hasFocus ? 1 : 0)
        }
        // Kept in the layout so revealing it never shifts the feed, and
        // left reachable for VoiceOver and keyboard users while hidden.
        .opacity(isVisible || copied || hasFocus || hasAccessibilityFocus ? 1 : 0)
    }
}

private struct UserMessageView: View {
    let item: ChatItem
    let onEdit: (String) -> Void
    @State private var isHovering = false
    @FocusState private var editHasFocus: Bool
    @AccessibilityFocusState private var editHasAccessibilityFocus: Bool

    var body: some View {
        HStack(alignment: .bottom, spacing: 4) {
            Spacer(minLength: 64)
            Button {
                onEdit(item.text)
            } label: {
                Label("Edit", systemImage: "pencil")
                    .font(AppFont.sans(11))
                    .foregroundStyle(Palette.muted)
                    .padding(.horizontal, 6)
                    .frame(height: 20)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .help("Edit as a new message")
            .accessibilityLabel("Edit as a new message")
            .focused($editHasFocus)
            .accessibilityFocused($editHasAccessibilityFocus)
            .overlay {
                RoundedRectangle(cornerRadius: 4)
                    .stroke(Palette.accent, lineWidth: 2)
                    .opacity(editHasFocus ? 1 : 0)
            }
            .opacity(isHovering || editHasFocus || editHasAccessibilityFocus ? 1 : 0)
            MessageCopyButton(text: item.text, isVisible: isHovering)
            Text(item.text)
                .font(AppFont.message(13.5))
                .lineSpacing(3.5)
                .foregroundStyle(Palette.ink)
                .textSelection(.enabled)
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
                .background(Palette.userBubble, in: RoundedRectangle(cornerRadius: 14))
                .overlay(RoundedRectangle(cornerRadius: 14).stroke(Palette.rule, lineWidth: 1))
        }
        .frame(maxWidth: .infinity, alignment: .trailing)
        .onHover { isHovering = $0 }
    }
}

private struct AssistantMessageView: View {
    let item: ChatItem
    @State private var isHovering = false

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            MarkdownMessage(text: item.text)
                .font(AppFont.body(13.5))
                .foregroundStyle(Palette.ink)
                .frame(maxWidth: .infinity, alignment: .leading)
            MessageCopyButton(text: item.text, isVisible: isHovering)
                .padding(.leading, -6)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .onHover { isHovering = $0 }
    }
}

private struct ThoughtCardView: View {
    let item: ChatItem
    let isRunning: Bool
    @State private var isExpanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button {
                withAnimation(.easeInOut(duration: 0.16)) {
                    isExpanded.toggle()
                }
            } label: {
                HStack(spacing: 7) {
                    ToolIconView(kind: "think", title: "think", size: 13)
                        .foregroundStyle(Color.purple.opacity(0.85))
                    Text(isRunning ? "Thinking…" : "Thought process")
                        .font(AppFont.event(11.5, weight: .medium))
                        .foregroundStyle(Palette.muted)
                    Spacer()
                    Image(systemName: isExpanded ? "chevron.up" : "chevron.down")
                        .font(AppFont.sans(9, weight: .semibold))
                        .foregroundStyle(Palette.subtle)
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .background(Palette.raised.opacity(0.8), in: RoundedRectangle(cornerRadius: 7))
                .overlay(RoundedRectangle(cornerRadius: 7).stroke(Palette.rule, lineWidth: 1))
            }
            .buttonStyle(.plain)

            if isExpanded {
                ScrollView {
                    Text(item.text)
                        .font(AppFont.body(12.5))
                        .lineSpacing(3)
                        .foregroundStyle(Palette.muted)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .textSelection(.enabled)
                        .padding(10)
                }
                .frame(maxHeight: 220)
                .background(Palette.codeBg, in: RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).stroke(Palette.rule, lineWidth: 1))
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

// MARK: - Tool Visuals & Group Cards (Borderless with Custom Icons)

enum ToolVisuals {
    static func iconResourceName(for kind: String?, title: String = "") -> String {
        let k = kind?.lowercased() ?? ""
        let t = title.lowercased()

        if k == "execute" || t.contains("terminal") || t.contains("bash") || t.contains("command")
            || t.hasPrefix("cargo") || t.hasPrefix("run")
        {
            return "terminal_command"
        }
        if k == "read" || t.contains("read") || t.contains("view") || t.contains("cat") {
            return "read_file"
        }
        if k == "edit" || t.contains("edit") || t.contains("patch") || t.contains("replace") {
            return "edit_file"
        }
        if k == "write" || t.contains("write") || t.contains("create") {
            return "write_file"
        }
        if k == "search" || t.contains("search") || t.contains("find") || t.contains("grep") {
            return "search_code"
        }
        if k == "delete" || t.contains("delete") || t.contains("remove") || t.contains("trash") {
            return "delete_file"
        }
        if k == "move" || t.contains("move") || t.contains("rename") {
            return "directory_folder"
        }
        if k == "fetch" || t.contains("fetch") || t.contains("http") || t.contains("web") || t.contains("url") {
            return "web_fetch"
        }
        if k == "think" || t.contains("think") {
            return "think_reasoning"
        }
        if k == "switch_mode" || t.contains("mode") {
            return "switch_mode"
        }
        if t.contains("git") {
            return "git_control"
        }
        if t.contains("test") {
            return "test_runner"
        }
        if t.contains("diff") {
            return "inspect_diff"
        }
        if t.contains("plan") {
            return "task_plan"
        }
        if t.contains("config") || t.contains("setting") {
            return "settings_config"
        }
        if t.contains("mcp") {
            return "mcp_server"
        }
        return "settings_config"
    }

    static func iconImage(for kind: String?, title: String = "") -> NSImage? {
        let name = iconResourceName(for: kind, title: title)
        var url =
            Bundle.main.url(forResource: name, withExtension: "png", subdirectory: "tool-icons")
            ?? Bundle.main.url(forResource: name, withExtension: "png")
        #if SWIFT_PACKAGE
            if url == nil {
                url =
                    Bundle.module.url(forResource: name, withExtension: "png", subdirectory: "tool-icons")
                    ?? Bundle.module.url(forResource: name, withExtension: "png")
            }
        #endif
        if let url, let img = NSImage(contentsOf: url) {
            img.isTemplate = true
            return img
        }
        return nil
    }

    static func icon(for kind: String?, title: String = "") -> String {
        let k = kind?.lowercased() ?? ""
        let t = title.lowercased()

        if k == "execute" || t.contains("terminal") || t.contains("bash") || t.contains("command")
            || t.hasPrefix("cargo") || t.hasPrefix("test")
        {
            return "terminal"
        }
        if k == "read" || t.contains("read") || t.contains("view") || t.contains("cat") {
            return "doc.text.magnifyingglass"
        }
        if k == "edit" || t.contains("edit") || t.contains("write") || t.contains("patch") || t.contains("replace") {
            return "square.and.pencil"
        }
        if k == "search" || t.contains("search") || t.contains("find") || t.contains("grep") {
            return "magnifyingglass"
        }
        if k == "delete" || t.contains("delete") || t.contains("remove") || t.contains("trash") {
            return "trash"
        }
        if k == "move" || t.contains("move") || t.contains("rename") {
            return "arrow.right.doc.on.clipboard"
        }
        if k == "fetch" || t.contains("fetch") || t.contains("http") || t.contains("web") || t.contains("url") {
            return "globe"
        }
        if k == "think" || t.contains("think") {
            return "brain.head.profile"
        }
        if k == "switch_mode" || t.contains("mode") {
            return "arrow.triangle.2.circlepath"
        }
        if t.contains("git") {
            return "arrow.triangle.branch"
        }
        return "wrench.and.screwdriver"
    }
}

struct ToolIconView: View {
    @ObservedObject private var theme = ThemeManager.shared
    let kind: String?
    var title: String = ""
    var size: CGFloat = 13

    var body: some View {
        let tint = theme.toolColor(for: kind)
        Group {
            if theme.iconStyle == .sfSymbols {
                Image(systemName: ToolVisuals.icon(for: kind, title: title))
                    .font(AppFont.sans(size))
                    .foregroundStyle(tint)
            } else if let nsImage = ToolVisuals.iconImage(for: kind, title: title) {
                Image(nsImage: nsImage)
                    .resizable()
                    .renderingMode(.template)
                    .aspectRatio(contentMode: .fit)
                    .frame(width: size, height: size)
                    .foregroundStyle(tint)
            } else {
                Image(systemName: ToolVisuals.icon(for: kind, title: title))
                    .font(AppFont.sans(size))
                    .foregroundStyle(tint)
            }
        }
    }
}

private struct ToolGroupCardView: View {
    let tools: [ChatItem]
    @State private var isExpanded = false

    private var isAnyRunning: Bool {
        tools.contains {
            let status = ($0.status ?? "").lowercased()
            return status == "running" || status == "in_progress" || status == "started"
        }
    }

    private var hasAnyFailed: Bool {
        tools.contains {
            let status = ($0.status ?? "").lowercased()
            return status == "failed" || status == "error"
        }
    }

    /// Only finished calls earn the checkmark; `pending` or missing statuses
    /// have not run yet.
    private var allCompleted: Bool {
        tools.allSatisfy {
            let status = ($0.status ?? "").lowercased()
            return status == "completed" || status == "success" || status == "ok"
        }
    }

    private var summaryTitle: String {
        if tools.count == 1 {
            let item = tools[0]
            if let path = item.path, !path.isEmpty {
                let filename = URL(fileURLWithPath: path).lastPathComponent
                switch item.toolKind {
                case "read": return "Read \(filename)"
                case "edit": return "Edited \(filename)"
                case "delete": return "Deleted \(filename)"
                default: return item.text
                }
            }
            return item.text
        }
        let kinds = Set(tools.compactMap(\.toolKind))
        if kinds.count == 1, let singleKind = kinds.first {
            switch singleKind {
            case "read": return "Read \(tools.count) files"
            case "edit": return "Edited \(tools.count) files"
            case "search": return "Executed \(tools.count) searches"
            case "execute": return "Ran \(tools.count) commands"
            default: return "Used \(tools.count) tools"
            }
        }
        return "Used \(tools.count) tools"
    }

    var body: some View {
        VStack(spacing: 0) {
            Button {
                withAnimation(.easeInOut(duration: 0.16)) {
                    isExpanded.toggle()
                }
            } label: {
                HStack(spacing: 8) {
                    ToolIconView(
                        kind: tools.count == 1 ? tools[0].toolKind : "settings_config",
                        title: tools.count == 1 ? tools[0].text : "tools",
                        size: 13
                    )
                    .foregroundStyle(isAnyRunning ? Palette.accent : Palette.muted)

                    Text(summaryTitle)
                        .font(AppFont.event(12, weight: .medium))
                        .foregroundStyle(Palette.ink)
                        .lineLimit(1)

                    Spacer(minLength: 8)

                    if isAnyRunning {
                        HStack(spacing: 5) {
                            ProgressView().controlSize(.mini)
                            Text("Running…")
                                .font(AppFont.event(11))
                                .foregroundStyle(Palette.accent)
                        }
                    } else if hasAnyFailed {
                        HStack(spacing: 4) {
                            Image(systemName: "exclamationmark.circle.fill")
                                .font(AppFont.sans(11))
                                .foregroundStyle(.red)
                            Text("Failed")
                                .font(AppFont.event(11))
                                .foregroundStyle(.red)
                        }
                    } else if !allCompleted {
                        HStack(spacing: 4) {
                            Image(systemName: "clock")
                                .font(AppFont.sans(11))
                                .foregroundStyle(Palette.muted)
                            Text("Pending")
                                .font(AppFont.event(11))
                                .foregroundStyle(Palette.muted)
                        }
                    } else {
                        HStack(spacing: 4) {
                            Image(systemName: "checkmark.circle.fill")
                                .font(AppFont.sans(11))
                                .foregroundStyle(Color.green.opacity(0.85))
                            if tools.count > 1 {
                                Text("\(tools.count)")
                                    .font(AppFont.event(11))
                                    .foregroundStyle(Palette.muted)
                            }
                        }
                    }

                    Image(systemName: isExpanded ? "chevron.up" : "chevron.down")
                        .font(AppFont.sans(9, weight: .semibold))
                        .foregroundStyle(Palette.subtle)
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 7)
                .background(Palette.card, in: RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).stroke(Palette.rule, lineWidth: 1))
            }
            .buttonStyle(.plain)

            if isExpanded {
                VStack(spacing: 2) {
                    ForEach(tools) { tool in
                        ToolItemDetailView(item: tool, isSingle: tools.count == 1)
                    }
                }
                .padding(6)
                .background(Palette.raised, in: RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).stroke(Palette.rule, lineWidth: 1))
                .padding(.top, 4)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct ToolItemDetailView: View {
    let item: ChatItem
    let isSingle: Bool
    @State private var showDetail: Bool
    @State private var isHovered: Bool = false
    @State private var copied: Bool = false

    init(item: ChatItem, isSingle: Bool = false) {
        self.item = item
        self.isSingle = isSingle
        self._showDetail = State(initialValue: isSingle)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Button {
                withAnimation(.easeInOut(duration: 0.15)) {
                    showDetail.toggle()
                }
            } label: {
                HStack(spacing: 7) {
                    ToolIconView(kind: item.toolKind, title: item.text, size: 12)
                        .foregroundStyle(Palette.muted)

                    Text(item.text)
                        .font(AppFont.event(11.5))
                        .foregroundStyle(Palette.ink)
                        .lineLimit(1)
                        .truncationMode(.middle)

                    if let path = item.path, !path.isEmpty {
                        Text(URL(fileURLWithPath: path).lastPathComponent)
                            .font(AppFont.code(11))
                            .foregroundStyle(Palette.muted)
                            .padding(.horizontal, 5)
                            .padding(.vertical, 2)
                            .background(Palette.raised, in: RoundedRectangle(cornerRadius: 4))
                    }

                    Spacer(minLength: 4)

                    if let status = item.status {
                        statusIndicator(status)
                    }

                    Image(systemName: showDetail ? "chevron.up" : "chevron.down")
                        .font(AppFont.sans(8, weight: .semibold))
                        .foregroundStyle(Palette.subtle)
                }
                .padding(.horizontal, 6)
                .padding(.vertical, 4)
                .background(isHovered ? Palette.hoverBg : Color.clear, in: RoundedRectangle(cornerRadius: 5))
            }
            .buttonStyle(.plain)
            .onHover { isHovered = $0 }

            if showDetail {
                let detailText: String = {
                    if let d = item.detail, !d.isEmpty { return d }
                    if let p = item.path, !p.isEmpty { return "File: \(p)" }
                    return "No additional output available for this tool call."
                }()

                VStack(alignment: .leading, spacing: 4) {
                    HStack {
                        if let path = item.path, !path.isEmpty {
                            Text(path)
                                .font(AppFont.code(11))
                                .foregroundStyle(Palette.muted)
                                .textSelection(.enabled)
                        }
                        Spacer()
                        Button {
                            NSPasteboard.general.clearContents()
                            NSPasteboard.general.setString(detailText, forType: .string)
                            copied = true
                            Task {
                                try? await Task.sleep(for: .seconds(1.5))
                                copied = false
                            }
                        } label: {
                            HStack(spacing: 3) {
                                Image(systemName: copied ? "checkmark" : "doc.on.doc")
                                    .font(AppFont.sans(9))
                                Text(copied ? "Copied" : "Copy")
                                    .font(AppFont.sans(11))
                            }
                            .foregroundStyle(copied ? Color.green : Palette.muted)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Palette.raised.opacity(0.8), in: RoundedRectangle(cornerRadius: 4))
                        }
                        .buttonStyle(.plain)
                        .help("Copy tool output to clipboard")
                        .accessibilityLabel(copied ? "Tool output copied" : "Copy tool output")
                    }

                    ScrollView([.horizontal, .vertical]) {
                        Text(detailText)
                            .font(AppFont.code(11))
                            .lineSpacing(2.5)
                            .foregroundStyle(Palette.ink)
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(8)
                    }
                    .frame(maxHeight: 260)
                    .background(Palette.codeBg, in: RoundedRectangle(cornerRadius: 6))
                    .overlay(RoundedRectangle(cornerRadius: 6).stroke(Palette.rule, lineWidth: 1))
                }
                .padding(.horizontal, 4)
                .padding(.top, 2)
                .padding(.bottom, 4)
            }
        }
        .padding(.horizontal, 2)
        .padding(.vertical, 2)
    }

    @ViewBuilder
    private func statusIndicator(_ status: String) -> some View {
        let norm = status.lowercased()
        if norm == "completed" || norm == "success" || norm == "ok" {
            Image(systemName: "checkmark")
                .font(AppFont.sans(9, weight: .bold))
                .foregroundStyle(Color.green.opacity(0.85))
        } else if norm == "in_progress" || norm == "running" || norm == "started" {
            ProgressView().controlSize(.mini)
        } else if norm == "failed" || norm == "error" {
            Image(systemName: "xmark")
                .font(AppFont.sans(9, weight: .bold))
                .foregroundStyle(Color.red)
        } else {
            Circle()
                .fill(Palette.subtle)
                .frame(width: 5, height: 5)
        }
    }
}

// MARK: - Plan Progress View

private struct PlanProgressView: View {
    let plan: [[String: Any]]
    @State private var isExpanded = false

    private var completedCount: Int {
        plan.filter {
            let status = ($0["status"] as? String)?.lowercased()
            return status == "completed" || status == "success"
        }.count
    }

    private var progressRatio: Double {
        guard !plan.isEmpty else { return 0 }
        return Double(completedCount) / Double(plan.count)
    }

    var body: some View {
        VStack(spacing: 0) {
            Button {
                withAnimation(.easeInOut(duration: 0.18)) {
                    isExpanded.toggle()
                }
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: "checklist")
                        .font(AppFont.sans(12))
                        .foregroundStyle(Palette.accent)
                    Text("Plan")
                        .font(AppFont.event(12, weight: .semibold))
                        .foregroundStyle(Palette.ink)
                    Text("\(completedCount)/\(plan.count) completed")
                        .font(AppFont.event(11))
                        .foregroundStyle(Palette.muted)
                    Spacer()
                    ZStack(alignment: .leading) {
                        Capsule().fill(Palette.rule).frame(width: 60, height: 4)
                        Capsule()
                            .fill(completedCount == plan.count ? Color.green : Palette.accent)
                            .frame(width: max(4, 60 * progressRatio), height: 4)
                    }
                    .frame(width: 60, height: 4)

                    Image(systemName: isExpanded ? "chevron.up" : "chevron.down")
                        .font(AppFont.sans(10, weight: .semibold))
                        .foregroundStyle(Palette.muted)
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 8)
                .background(Palette.card, in: RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).stroke(Palette.rule, lineWidth: 1))
            }
            .buttonStyle(.plain)

            if isExpanded {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(Array(plan.enumerated()), id: \.offset) { _, entry in
                        let status = (entry["status"] as? String)?.lowercased()
                        let isCompleted = status == "completed" || status == "success"
                        let isFailed = status == "failed" || status == "error"
                        let isRunning = status == "in_progress" || status == "running"
                        HStack(spacing: 8) {
                            if isRunning {
                                ProgressView().controlSize(.mini)
                            } else if isCompleted {
                                Image(systemName: "checkmark.circle.fill")
                                    .foregroundStyle(Color.green.opacity(0.9))
                            } else if isFailed {
                                Image(systemName: "exclamationmark.circle.fill")
                                    .foregroundStyle(Color.red.opacity(0.9))
                            } else {
                                Image(systemName: "circle")
                                    .foregroundStyle(Palette.subtle)
                            }
                            Text(entry["content"] as? String ?? "Step")
                                .font(AppFont.event(11.5))
                                .foregroundStyle(isCompleted ? Palette.muted : Palette.ink)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(12)
                .background(Palette.card.opacity(0.7), in: RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).stroke(Palette.rule, lineWidth: 1))
                .padding(.top, 4)
            }
        }
        .padding(.horizontal, 24)
        .padding(.vertical, 6)
    }
}

private struct PermissionView: View {
    let prompt: PermissionPrompt
    let resolve: (String?) -> Void
    /// Allow buttons stay disabled briefly after the sheet opens, so a
    /// Return typed for the composer cannot approve a call that appeared
    /// mid-keystroke. Declining is always available.
    @State private var isArmed = false
    static let armDelay: Duration = .milliseconds(500)

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Permission required")
                .font(AppFont.sans(17, weight: .semibold))
            Text(prompt.title).font(AppFont.sans(14, weight: .medium))
            if let workspace = prompt.workspace {
                VStack(alignment: .leading, spacing: 4) {
                    Label("Project: \(DesktopModel.projectName(for: workspace.path))", systemImage: "folder")
                        .font(AppFont.sans(12, weight: .medium))
                        .foregroundStyle(Palette.ink)
                    Text(workspace.path)
                        .font(AppFont.code(11))
                        .foregroundStyle(Palette.muted)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .help(workspace.path)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            if !prompt.detail.isEmpty {
                ScrollView {
                    Text(prompt.detail)
                        .font(AppFont.code(11))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(maxHeight: 150)
                .padding(12)
                .background(Palette.codeBg, in: RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).stroke(Palette.rule, lineWidth: 1))
            }
            HStack {
                // Escape always declines: through the agent's Reject option
                // when it offers one, otherwise by cancelling the request.
                if !prompt.hasRejectOnceOption {
                    Button("Cancel") { resolve(nil) }
                        .keyboardShortcut(.cancelAction)
                }
                Spacer()
                if prompt.options.isEmpty {
                    Button("Allow") { resolve("allow_once") }
                        .buttonStyle(.borderedProminent)
                        .keyboardShortcut(.defaultAction)
                        .disabled(!isArmed)
                } else {
                    ForEach(prompt.orderedOptions, id: \.id) { option in
                        optionButton(option)
                    }
                }
            }
            .font(AppFont.sans(13))
        }
        .padding(24)
        .frame(maxWidth: .infinity, alignment: .leading)
        .task(id: prompt.id) {
            isArmed = false
            try? await Task.sleep(for: Self.armDelay)
            isArmed = true
        }
    }

    @ViewBuilder
    private func optionButton(_ option: (id: String, name: String, kind: String?)) -> some View {
        switch PermissionPrompt.optionKind(option) {
        case "allow_once":
            Button(option.name) { resolve(option.id) }
                .buttonStyle(.borderedProminent)
                .keyboardShortcut(.defaultAction)
                .disabled(!isArmed)
        case "reject_once":
            Button(option.name) { resolve(option.id) }
                .buttonStyle(.bordered)
                .keyboardShortcut(.cancelAction)
        case "allow_always":
            Button(option.name) { resolve(option.id) }
                .buttonStyle(.bordered)
                .disabled(!isArmed)
        default:
            Button(option.name) { resolve(option.id) }
                .buttonStyle(.bordered)
        }
    }
}

struct SettingsView: View {
    var body: some View { NativeSettingsView() }
}
