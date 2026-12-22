import AppKit
import SwiftUI

extension EvaluationPanel {
    // MARK: - SECTION 2: GENERATE POLICY

    @ViewBuilder
    var generatePolicySection: some View {
        cardContainer {
            VStack(alignment: .leading, spacing: 10) {
                VStack(alignment: .leading, spacing: 3) {
                    Text("Policy Generation Engine")
                        .font(AppFont.sans(12.5, weight: .semibold))
                        .foregroundStyle(Palette.ink)
                    Text("Derive bounded candidate routing policies from recent evaluation evidence.")
                        .font(AppFont.sans(11.5))
                        .foregroundStyle(Palette.muted)
                        .fixedSize(horizontal: false, vertical: true)
                }

                Button {
                    Task { await model.proposePolicy() }
                } label: {
                    HStack(spacing: 6) {
                        if model.isMutating {
                            ProgressView().controlSize(.mini)
                        } else {
                            Image(systemName: "sparkles")
                        }
                        Text(model.isMutating ? "Proposing Candidate…" : "Propose Candidate")
                    }
                    .font(AppFont.sans(11.5, weight: .semibold))
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 2)
                }
                .buttonStyle(.borderedProminent)
                .tint(.purple)
                .controlSize(.small)
                .disabled(model.isMutating)
            }
        }

