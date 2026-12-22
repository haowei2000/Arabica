import AppKit
import SwiftUI
import UniformTypeIdentifiers

// MARK: - Composer View

struct ComposerView: View {
    @ObservedObject var model: DesktopModel
    @ObservedObject private var themeManager = ThemeManager.shared
    @FocusState private var isInputFocused: Bool
    @State private var isDropTargeted = false

    var body: some View {
        VStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 8) {
                // Attached files chips
                if !model.attachedFiles.isEmpty {
                    ScrollView(.horizontal) {
                        HStack(spacing: 6) {
                            ForEach(model.attachedFiles, id: \.self) { file in
                                HStack(spacing: 5) {
                                    Image(systemName: "paperclip")
                                        .font(AppFont.sans(10))
                                    Text(file.lastPathComponent)
                                        .font(AppFont.code(12))
                                        .lineLimit(1)
                                    Button {
                                        model.attachedFiles.removeAll { $0 == file }
                                    } label: {
                                        Image(systemName: "xmark")
                                            .font(AppFont.sans(9, weight: .bold))
                                            .frame(width: 44, height: 44)
                                            .contentShape(Rectangle())
                                    }
                                    .buttonStyle(.plain)
                                    .help("Remove \(file.lastPathComponent)")
                                    .accessibilityLabel("Remove attachment \(file.lastPathComponent)")
                                }
                                .padding(.horizontal, 8)
                                .padding(.vertical, 4)
                                .background(Palette.card, in: Capsule())
                                .overlay(Capsule().stroke(Palette.rule, lineWidth: 1))
                                .help(file.path)
                            }
                        }
                    }
                    .scrollIndicators(.hidden)
                }

                // Input text field
                TextField(
                    model.selectedSessionID == nil ? "Draft a message…" : "Send a message…",
                    text: $model.draft, axis: .vertical
                )
                .textFieldStyle(.plain)
                .font(AppFont.message(13.5))
                .foregroundStyle(Palette.ink)
                .lineLimit(1...8)
                .padding(.horizontal, 2)
                .padding(.top, 2)
                .focused($isInputFocused)
                .accessibilityLabel("Message")
                .help(
                    model.isRunning
                        ? "Return to queue your next message. Option-Return for a new line."
                        : "Return to send. Option-Return for a new line."
                )
                .onSubmit { Task { await model.submitDraft() } }

                // Bottom toolbar inside composer card
                HStack(spacing: 8) {
                    Button(action: model.chooseFiles) {
                        Image(systemName: "paperclip")
                            .font(AppFont.sans(13))
                            .foregroundStyle(Palette.muted)
                            .frame(width: 44, height: 44)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help("Attach files")
                    .accessibilityLabel("Attach files")

                    if !model.availableCommands.isEmpty {
                        Menu {
                            ForEach(Array(model.availableCommands.enumerated()), id: \.offset) { _, cmd in
                                if let name = cmd["name"] as? String {
                                    Button("/\(name)") {
                                        model.draft += model.draft.isEmpty ? "/\(name) " : "\n/\(name) "
                                        isInputFocused = true
                                    }
                                }
                            }
                        } label: {
                            Image(systemName: "slash.circle")
                                .font(AppFont.sans(13))
                                .foregroundStyle(Palette.muted)
                                .frame(width: 44, height: 44)
                        }
                        .menuStyle(.borderlessButton)
                        .help("Slash commands")
                    }

                    if model.isSessionReady {
                        let selection = ComposerPolicySelection(options: model.composerConfigurationOptions)
                        if selection.hasOptions || !model.availableSessionModes.isEmpty { policyControl(selection) }
                    }

                    Spacer(minLength: 4)

                    // Send or Stop button
                    if model.isRunning {
                        Button(action: model.cancel) {
                            Label(model.isStopping ? "Stopping…" : "Stop", systemImage: "stop.fill")
                                .font(AppFont.sans(11.5, weight: .semibold))
                                .foregroundStyle(.white)
                                .padding(.horizontal, 10)
                                .frame(height: 28)
                                .background(Color.red.opacity(model.isStopping ? 0.5 : 0.85), in: Capsule())
                                .frame(minHeight: 44)
                                .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .disabled(model.isStopping)
                        .help(model.isStopping ? model.composerPhase.detail : "Stop run (Cmd+.)")
                        .accessibilityLabel(model.isStopping ? "Stopping current run" : "Stop run")
                    } else {
                        let action = model.composerPhase.primaryAction
                        let isEnabled = canPerformPrimaryAction
                        Button {
                            performPrimaryAction(action)
                        } label: {
                            HStack(spacing: 5) {
                                if model.composerPhase.showsProgress {
                                    ProgressView().controlSize(.mini)
                                } else {
                                    Image(systemName: action.symbol)
                                }
                                Text(action.title)
                            }
                            .font(AppFont.sans(12, weight: .semibold))
                            .foregroundStyle(isEnabled ? Palette.canvas : Palette.subtle)
                            .padding(.horizontal, 10)
                            .frame(height: 28)
                            .background(isEnabled ? Palette.ink : Palette.card, in: Capsule())
                            .frame(minHeight: 44)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .fixedSize()
                        .disabled(!isEnabled)
                        .help(model.canSendMessage ? "Send message (Return)" : model.composerPhase.detail)
                        .accessibilityLabel(action == .send ? "Send message" : action.title)
                    }
                }
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
            .background(Palette.composerBg, in: RoundedRectangle(cornerRadius: 14))
            .overlay(
                RoundedRectangle(cornerRadius: 14)
                    .stroke(isDropTargeted ? Palette.accent : Palette.rule, lineWidth: isDropTargeted ? 2 : 1)
            )
            .shadow(color: themeManager.isDark ? Color.clear : Color.black.opacity(0.04), radius: 8, x: 0, y: 2)
            .onDrop(of: [.fileURL], isTargeted: $isDropTargeted) { providers in
                handleFileDrop(providers)
            }

            composerStatus
        }
        .padding(.horizontal, 24)
        .padding(.top, 8)
        .padding(.bottom, 16)
        .frame(maxWidth: 820)
        .frame(maxWidth: .infinity)
        .onChange(of: model.composerFocusRequest) { _, _ in
            isInputFocused = true
        }
    }

    /// Why the composer cannot send right now, shown in place rather than
    /// only in the Send button's tooltip.
    @ViewBuilder
    private var composerStatus: some View {
        let phase = model.composerPhase
        if model.isSendQueued {
            HStack(spacing: 6) {
                Image(systemName: "clock.arrow.circlepath")
                Text("Queued — sends when the current run finishes.")
                Spacer(minLength: 8)
                Button("Don't Send", action: model.cancelQueuedSend)
                    .buttonStyle(.link)
            }
            .composerStatusStyle()
        } else if phase != .ready, phase != .empty, phase != .chooseWorkspace {
            HStack(spacing: 6) {
                Image(systemName: phase.symbol)
                VStack(alignment: .leading, spacing: 2) {
                    Text(phase.title).fontWeight(.medium)
                    Text(phase == .working ? "Return queues your next message." : phase.detail)
                        .fixedSize(horizontal: false, vertical: true)
                }
                Spacer(minLength: 0)
                if model.isRunning, !model.isStopping {
                    Button("Queue Message", action: model.queueDraft)
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        .fixedSize()
                        .disabled(!model.canQueueMessage)
                        .help("Send this draft when the current run finishes (Return)")
                }
            }
            .composerStatusStyle()
            .help(phase.detail)
        }
    }

    private func policyControl(_ selection: ComposerPolicySelection) -> some View {
        let contextID = model.selectedSessionID
        let feedback = model.composerConfigurationFeedback
        let failureDetail = feedback.flatMap { $0.kind == .failed ? $0.detail : nil }
        let modes = model.availableSessionModes.compactMap { raw -> ComposerPolicyMenuMode? in
            guard let id = raw["id"] as? String else { return nil }
            return ComposerPolicyMenuMode(id: id, name: raw["name"] as? String ?? id)
        }
        return HStack(spacing: 5) {
            if model.isUpdatingSessionConfiguration {
                ProgressView().controlSize(.mini)
            } else if feedback?.kind == .failed {
                Image(systemName: "exclamationmark.circle")
                    .foregroundStyle(.orange)
            }
            ComposerPolicyMenu(
                state: ComposerPolicyMenuState(
                    contextID: contextID, selection: selection, modes: modes,
                    currentModeID: model.currentModeID, isEnabled: model.canChangeSessionConfiguration,
                    help: failureDetail ?? selection.help),
                onSelectConfiguration: { id, value in
                    Task {
                        guard model.selectedSessionID == contextID else { return }
                        await model.setConfigOption(id, value: value)
                    }
                },
                onSelectMode: { id in
                    Task {
                        guard model.selectedSessionID == contextID else { return }
                        await model.setSessionMode(id)
                    }
                })
        }
        .frame(maxWidth: 280, alignment: .leading)
        .help(failureDetail ?? selection.help)
    }

    private var canPerformPrimaryAction: Bool {
        switch model.composerPhase.primaryAction {
        case .openWorkspace: return true
        case .reconnect: return model.workspace != nil
        case .createConversation: return true
        case .reloadConversation: return model.selectedSessionID != nil
        case .send: return model.canSendMessage
        }
    }

    private func performPrimaryAction(_ action: ComposerPrimaryAction) {
        switch action {
        case .openWorkspace:
            model.chooseWorkspace()
        case .reconnect:
            if let workspace = model.workspace {
                Task { await model.openWorkspace(workspace) }
            }
        case .createConversation:
            // With a draft, create the conversation and send it in one step.
            Task {
                if model.draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                    model.attachedFiles.isEmpty
                {
                    await model.newSession()
                } else {
                    await model.submitDraft()
                }
            }
        case .reloadConversation:
            if let sessionID = model.selectedSessionID {
                Task { await model.selectSession(sessionID) }
            }
        case .send:
            Task { await model.send() }
        }
    }

    private func handleFileDrop(_ providers: [NSItemProvider]) -> Bool {
        let matching = providers.filter { $0.hasItemConformingToTypeIdentifier(UTType.fileURL.identifier) }
        guard !matching.isEmpty else { return false }
        for provider in matching {
            provider.loadItem(forTypeIdentifier: UTType.fileURL.identifier, options: nil) { item, _ in
                let url: URL?
                if let data = item as? Data {
                    url = URL(dataRepresentation: data, relativeTo: nil)
                } else if let droppedURL = item as? URL {
                    url = droppedURL
                } else {
                    url = nil
                }
                guard let url, url.isFileURL else { return }
                var isDirectory: ObjCBool = false
                guard FileManager.default.fileExists(atPath: url.path, isDirectory: &isDirectory),
                    !isDirectory.boolValue
                else { return }
                Task { @MainActor in
                    model.attachFiles([url])
                }
            }
        }
        return true
    }
}

private extension View {
    func composerStatusStyle() -> some View {
        font(AppFont.sans(12))
            .foregroundStyle(Palette.muted)
            .padding(.horizontal, 6)
            .padding(.top, 6)
    }
}
