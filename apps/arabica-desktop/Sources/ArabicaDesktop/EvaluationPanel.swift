import AppKit
import SwiftUI

enum BlendInspectorTab: String, CaseIterable, Identifiable {
    case evaluate = "Evaluate"
    case generate = "Generate"
    case update = "Policies"

    var id: String { rawValue }
}

struct EvaluationPanel: View {
    @ObservedObject var model: EvaluationModel
    @ObservedObject private var theme = ThemeManager.shared
    var isVisible: Bool
    @State var selectedTab: BlendInspectorTab = .evaluate
    @State var selectedPolicyFilter: String = "all"
    @State var runSelection: EvaluationRunSelection = .all
    @State var expandedRunIDs: Set<String> = []
    @State var scoringRun: EvaluationSnapshot.Run?
    @State var confirmingRollbackPolicy: EvaluationSnapshot.PolicyRecord?
    @State var confirmingAction: (action: String, policy: EvaluationSnapshot.PolicyRecord)?
    @State private var copiedSessionID = false

    var body: some View {
        VStack(spacing: 0) {
            stickyHeader

            Rectangle()
                .fill(Palette.rule)
                .frame(height: 1)

            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    if !model.supported {
                        ContentUnavailableView(
                            "Blend Unavailable",
                            systemImage: "slider.horizontal.2.square",
                            description: Text("Connect with an Arabica agent that supports background evaluation and dynamic routing.")
                        )
                        .padding(.vertical, 32)
                    } else if model.sessionID == nil {
                        ContentUnavailableView(
                            "No Conversation Selected",
                            systemImage: "bubble.left.and.bubble.right",
                            description: Text("Select a conversation from the sidebar to inspect its Blend routing, runs, and policy lifecycle.")
                        )
                        .padding(.vertical, 32)
                    } else {
                        if let message = model.message {
                            banner(
                                icon: "info.circle.fill",
                                iconColor: Palette.accent,
                                text: message,
                                onDismiss: { model.dismissMessage() }
                            )
                        }

                        if let error = model.error {
                            VStack(alignment: .leading, spacing: 8) {
                                HStack(alignment: .top, spacing: 7) {
                                    Image(systemName: "exclamationmark.triangle.fill")
                                        .font(AppFont.sans(12))
                                        .foregroundStyle(.orange)
                                        .accessibilityLabel("Error")
                                    Text(error)
                                        .font(AppFont.sans(11.5))
                                        .foregroundStyle(Palette.ink)
                                        .fixedSize(horizontal: false, vertical: true)
                                }
                                Button("Retry Query") { Task { await model.load() } }
                                    .buttonStyle(.bordered)
                                    .controlSize(.small)
                                    .disabled(model.isRequesting || model.isMutating)
                            }
                            .padding(10)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(Color.orange.opacity(0.08), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            .overlay(
                                RoundedRectangle(cornerRadius: 8, style: .continuous)
                                    .stroke(Color.orange.opacity(0.28), lineWidth: 1)
                            )
                        }

                        switch selectedTab {
                        case .evaluate:
                            evaluateSection
                        case .generate:
                            generatePolicySection
                        case .update:
                            updatePolicySection
                        }

                        if let date = model.queriedAt {
                            HStack(spacing: 4) {
                                Image(systemName: "clock")
                                    .font(AppFont.sans(9.5))
                                Text("Updated \(date.formatted(date: .omitted, time: .standard))")
                                    .font(AppFont.sans(10.5))
                                    .monospacedDigit()
                            }
                            .foregroundStyle(Palette.subtle)
                            .padding(.top, 2)
                        }
                    }
                }
                .padding(14)
                .frame(maxWidth: .infinity, alignment: .leading)
                .textSelection(.enabled)
            }
        }
        .background(Palette.sidebar)
        .task(id: "\(isVisible):\(model.sessionID ?? "")") {
            guard isVisible, model.supported, model.sessionID != nil else { return }
            await model.poll()
        }
        .onChange(of: model.sessionID) { _, _ in
            runSelection.selectAll()
            selectedPolicyFilter = "all"
            expandedRunIDs = []
            scoringRun = nil
            copiedSessionID = false
        }
        .sheet(item: $scoringRun) { run in
            RunScoringSheet(run: run, model: model)
        }
        .confirmationDialog(
            "Rollback Blend Policy",
            isPresented: Binding(
                get: { confirmingRollbackPolicy != nil },
                set: { if !$0 { confirmingRollbackPolicy = nil } }
            ),
            presenting: confirmingRollbackPolicy
        ) { policy in
            Button("Rollback to \(policy.policy_id) v\(policy.version)", role: .destructive) {
                Task {
                    await model.rollbackPolicy(policyId: policy.policy_id, targetVersion: policy.version)
                }
            }
            Button("Cancel", role: .cancel) {}
        } message: { policy in
            Text("Rollback will reinstate version \(policy.version) as active for new sessions. Existing active runs remain unaffected.")
        }
        .confirmationDialog(
            "Confirm Blend Policy Action",
            isPresented: Binding(
                get: { confirmingAction != nil },
                set: { if !$0 { confirmingAction = nil } }
            ),
            presenting: confirmingAction
        ) { item in
            Button("\(actionLabel(item.action)) \(item.policy.policy_id) v\(item.policy.version)") {
                Task {
                    switch item.action {
                    case "approve":
                        await model.approvePolicy(policyId: item.policy.policy_id, version: item.policy.version)
                    case "reject":
                        await model.rejectPolicy(policyId: item.policy.policy_id, version: item.policy.version)
                    case "activate":
                        await model.activatePolicy(policyId: item.policy.policy_id, version: item.policy.version)
                    case "quick_apply":
                        await model.quickApplyPolicy(policyId: item.policy.policy_id, version: item.policy.version)
                    default:
                        break
                    }
                }
            }
            Button("Cancel", role: .cancel) {}
        } message: { item in
            if item.action == "quick_apply" {
                Text("This will approve and immediately activate policy version \(item.policy.version) for new sessions.")
            } else {
                Text("Are you sure you want to \(item.action) policy version \(item.policy.version)?")
            }
        }
    }

    // MARK: - Sticky Header & Tabs

    private var stickyHeader: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .center, spacing: 8) {
                Label {
                    Text("Blend Inspector")
                        .font(AppFont.sans(13.5, weight: .semibold))
                        .foregroundStyle(Palette.ink)
                } icon: {
                    Image(systemName: "slider.horizontal.2.square")
                        .font(AppFont.sans(13))
                        .foregroundStyle(Palette.accent)
                }

                Spacer(minLength: 4)

                if let active = activePolicy {
                    statusBadge("v\(active.version)", tint: .green)
                        .help("Active policy: \(active.policy_id) v\(active.version)")
                }

                if model.supported, model.sessionID != nil {
                    Button {
                        Task { await model.load(refresh: true) }
                    } label: {
                        Group {
                            if model.isRequesting {
                                ProgressView().controlSize(.mini)
                            } else {
                                Image(systemName: "arrow.clockwise")
                                    .font(AppFont.sans(11.5, weight: .medium))
                            }
                        }
                        .frame(width: 24, height: 24)
                        .background(Palette.raised, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                .stroke(Palette.rule, lineWidth: 1)
                        )
                    }
                    .buttonStyle(.plain)
                    .foregroundStyle(Palette.muted)
                    .disabled(model.isRequesting || model.isMutating)
                    .help("Refresh evaluation report and policies")
                    .accessibilityLabel("Refresh Blend Inspector")
                }
            }

            if model.supported, let sessionID = model.sessionID {
                HStack(spacing: 6) {
                    Text("Session")
                        .font(AppFont.sans(10.5, weight: .medium))
                        .foregroundStyle(Palette.muted)
                    Text(sessionID)
                        .font(AppFont.code(10.5))
                        .foregroundStyle(Palette.ink)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer(minLength: 4)
                    Button {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(sessionID, forType: .string)
                        copiedSessionID = true
                        Task {
                            try? await Task.sleep(for: .seconds(1.5))
                            copiedSessionID = false
                        }
                    } label: {
                        Image(systemName: copiedSessionID ? "checkmark" : "doc.on.doc")
                            .font(AppFont.sans(10))
                            .foregroundStyle(copiedSessionID ? Color.green : Palette.muted)
                            .frame(width: 18, height: 18)
                    }
                    .buttonStyle(.plain)
                    .help("Copy session ID")
                    .accessibilityLabel(copiedSessionID ? "Session ID copied" : "Copy session ID")
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 5)
                .background(Palette.raised, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .stroke(Palette.rule, lineWidth: 1)
                )
                .help(sessionID)

                tabPicker
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 12)
        .background(Palette.sidebar)
    }

    private var tabPicker: some View {
        HStack(spacing: 4) {
            ForEach(BlendInspectorTab.allCases) { tab in
                let isSelected = selectedTab == tab
                Button {
                    withAnimation(.easeInOut(duration: 0.14)) {
                        selectedTab = tab
                    }
                } label: {
                    HStack(spacing: 4) {
                        Text(tab.rawValue)
                            .font(AppFont.sans(11.5, weight: isSelected ? .semibold : .medium))
                            .lineLimit(1)
                        if tab == .generate, !pendingProposals.isEmpty {
                            Circle()
                                .fill(Color.purple)
                                .frame(width: 5, height: 5)
                        }
                    }
                    .foregroundStyle(isSelected ? Palette.ink : Palette.muted)
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 5)
                    .background(
                        isSelected ? Palette.card : Color.clear,
                        in: RoundedRectangle(cornerRadius: 6, style: .continuous)
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 6, style: .continuous)
                            .stroke(isSelected ? Palette.rule : Color.clear, lineWidth: 1)
                    )
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(isSelected ? .isSelected : [])
            }
        }
        .padding(3)
        .background(Palette.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .stroke(Palette.rule, lineWidth: 1)
        )
    }

    var activePolicy: EvaluationSnapshot.PolicyRecord? {
        model.snapshot?.policies?.first(where: { $0.status.lowercased() == "active" })
    }

    var pendingProposals: [EvaluationSnapshot.PolicyRecord] {
        EvaluationInspectorLogic.pendingProposals(from: model.snapshot?.policies)
    }
}
