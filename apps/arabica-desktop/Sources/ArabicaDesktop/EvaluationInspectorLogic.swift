import Foundation

enum EvaluationRunSelection: Equatable {
    case all
    case custom(Set<String>)

    func isSelected(_ id: String) -> Bool {
        switch self {
        case .all: return true
        case .custom(let ids): return ids.contains(id)
        }
    }

    mutating func selectAll() {
        self = .all
    }

    mutating func clear() {
        self = .custom([])
    }

    mutating func toggle(_ id: String, among allIDs: [String]) {
        switch self {
        case .all:
            var remaining = Set(allIDs)
            remaining.remove(id)
            self = .custom(remaining)
        case .custom(var ids):
            if ids.contains(id) {
                ids.remove(id)
            } else {
                ids.insert(id)
            }
            self = .custom(ids)
        }
    }

    func selectedRuns(from runs: [EvaluationSnapshot.Run]) -> [EvaluationSnapshot.Run] {
        switch self {
        case .all: return runs
        case .custom(let ids): return runs.filter { ids.contains($0.id) }
        }
    }
}

enum EvaluationScoreState: Equatable {
    case unverified
    case scored(rate: Double)
}

struct RunAggregateMetrics: Equatable {
    let totalRuns: Int
    let completedRuns: Int
    let scoredRuns: Int
    let passedRuns: Int
    let totalCriteria: Int
    let passedCriteria: Int
    let scoreState: EvaluationScoreState
    let totalWallMs: UInt64?
    let totalActiveMs: UInt64?
    let totalApprovalWaitMs: UInt64?
    let totalRunnerMs: UInt64?
    let totalModelCalls: UInt64
    let totalUsageReportedCalls: UInt64
    let totalInputTokens: UInt64?
    let totalOutputTokens: UInt64?
}

struct EvaluationDiagnosticItem: Equatable, Identifiable {
    let id: String
    let source: String
    let diagnostic: EvaluationSnapshot.Diagnostic
}

enum EvaluationInspectorLogic {
    static func availablePolicyFingerprints(from runs: [EvaluationSnapshot.Run]) -> [String] {
        var set = Set<String>()
        for run in runs {
            for fp in run.snapshot.policy_fingerprints ?? [] where !fp.isEmpty {
                set.insert(fp)
            }
        }
        return Array(set).sorted()
    }

    static func filterRuns(_ runs: [EvaluationSnapshot.Run], policyFilter: String) -> [EvaluationSnapshot.Run] {
        if policyFilter == "all" {
            return runs
        }
        return runs.filter { run in
            guard let fps = run.snapshot.policy_fingerprints, !fps.isEmpty else {
                return false
            }
            return fps.contains(policyFilter)
        }
    }

    static func computeAggregateMetrics(runs: [EvaluationSnapshot.Run]) -> RunAggregateMetrics {
        let totalRuns = runs.count
        let completedRuns = runs.filter { $0.snapshot.terminal_status.lowercased() == "completed" }.count
        let scoredRuns = runs.filter { $0.acceptance?.verified_success != nil }.count
        let passedRuns = runs.filter { $0.acceptance?.verified_success == true }.count
        let totalCriteria = runs.reduce(0) { $0 + ($1.acceptance?.results.count ?? 0) }
        let passedCriteria = runs.reduce(0) { sum, run in
            sum + (run.acceptance?.results.filter { $0.status.lowercased().contains("pass") }.count ?? 0)
        }

        let scoreState: EvaluationScoreState
        if totalCriteria > 0 {
            scoreState = .scored(rate: Double(passedCriteria) / Double(totalCriteria))
        } else if scoredRuns > 0 {
            scoreState = .scored(rate: Double(passedRuns) / Double(scoredRuns))
        } else {
            scoreState = .unverified
        }

        let wallValues = runs.compactMap { $0.snapshot.timing.wall_ms }
        let activeValues = runs.compactMap { $0.snapshot.timing.active_ms }
        let waitValues = runs.compactMap { $0.snapshot.timing.approval_wait_ms }
        let runnerValues = runs.compactMap { $0.snapshot.timing.runner_ms_total }
        let inputTokenValues = runs.compactMap { $0.snapshot.timing.input_tokens }
        let outputTokenValues = runs.compactMap { $0.snapshot.timing.output_tokens }

        return RunAggregateMetrics(
            totalRuns: totalRuns,
            completedRuns: completedRuns,
            scoredRuns: scoredRuns,
            passedRuns: passedRuns,
            totalCriteria: totalCriteria,
            passedCriteria: passedCriteria,
            scoreState: scoreState,
            totalWallMs: wallValues.isEmpty ? nil : wallValues.reduce(0, +),
            totalActiveMs: activeValues.isEmpty ? nil : activeValues.reduce(0, +),
            totalApprovalWaitMs: waitValues.isEmpty ? nil : waitValues.reduce(0, +),
            totalRunnerMs: runnerValues.isEmpty ? nil : runnerValues.reduce(0, +),
            totalModelCalls: runs.reduce(0) { $0 + $1.snapshot.timing.model_calls },
            totalUsageReportedCalls: runs.reduce(0) { $0 + $1.snapshot.timing.usage_reported_calls },
            totalInputTokens: inputTokenValues.isEmpty ? nil : inputTokenValues.reduce(0, +),
            totalOutputTokens: outputTokenValues.isEmpty ? nil : outputTokenValues.reduce(0, +)
        )
    }

