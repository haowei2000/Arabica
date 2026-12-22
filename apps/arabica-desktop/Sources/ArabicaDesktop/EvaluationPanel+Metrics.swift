import AppKit
import SwiftUI

extension EvaluationPanel {
    struct ToolDiagnosticSummary {
        var total: Int
        var errors: Int
    }

    func computeAggregateMetrics(runs: [EvaluationSnapshot.Run]) -> RunAggregateMetrics {
        EvaluationInspectorLogic.computeAggregateMetrics(runs: runs)
    }

    func computeToolDiagnostics(runs: [EvaluationSnapshot.Run]) -> [String: ToolDiagnosticSummary] {
        var toolUsage = [String: ToolDiagnosticSummary]()
        for run in runs {
            for tool in run.snapshot.tools ?? [] {
                var current = toolUsage[tool.name] ?? ToolDiagnosticSummary(total: 0, errors: 0)
                current.total += 1
                if tool.failed {
                    current.errors += 1
                }
                toolUsage[tool.name] = current
            }
        }
        return toolUsage
    }

    // MARK: - Scoring & Diagnostic Report Card

    @ViewBuilder
    var scoringAndDiagnosticReport: some View {
        let runs = effectiveEvaluatedRuns
        let metrics = computeAggregateMetrics(runs: runs)
        let toolUsage = computeToolDiagnostics(runs: runs)

        cardContainer {
            VStack(alignment: .leading, spacing: 12) {
                scoreHeader(metrics)
                metricGrid(metrics, toolUsage: toolUsage)
                Divider().overlay(Palette.rule)
                toolDiagnostics(toolUsage)
                Divider().overlay(Palette.rule)
                diagnosticConclusion(toolUsage)
            }
        }
    }

