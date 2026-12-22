import AppKit
import SwiftUI

extension EvaluationPanel {
    // MARK: - SECTION 1: EVALUATE

    @ViewBuilder
    var evaluateSection: some View {
        let allRuns = model.snapshot?.report?.runs ?? []
        let availablePolicies = extractAvailablePolicies(from: allRuns)

        // 1. Score & Diagnostic Report first for immediate scannability
        if !effectiveEvaluatedRuns.isEmpty {
            scoringAndDiagnosticReport
        } else {
            cardContainer {
                HStack(spacing: 8) {
                    Image(systemName: "chart.bar.xaxis")
                        .font(AppFont.sans(14))
                        .foregroundStyle(Palette.muted)
                    Text(
                        filteredRuns.isEmpty
                            ? "No runs recorded for this filter yet."
                            : "Select one or more runs below to view the score and diagnostics."
                    )
                    .font(AppFont.sans(11.5))
                    .foregroundStyle(Palette.muted)
                    .fixedSize(horizontal: false, vertical: true)
                }
                .padding(.vertical, 4)
            }
        }

        // 2. Policy Filter & Run Selection
        cardContainer {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 8) {
                    Text("Runs")
                        .font(AppFont.sans(12, weight: .semibold))
                        .foregroundStyle(Palette.ink)
                    Text("\(effectiveEvaluatedRuns.count)/\(filteredRuns.count)")
                        .font(AppFont.code(10.5))
                        .foregroundStyle(Palette.muted)
                        .padding(.horizontal, 5)
                        .padding(.vertical, 1)
                        .background(Palette.raised, in: Capsule())

                    Spacer(minLength: 4)

                    if !availablePolicies.isEmpty {
                        Picker("Policy Filter", selection: $selectedPolicyFilter) {
                            Text("All Policies").tag("all")
                            ForEach(availablePolicies, id: \.self) { fp in
                                Text(String(fp.prefix(12))).tag(fp)
                            }
                        }
                        .pickerStyle(.menu)
                        .controlSize(.small)
                        .labelsHidden()
                        .frame(maxWidth: 140)
                    }
                }

                if !filteredRuns.isEmpty {
                    HStack(spacing: 8) {
                        Button("Select All") {
                            runSelection.selectAll()
                        }
                        .buttonStyle(.plain)
                        .font(AppFont.sans(11, weight: .medium))
                        .foregroundStyle(Palette.accent)

                        Text("·").foregroundStyle(Palette.subtle)

                        Button("Clear") {
                            runSelection.clear()
                        }
                        .buttonStyle(.plain)
                        .font(AppFont.sans(11, weight: .medium))
                        .foregroundStyle(Palette.muted)

                        Spacer()
                    }
                }

                if filteredRuns.isEmpty {
                    Text("No runs matching the selected policy.")
                        .font(AppFont.sans(11.5))
                        .foregroundStyle(Palette.muted)
                        .padding(.vertical, 4)
                } else {
                    VStack(spacing: 4) {
                        ForEach(filteredRuns) { run in
                            runSelectionRow(run)
                        }
                    }
                }
            }
        }

        // 3. Diagnostics & Worker Status
        diagnosticsAndWorkerCard
    }

    func extractAvailablePolicies(from runs: [EvaluationSnapshot.Run]) -> [String] {
        EvaluationInspectorLogic.availablePolicyFingerprints(from: runs)
    }

    var filteredRuns: [EvaluationSnapshot.Run] {
        guard let runs = model.snapshot?.report?.runs else { return [] }
        return EvaluationInspectorLogic.filterRuns(runs, policyFilter: selectedPolicyFilter)
    }

    var effectiveEvaluatedRuns: [EvaluationSnapshot.Run] {
        runSelection.selectedRuns(from: filteredRuns)
    }

    @ViewBuilder
    func runSelectionRow(_ run: EvaluationSnapshot.Run) -> some View {
        let isSelected = runSelection.isSelected(run.id)
        let isExpanded = expandedRunIDs.contains(run.id)
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Button {
                    toggleRunSelection(run.id)
                } label: {
                    Image(systemName: isSelected ? "checkmark.circle.fill" : "circle")
                        .font(AppFont.sans(13))
                        .foregroundStyle(isSelected ? Palette.accent : Palette.subtle)
                }
                .buttonStyle(.plain)
                .accessibilityLabel(isSelected ? "Deselect run \(String(run.id.prefix(8)))" : "Select run \(String(run.id.prefix(8)))")

                Button {
                    withAnimation(.easeInOut(duration: 0.14)) {
                        if isExpanded {
                            expandedRunIDs.remove(run.id)
                        } else {
                            expandedRunIDs.insert(run.id)
                        }
                    }
                } label: {
                    HStack(spacing: 6) {
                        VStack(alignment: .leading, spacing: 2) {
                            HStack(spacing: 5) {
                                Text(String(run.id.prefix(8)))
                                    .font(AppFont.code(11.5, weight: .medium))
                                    .foregroundStyle(Palette.ink)
                                Text(run.snapshot.terminal_status.capitalized)
                                    .font(AppFont.sans(11))
                                    .foregroundStyle(Palette.muted)
                                    .lineLimit(1)
                                Spacer(minLength: 4)
                                if let verified = run.acceptance?.verified_success {
                                    statusBadge(verified ? "PASS" : "FAIL", tint: verified ? .green : .red)
                                }
                            }
                            HStack(spacing: 8) {
                                Text(elapsed(run.snapshot.timing.wall_ms))
                                    .font(AppFont.code(10))
                                    .foregroundStyle(Palette.muted)
                                if let tools = run.snapshot.tools, !tools.isEmpty {
                                    let failed = tools.filter(\.failed).count
                                    Text("\(tools.count) \(tools.count == 1 ? "tool" : "tools")\(failed > 0 ? " · \(failed) err" : "")")
                                        .font(AppFont.sans(10))
                                        .foregroundStyle(failed > 0 ? Color.orange : Palette.muted)
                                }
                            }
                        }
                        Image(systemName: isExpanded ? "chevron.up" : "chevron.down")
                            .font(AppFont.sans(9.5, weight: .semibold))
                            .foregroundStyle(Palette.subtle)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(isExpanded ? "Collapse run details" : "Expand run details")
            }

            if isExpanded {
                runDetailBody(run)
            }
        }
        .padding(.vertical, 6)
        .padding(.horizontal, 8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            isSelected ? Palette.selectionBg : Palette.raised.opacity(0.5),
            in: RoundedRectangle(cornerRadius: 7, style: .continuous)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 7, style: .continuous)
                .stroke(isSelected ? Palette.accent.opacity(0.35) : Color.clear, lineWidth: 1)
        )
    }

    @ViewBuilder
    func runDetailBody(_ run: EvaluationSnapshot.Run) -> some View {
        let timing = run.snapshot.timing
        VStack(alignment: .leading, spacing: 7) {
            Divider().overlay(Palette.rule)

            VStack(alignment: .leading, spacing: 3) {
                policyParamRow("Active / First resp", value: "\(elapsed(timing.active_ms)) / \(elapsed(timing.first_response_ms))", isCode: true)
                policyParamRow("Model calls", value: "\(timing.model_calls) (\(timing.usage_reported_calls) usage)", isCode: true)
                policyParamRow("Tokens (in/out)", value: EvaluationInspectorLogic.formatTokens(timing.input_tokens, timing.output_tokens), isCode: true)
                if timing.runner_ms_total != nil {
                    policyParamRow("Runner time", value: elapsed(timing.runner_ms_total), isCode: true)
                }
            }

            if let acceptance = run.acceptance, !acceptance.results.isEmpty {
                Divider().overlay(Palette.rule)
                VStack(alignment: .leading, spacing: 4) {
                    Text("Acceptance Criteria")
                        .font(AppFont.sans(10.5, weight: .semibold))
                        .foregroundStyle(Palette.ink)
                    ForEach(acceptance.results) { item in
                        VStack(alignment: .leading, spacing: 2) {
                            HStack(spacing: 6) {
                                Text(item.criterion_id)
                                    .font(AppFont.code(10.5))
                                    .foregroundStyle(Palette.ink)
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                                Spacer(minLength: 4)
                                statusBadge(item.status, tint: criterionColor(item.status))
                            }
                            if let evidence = item.evidence, !evidence.isEmpty {
                                Text(evidence)
                                    .font(AppFont.sans(10))
                                    .foregroundStyle(Palette.muted)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                        }
                    }
                }
            } else {
                Text("No acceptance criteria recorded for this run.")
                    .font(AppFont.sans(10))
                    .foregroundStyle(Palette.muted)
            }

            if let tools = run.snapshot.tools, !tools.isEmpty {
                Divider().overlay(Palette.rule)
                VStack(alignment: .leading, spacing: 3) {
                    Text("Observed Tools")
                        .font(AppFont.sans(10.5, weight: .semibold))
                        .foregroundStyle(Palette.ink)
                    ForEach(tools) { tool in
                        HStack(spacing: 6) {
                            Text(tool.name)
                                .font(AppFont.code(10.5))
                                .foregroundStyle(Palette.ink)
                                .lineLimit(1)
                                .truncationMode(.middle)
                            Spacer(minLength: 4)
                            Text(tool.failed ? "error" : (tool.runner_outcome ?? "ok"))
                                .font(AppFont.code(10))
                                .foregroundStyle(tool.failed ? Color.orange : Palette.muted)
                        }
                    }
                }
            }

            Divider().overlay(Palette.rule)

            Button {
                scoringRun = run
            } label: {
                Label(
                    run.acceptance == nil ? "Score This Run" : "Re-score This Run",
                    systemImage: "checkmark.seal"
                )
                .font(AppFont.sans(11, weight: .medium))
                .frame(maxWidth: .infinity)
            }
            .buttonStyle(.bordered)
            .controlSize(.small)
            .disabled(model.isMutating || !model.supportsScoring)
            .help(
                model.supportsScoring
                    ? "Evaluate this run with deterministic acceptance checks"
                    : "Connect an Arabica agent that advertises _arabica/evaluation/score"
            )
        }
        .padding(.top, 2)
    }

    func criterionColor(_ status: String) -> Color {
        let lower = status.lowercased()
        if lower.contains("pass") { return .green }
        if lower.contains("fail") { return .red }
        if lower.contains("unknown") { return .orange }
        return Palette.muted
    }

    @ViewBuilder
    var diagnosticsAndWorkerCard: some View {
        let diagnostics = EvaluationInspectorLogic.allDiagnostics(from: model.snapshot?.report)
        let worker = model.snapshot?.worker_status
        let checkpoint = model.snapshot?.report?.checkpoint

        if !diagnostics.isEmpty || worker != nil || checkpoint != nil {
            cardContainer {
                DisclosureGroup {
                    VStack(alignment: .leading, spacing: 8) {
                        if let checkpoint {
                            policyParamRow("Checkpoint", value: "seq #\(checkpoint.sequence)", isCode: true)
                        }
                        if let worker {
                            policyParamRow(
                                "Worker",
                                value: "\(worker.completed) ok · \(worker.failed) err · \(worker.dropped) drop",
                                isCode: true
                            )
                        }
                        if !diagnostics.isEmpty {
                            Divider().overlay(Palette.rule)
                            VStack(alignment: .leading, spacing: 5) {
                                ForEach(diagnostics) { item in
                                    HStack(alignment: .top, spacing: 6) {
                                        Image(systemName: "exclamationmark.circle.fill")
                                            .font(AppFont.sans(10.5))
                                            .foregroundStyle(.orange)
                                        VStack(alignment: .leading, spacing: 1) {
                                            Text(item.source)
                                                .font(AppFont.sans(10, weight: .semibold))
                                                .foregroundStyle(Palette.muted)
                                            Text(item.diagnostic.explanation)
                                                .font(AppFont.sans(10.5))
                                                .foregroundStyle(Palette.ink)
                                                .fixedSize(horizontal: false, vertical: true)
                                        }
                                    }
                                }
                            }
                        }
                    }
                    .padding(.top, 6)
                } label: {
                    HStack(spacing: 6) {
                        Text("Diagnostics & Worker")
                            .font(AppFont.sans(11.5, weight: .semibold))
                            .foregroundStyle(Palette.ink)
                        if !diagnostics.isEmpty {
                            statusBadge("\(diagnostics.count)", tint: .orange)
                        }
                        Spacer(minLength: 4)
                    }
                }
                .tint(Palette.muted)
            }
        }
    }

    func toggleRunSelection(_ id: String) {
        runSelection.toggle(id, among: filteredRuns.map(\.id))
    }
}