    static func rollbackTarget(
        for active: EvaluationSnapshot.PolicyRecord,
        in policies: [EvaluationSnapshot.PolicyRecord]
    ) -> EvaluationSnapshot.PolicyRecord? {
        policies
            .filter {
                $0.policy_id == active.policy_id
                    && $0.version < active.version
                    && ($0.status == "retired" || $0.status == "approved")
            }
            .max(by: { $0.version < $1.version })
    }

    static func pendingProposals(
        from policies: [EvaluationSnapshot.PolicyRecord]?
    ) -> [EvaluationSnapshot.PolicyRecord] {
        (policies ?? [])
            .filter { $0.status == "candidate" || $0.status == "evaluated" }
            .sorted { lhs, rhs in
                if lhs.version != rhs.version { return lhs.version > rhs.version }
                return lhs.policy_id < rhs.policy_id
            }
    }

    static func allDiagnostics(from report: EvaluationSnapshot.Report?) -> [EvaluationDiagnosticItem] {
        guard let report else { return [] }
        var items: [EvaluationDiagnosticItem] = []
        for (idx, diag) in report.context.data.diagnostics.enumerated() {
            items.append(EvaluationDiagnosticItem(id: "context-\(idx)-\(diag.type)", source: "Context", diagnostic: diag))
        }
        for (idx, diag) in report.model.data.diagnostics.enumerated() {
            items.append(EvaluationDiagnosticItem(id: "model-\(idx)-\(diag.type)", source: "Model", diagnostic: diag))
        }
        return items
    }

    static func formatElapsed(_ value: UInt64?) -> String {
        value.map { String(format: "%.2f s", Double($0) / 1000) } ?? "—"
    }

    static func formatCount(_ count: UInt64) -> String {
        if count >= 1_000_000 {
            return String(format: "%.1fM", Double(count) / 1_000_000)
        }
        if count >= 1_000 {
            return String(format: "%.1fk", Double(count) / 1_000)
        }
        return "\(count)"
    }

    static func formatTokens(_ input: UInt64?, _ output: UInt64?) -> String {
        guard input != nil || output != nil else { return "—" }
        let inText = input.map(formatCount) ?? "—"
        let outText = output.map(formatCount) ?? "—"
        return "\(inText) / \(outText)"
    }