    private func scoreHeader(_ metrics: RunAggregateMetrics) -> some View {
        let scoreColor: Color
        let scoreLabel: String
        let ringProgress: CGFloat
        let ringText: String
        switch metrics.scoreState {
        case .unverified:
            scoreColor = Palette.muted
            scoreLabel = "UNVERIFIED"
            ringProgress = 0
            ringText = "—"
        case .scored(let rate):
            scoreColor = rate >= 0.8 ? .green : (rate >= 0.5 ? .orange : .red)
            scoreLabel = rate >= 0.8 ? "EXCELLENT" : (rate >= 0.5 ? "MARGINAL" : "NEEDS REPAIR")
            ringProgress = CGFloat(max(0, min(1, rate)))
            ringText = String(format: "%.0f%%", rate * 100)
        }

        return HStack(spacing: 12) {
            ZStack {
                Circle()
                    .stroke(Palette.rule, lineWidth: 4.5)
                Circle()
                    .trim(from: 0, to: ringProgress)
                    .stroke(scoreColor, style: StrokeStyle(lineWidth: 4.5, lineCap: .round))
                    .rotationEffect(.degrees(-90))
                Text(ringText)
                    .font(AppFont.code(11.5, weight: .bold))
                    .foregroundStyle(Palette.ink)
            }
            .frame(width: 46, height: 46)

            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Text("Evaluation Score")
                        .font(AppFont.sans(12.5, weight: .semibold))
                        .foregroundStyle(Palette.ink)
                    statusBadge(scoreLabel, tint: scoreColor)
                }
                Text(
                    metrics.scoreState == .unverified
                        ? "\(metrics.completedRuns)/\(metrics.totalRuns) completed · no acceptance checks"
                        : "Aggregated across \(metrics.totalRuns) \(metrics.totalRuns == 1 ? "turn" : "turns")"
                )
                    .font(AppFont.sans(11))
                    .foregroundStyle(Palette.muted)
            }
            Spacer(minLength: 0)
        }
    }

    private func metricGrid(_ metrics: RunAggregateMetrics, toolUsage: [String: ToolDiagnosticSummary]) -> some View {
        LazyVGrid(
            columns: [GridItem(.flexible(), spacing: 6), GridItem(.flexible(), spacing: 6)],
            spacing: 6
        ) {
            metricTile(
                title: "Verified Runs",
                value: metrics.scoredRuns > 0 ? "\(metrics.passedRuns)/\(metrics.scoredRuns)" : "—"
            )
            metricTile(
                title: "Criteria Passed",
                value: metrics.totalCriteria > 0 ? "\(metrics.passedCriteria)/\(metrics.totalCriteria)" : "—"
            )
            metricTile(title: "Wall Time", value: elapsed(metrics.totalWallMs))
            metricTile(title: "Model Active", value: elapsed(metrics.totalActiveMs))
            metricTile(title: "Approval Wait", value: elapsed(metrics.totalApprovalWaitMs))
            metricTile(title: "Tool Calls", value: "\(toolUsage.values.reduce(0) { $0 + $1.total })")
            metricTile(title: "Model Calls", value: "\(metrics.totalModelCalls)")
            metricTile(
                title: "Tokens (in/out)",
                value: EvaluationInspectorLogic.formatTokens(metrics.totalInputTokens, metrics.totalOutputTokens)
            )
        }
    }

    private func toolDiagnostics(_ toolUsage: [String: ToolDiagnosticSummary]) -> some View {
        VStack(alignment: .leading, spacing: 7) {
            Text("Tool Diagnostics")
                .font(AppFont.sans(11.5, weight: .semibold))
                .foregroundStyle(Palette.ink)

            if toolUsage.isEmpty {
                Text("No tools executed in selected runs.")
                    .font(AppFont.sans(11))
                    .foregroundStyle(Palette.muted)
            } else {
                let maxCalls = max(1, toolUsage.values.map(\.total).max() ?? 1)
                ForEach(toolUsage.keys.sorted(), id: \.self) { toolName in
                    if let stat = toolUsage[toolName] {
                        let errorRate = stat.total > 0 ? Double(stat.errors) / Double(stat.total) : 0.0
                        let barRatio = Double(stat.total) / Double(maxCalls)
                        VStack(alignment: .leading, spacing: 3) {
                            HStack(spacing: 6) {
                                Text(toolName)
                                    .font(AppFont.code(11, weight: .medium))
                                    .foregroundStyle(Palette.ink)
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                                Spacer(minLength: 4)
                                if stat.errors > 0 {
                                    Text("\(stat.errors) err (\(String(format: "%.0f%%", errorRate * 100)))")
                                        .font(AppFont.sans(10.5, weight: .medium))
                                        .foregroundStyle(errorRate > 0.2 ? Color.red : Color.orange)
                                } else {
                                    Text("Clean")
                                        .font(AppFont.sans(10.5, weight: .medium))
                                        .foregroundStyle(.green)
                                }
                                Text("· \(stat.total)")
                                    .font(AppFont.code(10.5))
                                    .foregroundStyle(Palette.muted)
                            }
                            GeometryReader { geo in
                                ZStack(alignment: .leading) {
                                    Capsule().fill(Palette.raised)
                                    Capsule()
                                        .fill(stat.errors > 0 ? (errorRate > 0.2 ? Color.red.opacity(0.75) : Color.orange.opacity(0.75)) : Color.green.opacity(0.65))
                                        .frame(width: max(4, geo.size.width * barRatio))
                                }
                            }
                            .frame(height: 3)
                        }
                    }
                }
            }
        }
    }

    private func diagnosticConclusion(_ toolUsage: [String: ToolDiagnosticSummary]) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("Optimization Insight")
                .font(AppFont.sans(11.5, weight: .semibold))
                .foregroundStyle(Palette.ink)

            let errorTools = toolUsage.filter { $0.value.errors > 0 }
            Text(
                !errorTools.isEmpty
                    ? "Observed errors on \(errorTools.keys.sorted().joined(separator: ", ")). Proposing a candidate policy can bind these tools to stronger models or add failure recovery."
                    : "Execution is clean with no tool errors. Candidate generation can explore faster, lower-cost models for routine steps."
            )
            .font(AppFont.sans(11.5))
            .foregroundStyle(Palette.muted)
            .fixedSize(horizontal: false, vertical: true)

            Button {
                selectedTab = .generate
                Task { await model.proposePolicy() }
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "sparkles")
                    Text("Generate Policy from Findings")
                    Spacer()
                    Image(systemName: "arrow.right")
                }
                .font(AppFont.sans(11.5, weight: .semibold))
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .tint(.purple)
            .controlSize(.small)
            .disabled(model.isMutating)
        }
    }

    func metricTile(title: String, value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
                .font(AppFont.sans(10))
                .foregroundStyle(Palette.muted)
                .lineLimit(1)
            Text(value)
                .font(AppFont.code(12, weight: .semibold))
                .foregroundStyle(Palette.ink)
                .lineLimit(1)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Palette.raised, in: RoundedRectangle(cornerRadius: 7, style: .continuous))
    }
}