        let candidates = pendingProposals
        if !candidates.isEmpty {
            ForEach(candidates) { candidate in
                cardContainer {
                    VStack(alignment: .leading, spacing: 10) {
                        HStack(alignment: .top) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(candidates.count > 1 ? "Proposed Candidate (\(candidates.count) pending)" : "Proposed Candidate")
                                    .font(AppFont.sans(10.5, weight: .medium))
                                    .foregroundStyle(Palette.muted)
                                Text("\(candidate.policy_id) v\(candidate.version)")
                                    .font(AppFont.sans(14, weight: .bold))
                                    .foregroundStyle(Palette.ink)
                                    .monospacedDigit()
                            }
                            Spacer()
                            statusBadge(candidate.status)
                        }

                        if let prop = candidate.proposal {
                            VStack(alignment: .leading, spacing: 6) {
                                Text("Rationale & Evidence")
                                    .font(AppFont.sans(11, weight: .semibold))
                                    .foregroundStyle(Palette.ink)
                                Text(prop.rationale)
                                    .font(AppFont.sans(11.5))
                                    .foregroundStyle(Palette.ink)
                                    .fixedSize(horizontal: false, vertical: true)

                                VStack(alignment: .leading, spacing: 4) {
                                    policyParamRow("Metric", value: humanReadableMetric(prop.evidence.metric))
                                    policyParamRow("Observed", value: prop.evidence.observed_value, isCode: true)
                                    if let tool = prop.evidence.tool_name {
                                        policyParamRow("Tool", value: tool, isCode: true)
                                    }
                                }
                                .padding(.top, 2)
                            }
                            .padding(9)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(Palette.raised, in: RoundedRectangle(cornerRadius: 7, style: .continuous))
                        }

                        Divider().overlay(Palette.rule)

                        VStack(alignment: .leading, spacing: 6) {
                            Text("Policy Configuration")
                                .font(AppFont.sans(11.5, weight: .semibold))
                                .foregroundStyle(Palette.ink)
                            policyDetailsList(candidate.policy)
                        }

                        Divider().overlay(Palette.rule)

                        VStack(spacing: 6) {
                            Button {
                                confirmingAction = (action: "quick_apply", policy: candidate)
                            } label: {
                                Label("Quick Apply to New Runs", systemImage: "bolt.fill")
                                    .font(AppFont.sans(11.5, weight: .semibold))
                                    .frame(maxWidth: .infinity)
                            }
                            .buttonStyle(.borderedProminent)
                            .tint(.purple)
                            .controlSize(.small)
                            .disabled(model.isMutating)

                            Button {
                                selectedTab = .update
                            } label: {
                                HStack(spacing: 4) {
                                    Text("Review in Policies")
                                    Image(systemName: "arrow.right")
                                }
                                .font(AppFont.sans(11.5, weight: .medium))
                                .frame(maxWidth: .infinity)
                            }
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                        }
                    }
                }
            }
        } else {
            cardContainer {
                VStack(alignment: .leading, spacing: 5) {
                    Text("No Candidate Proposal Yet")
                        .font(AppFont.sans(12, weight: .semibold))
                        .foregroundStyle(Palette.ink)
                    Text("Click Propose Candidate above or complete an evaluation run to generate an evidence-backed routing proposal.")
                        .font(AppFont.sans(11.5))
                        .foregroundStyle(Palette.muted)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .padding(.vertical, 4)
            }
        }
    }

    // MARK: - SECTION 3: POLICIES (UPDATE)

    @ViewBuilder
    var updatePolicySection: some View {
        let policies = model.snapshot?.policies ?? []

        // Active Policy Card
        if let active = activePolicy {
            cardContainer(accentBorder: Color.green.opacity(0.35)) {
                VStack(alignment: .leading, spacing: 10) {
                    HStack(alignment: .top) {
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Active Blend Policy")
                                .font(AppFont.sans(10.5, weight: .medium))
                                .foregroundStyle(Palette.muted)
                            Text("\(active.policy_id) v\(active.version)")
                                .font(AppFont.sans(14, weight: .bold))
                                .monospacedDigit()
                                .foregroundStyle(Palette.ink)
                        }
                        Spacer()
                        statusBadge("ACTIVE")
                    }

                    policyDetailsList(active.policy, activatedAt: active.activated_at)

                    if let mostRecentPrev = EvaluationInspectorLogic.rollbackTarget(for: active, in: policies) {
                        Button {
                            confirmingRollbackPolicy = mostRecentPrev
                        } label: {
                            Label("Rollback to v\(mostRecentPrev.version)", systemImage: "arrow.uturn.backward")
                                .font(AppFont.sans(11.5, weight: .medium))
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        .disabled(model.isMutating)
                        .padding(.top, 2)
                    }
                }
            }
        }

        // Policy Version History & Actions
        HStack {
            Text("Version History")
                .font(AppFont.sans(12, weight: .semibold))
                .foregroundStyle(Palette.ink)
            Text("\(policies.count)")
                .font(AppFont.code(10.5))
                .foregroundStyle(Palette.muted)
                .padding(.horizontal, 5)
                .padding(.vertical, 1)
                .background(Palette.raised, in: Capsule())
            Spacer()
        }
        .padding(.top, 2)

        if policies.isEmpty {
            cardContainer {
                Text("No policies registered in the SQLite store.")
                    .font(AppFont.sans(11.5))
                    .foregroundStyle(Palette.muted)
                    .padding(.vertical, 4)
            }
        } else {
            ForEach(policies) { p in
                cardContainer {
                    DisclosureGroup {
                        VStack(alignment: .leading, spacing: 8) {
                            policyDetailsList(p.policy)

                            if let prop = p.proposal {
                                Divider().overlay(Palette.rule)
                                VStack(alignment: .leading, spacing: 4) {
                                    Text("Proposal Rationale")
                                        .font(AppFont.sans(11, weight: .semibold))
                                        .foregroundStyle(Palette.ink)
                                    Text(prop.rationale)
                                        .font(AppFont.sans(11.5))
                                        .foregroundStyle(Palette.ink)
                                        .fixedSize(horizontal: false, vertical: true)
                                    Text("\(humanReadableMetric(prop.evidence.metric)): \(prop.evidence.observed_value) (threshold \(prop.evidence.threshold))")
                                        .font(AppFont.code(10.5))
                                        .foregroundStyle(Palette.muted)
                                }
                            }

                            if !p.reason.isEmpty {
                                Text("Audit: \(p.reason)")
                                    .font(AppFont.sans(10.5))
                                    .foregroundStyle(Palette.muted)
                            }

                            // Actions
                            if p.status == "candidate" || p.status == "evaluated" {
                                VStack(spacing: 6) {
                                    Button("Quick Apply") {
                                        confirmingAction = (action: "quick_apply", policy: p)
                                    }
                                    .buttonStyle(.borderedProminent)
                                    .tint(.purple)
                                    .controlSize(.small)
                                    .frame(maxWidth: .infinity)
                                    .disabled(model.isMutating)

                                    HStack(spacing: 6) {
                                        Button("Approve") {
                                            confirmingAction = (action: "approve", policy: p)
                                        }
                                        .buttonStyle(.bordered)
                                        .tint(.orange)
                                        .controlSize(.small)
                                        .frame(maxWidth: .infinity)
                                        .disabled(model.isMutating)

                                        Button("Reject") {
                                            confirmingAction = (action: "reject", policy: p)
                                        }
                                        .buttonStyle(.bordered)
                                        .tint(.red)
                                        .controlSize(.small)
                                        .frame(maxWidth: .infinity)
                                        .disabled(model.isMutating)
                                    }
                                }
                                .padding(.top, 4)
                            } else if p.status == "approved" {
                                Button("Activate for New Runs") {
                                    confirmingAction = (action: "activate", policy: p)
                                }
                                .buttonStyle(.borderedProminent)
                                .tint(.green)
                                .controlSize(.small)
                                .frame(maxWidth: .infinity)
                                .disabled(model.isMutating)
                                .padding(.top, 4)
                            } else if p.status == "retired" {
                                Button("Reactivate (Rollback)") {
                                    confirmingRollbackPolicy = p
                                }
                                .buttonStyle(.bordered)
                                .controlSize(.small)
                                .frame(maxWidth: .infinity)
                                .disabled(model.isMutating)
                                .padding(.top, 4)
                            }
                        }
                        .padding(.top, 8)
                    } label: {
                        HStack(spacing: 8) {
                            Text("\(p.policy_id) v\(p.version)")
                                .font(AppFont.sans(12, weight: .semibold))
                                .foregroundStyle(Palette.ink)
                                .monospacedDigit()
                                .lineLimit(1)
                            Spacer(minLength: 4)
                            statusBadge(p.status)
                        }
                    }
                    .tint(Palette.muted)
                }
            }
        }
    }
}