    static func buildAcceptanceSpecPayload(
        taskId: String,
        criteria: [RunScoreCriterionDraft]
    ) -> Result<[String: Any], RunScoreValidationError> {
        let trimmedTask = taskId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedTask.isEmpty else {
            return .failure(.emptyTaskId)
        }
        guard !criteria.isEmpty else {
            return .failure(.emptyCriteria)
        }
        var seenIDs = Set<String>()
        var encodedCriteria: [[String: Any]] = []
        for item in criteria {
            let id = item.criterionId.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !id.isEmpty else {
                return .failure(.emptyCriterionId)
            }
            guard seenIDs.insert(id).inserted else {
                return .failure(.duplicateCriterionId(id))
            }
            let value = item.kind == .outputContains
                ? item.value
                : item.value.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !value.isEmpty else {
                return .failure(.emptyCheckValue(id))
            }
            if item.kind == .outputRegex, (try? NSRegularExpression(pattern: value)) == nil {
                return .failure(.invalidRegex(id))
            }
            let check: [String: Any]
            switch item.kind {
            case .outputContains:
                check = ["type": "output_contains", "value": value]
            case .outputRegex:
                check = ["type": "output_regex", "pattern": value]
            case .toolSucceeded:
                check = ["type": "tool_succeeded", "name": value]
            }
            encodedCriteria.append([
                "id": id,
                "check": check,
                "weight": 1.0,
                "required": item.required,
            ])
        }
        return .success([
            "task_id": trimmedTask,
            "version": 1,
            "criteria": encodedCriteria,
        ])
    }

    static func presetCriteria(
        for run: EvaluationSnapshot.Run,
        preset: RunScorePreset
    ) -> [RunScoreCriterionDraft] {
        switch preset {
        case .finalAnswerContains:
            return [
                RunScoreCriterionDraft(
                    criterionId: "output-contains",
                    kind: .outputContains,
                    value: "",
                    required: true
                )
            ]
        case .allObservedTools:
            let names = Array(Set((run.snapshot.tools ?? []).map(\.name))).sorted()
            if names.isEmpty {
                return [
                    RunScoreCriterionDraft(
                        criterionId: "tool-1",
                        kind: .toolSucceeded,
                        value: "",
                        required: true
                    )
                ]
            }
            return names.enumerated().map { idx, name in
                RunScoreCriterionDraft(
                    criterionId: "tool-\(idx + 1)-\(name)",
                    kind: .toolSucceeded,
                    value: name,
                    required: true
                )
            }
        case .structuredOutputRegex:
            return [
                RunScoreCriterionDraft(
                    criterionId: "output-regex",
                    kind: .outputRegex,
                    value: #"\{[\s\S]*\}"#,
                    required: true
                )
            ]
        }
    }
}

enum RunScorePreset: String, CaseIterable, Identifiable, Equatable {
    case finalAnswerContains = "Output Marker"
    case allObservedTools = "All Observed Tools"
    case structuredOutputRegex = "JSON Regex"

    var id: String { rawValue }
}

enum RunScoreCheckKind: String, CaseIterable, Identifiable, Equatable {
    case outputContains = "output_contains"
    case outputRegex = "output_regex"
    case toolSucceeded = "tool_succeeded"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .outputContains: return "Output Contains"
        case .outputRegex: return "Output Regex"
        case .toolSucceeded: return "Tool Succeeded"
        }
    }

    var placeholder: String {
        switch self {
        case .outputContains: return "Expected substring in final answer"
        case .outputRegex: return "Regular expression pattern"
        case .toolSucceeded: return "Tool name (e.g. shell, write_file)"
        }
    }
}

struct RunScoreCriterionDraft: Identifiable, Equatable {
    let id: UUID
    var criterionId: String
    var kind: RunScoreCheckKind
    var value: String
    var required: Bool

    init(
        id: UUID = UUID(),
        criterionId: String,
        kind: RunScoreCheckKind = .outputContains,
        value: String = "",
        required: Bool = true
    ) {
        self.id = id
        self.criterionId = criterionId
        self.kind = kind
        self.value = value
        self.required = required
    }
}

enum RunScoreValidationError: Error, LocalizedError, Equatable {
    case emptyTaskId
    case emptyCriteria
    case emptyCriterionId
    case duplicateCriterionId(String)
    case emptyCheckValue(String)
    case invalidRegex(String)

    var errorDescription: String? {
        switch self {
        case .emptyTaskId:
            return "Task ID is required."
        case .emptyCriteria:
            return "Add at least one acceptance criterion."
        case .emptyCriterionId:
            return "Every criterion must have a non-empty ID."
        case .duplicateCriterionId(let id):
            return "Duplicate criterion ID: \(id)."
        case .emptyCheckValue(let id):
            return "Criterion '\(id)' requires a non-empty value."
        case .invalidRegex(let id):
            return "Criterion '\(id)' contains an invalid regular expression."
        }
    }
}
