import Combine
import Foundation

struct EvaluationCapability: Equatable {
    static func supported(by result: [String: Any]) -> Bool {
        guard let meta = result["_meta"] as? [String: Any],
              let capability = meta["arabica.evaluation"] as? [String: Any] else { return false }
        return capability["schemaVersion"] as? Int == 1
            && capability["get"] as? String == "_arabica/evaluation/get"
            && capability["refresh"] as? String == "_arabica/evaluation/refresh"
    }

    static func supportsScoring(by result: [String: Any]) -> Bool {
        guard supported(by: result),
              let meta = result["_meta"] as? [String: Any],
              let capability = meta["arabica.evaluation"] as? [String: Any] else { return false }
        return capability["score"] as? String == "_arabica/evaluation/score"
    }
}

struct EvaluationSnapshot: Decodable, Equatable, Sendable {
    let schema_version: Int
    let session_id: String
    let workspace_id: String
    let worker_status: WorkerStatus?
    let refresh_accepted: Bool?
    let report: Report?
    let policies: [PolicyRecord]?

    struct PolicyRecord: Decodable, Equatable, Sendable, Identifiable {
        var id: String { "\(policy_id)-v\(version)" }
        let policy_id: String
        let version: UInt64
        let status: String
        let policy: PolicyDetails
        let reason: String
        let proposal: Proposal?
        let activated_at: String?

        struct PolicyDetails: Decodable, Equatable, Sendable {
            let default_model: String
            let after_tool_success: String?
            let after_tool_error: String?
            let recovery_model: String?
            let recovery_after_no_progress_steps: Int?
            let minimum_model_dwell_steps: Int?
            let tool_routes: [ToolRoute]?
        }

        struct ToolRoute: Decodable, Equatable, Sendable, Identifiable {
            let id: String
            let model: String
            let priority: Int?
        }
    }

    struct Proposal: Decodable, Equatable, Sendable {
        let proposal_id: String
        let base_policy_id: String
        let base_version: UInt64
        let candidate_version: UInt64
        let rationale: String
        let evidence: ProposalEvidence
    }

    struct ProposalEvidence: Decodable, Equatable, Sendable {
        let metric: String
        let observed_value: String
        let threshold: String
        let category: String?
        let source_fingerprint: String?
        let tool_name: String?
    }

    struct WorkerStatus: Decodable, Equatable, Sendable {
        let completed: UInt64
        let failed: UInt64
        let dropped: UInt64
    }
    struct Report: Decodable, Equatable, Sendable {
        let checkpoint: Checkpoint
        let context: Result
        let model: Result
        let runs: [Run]?
    }
    struct Run: Decodable, Equatable, Sendable, Identifiable {
        var id: String { snapshot.run_id }
        let snapshot: RunSnapshot
        let acceptance: Acceptance?
    }
    struct RunSnapshot: Decodable, Equatable, Sendable {
        let run_id: String
        let session_id: String
        let workspace_id: String
        let terminal_status: String
        let timing: Timing
        let tools: [ObservedTool]?
        let policy_fingerprints: [String]?
    }
    /// Mirrors the runtime's `ObservedTool`: a call that never finished
    /// has neither field.
    struct ObservedTool: Decodable, Equatable, Sendable, Identifiable {
        var id: String { call_id }
        let call_id: String
        let name: String
        let is_error: Bool?
        /// `succeeded`, `failed`, `cancelled`, or `unknown`.
        let runner_outcome: String?

        var failed: Bool {
            is_error == true || runner_outcome == "failed" || runner_outcome == "cancelled"
        }
    }
    struct Timing: Decodable, Equatable, Sendable {
        let queue_ms: UInt64?
        let wall_ms: UInt64?
        let approval_wait_ms: UInt64?
        let active_ms: UInt64?
        let first_response_ms: UInt64?
        let model_call_ms_total: UInt64
        let runner_ms_total: UInt64?
        let model_calls: UInt64
        let input_tokens: UInt64?
        let output_tokens: UInt64?
        let incomplete_tool_calls: UInt64?
        let usage_reported_calls: UInt64

        init(
            queue_ms: UInt64? = nil,
            wall_ms: UInt64? = nil,
            approval_wait_ms: UInt64? = nil,
            active_ms: UInt64? = nil,
            first_response_ms: UInt64? = nil,
            model_call_ms_total: UInt64,
            runner_ms_total: UInt64? = nil,
            model_calls: UInt64,
            input_tokens: UInt64? = nil,
            output_tokens: UInt64? = nil,
            incomplete_tool_calls: UInt64? = nil,
            usage_reported_calls: UInt64
        ) {
            self.queue_ms = queue_ms
            self.wall_ms = wall_ms
            self.approval_wait_ms = approval_wait_ms
            self.active_ms = active_ms
            self.first_response_ms = first_response_ms
            self.model_call_ms_total = model_call_ms_total
            self.runner_ms_total = runner_ms_total
            self.model_calls = model_calls
            self.input_tokens = input_tokens
            self.output_tokens = output_tokens
            self.incomplete_tool_calls = incomplete_tool_calls
            self.usage_reported_calls = usage_reported_calls
        }
    }
    struct Acceptance: Decodable, Equatable, Sendable {
        let task_id: String?
        let completion_bps: UInt32?
        let coverage_bps: UInt32?
        let verified_success: Bool?
        let results: [CriterionResult]
    }
    struct CriterionResult: Decodable, Equatable, Sendable, Identifiable {
        var id: String { criterion_id }
        let criterion_id: String
        let status: String
        let evidence: String?
    }
    struct Checkpoint: Decodable, Equatable, Sendable {
        let session_id: String
        let workspace_id: String
        let sequence: UInt64
    }
    struct Result: Decodable, Equatable, Sendable {
        let plugin: Plugin
        let evidence_fingerprint: String
        let data: Results
    }
    struct Plugin: Decodable, Equatable, Sendable {
        let id: String
        let version: UInt64
    }
    struct Results: Decodable, Equatable, Sendable {
        let groups: [Group]
        let diagnostics: [Diagnostic]
    }
    struct Diagnostic: Decodable, Equatable, Sendable {
        let type: String
        let found: UInt64?
        let required: UInt64?
        let runs: UInt64?
        var explanation: String {
            switch type {
            case "insufficient_samples": "Clustering needs \(required ?? 0) runs; \(found ?? 0) available."
            case "missing_behavior_evidence": "\(runs ?? 0) runs lack behavior evidence."
            case "missing_or_changing_model_registry": "\(runs ?? 0) runs were excluded because routing metadata was missing or changed."
            default: "Additional evaluation diagnostics are available in the CLI report."
            }
        }
    }
    struct Group: Decodable, Equatable, Sendable {
        let group_id: String
        let sample_runs: UInt64
        let routing_policy_fingerprint: String?
        let model_registry_fingerprint: String?
        let report: Metrics
    }
    struct Metrics: Decodable, Equatable, Sendable {
        let items: [String: [String: UInt64]]?
        let models: [String: [String: UInt64]]?
    }

    static func decode(_ result: [String: Any], session: String) throws -> Self {
        let snapshot = try JSONDecoder().decode(Self.self, from: JSONSerialization.data(withJSONObject: result))
        guard snapshot.schema_version == 1, snapshot.session_id == session,
              snapshot.report == nil || (snapshot.report?.checkpoint.session_id == session
                && snapshot.report?.checkpoint.workspace_id == snapshot.workspace_id),
              (snapshot.report?.runs ?? []).allSatisfy({
                  $0.snapshot.session_id == session && $0.snapshot.workspace_id == snapshot.workspace_id
              }) else { throw ACPError.invalidResponse }
        return snapshot
    }
}

@MainActor
final class EvaluationModel: ObservableObject {
    typealias Request = (String, [String: Any]) async throws -> [String: Any]
    @Published private(set) var supported = false
    @Published private(set) var supportsScoring = false
    @Published private(set) var sessionID: String?
    @Published private(set) var snapshot: EvaluationSnapshot?
    @Published private(set) var isRequesting = false
    @Published private(set) var isPolling = false
    @Published private(set) var isMutating = false
    @Published private(set) var message: String?
    @Published private(set) var error: String?
    @Published private(set) var queriedAt: Date?
    private var cache: [String: EvaluationSnapshot] = [:]
    private var generation = UUID()
    private var request: Request?

    func connect(supported: Bool, supportsScoring: Bool = true, request: @escaping Request) {
        reset()
        self.supported = supported
        self.supportsScoring = supported && supportsScoring
        self.request = request
    }
    func reset() {
        generation = UUID()
        supported = false
        supportsScoring = false
        request = nil
        cache = [:]
        select(nil)
    }
    func select(_ id: String?) {
        generation = UUID()
        sessionID = id
        snapshot = id.flatMap { cache[$0] }
        isRequesting = false
        isPolling = false
        isMutating = false
        error = nil
        message = nil
        queriedAt = nil
    }
    func dismissMessage() {
        message = nil
    }
    private func mergeSnapshot(_ next: EvaluationSnapshot, for session: String) {
        // An absent cache entry during worker activity must not erase a report.
        if next.report != nil || snapshot?.report == nil {
            snapshot = next
            cache[session] = next
        } else if let previous = snapshot {
            let merged = EvaluationSnapshot(
                schema_version: next.schema_version,
                session_id: next.session_id,
                workspace_id: next.workspace_id,
                worker_status: next.worker_status,
                refresh_accepted: next.refresh_accepted,
                report: previous.report,
                policies: next.policies ?? previous.policies
            )
            snapshot = merged
            cache[session] = merged
        }
    }
    func load(refresh: Bool = false, silent: Bool = false) async {
        guard supported, let session = sessionID, let request else { return }
        if silent {
            guard !isPolling, !isRequesting, !isMutating else { return }
        } else {
            guard !isRequesting else { return }
        }
        let scope = generation
        if silent {
            isPolling = true
        } else {
            isRequesting = true
            error = nil
        }
        defer {
            if generation == scope {
                if silent {
                    isPolling = false
                } else {
                    isRequesting = false
                }
            }
        }
        do {
            let response = try await request(refresh ? "_arabica/evaluation/refresh" : "_arabica/evaluation/get", ["sessionId": session])
            guard generation == scope, !Task.isCancelled else { return }
            let next = try EvaluationSnapshot.decode(response, session: session)
            mergeSnapshot(next, for: session)
            error = nil
            queriedAt = Date()
            if refresh {
                message = next.refresh_accepted == true
                    ? "Refresh queued. Cached results remain available."
                    : "Refresh was not queued. Try again shortly."
            }
        } catch {
            guard generation == scope, !Task.isCancelled else { return }
            self.error = "Could not read evaluation status. Retry or reconnect the workspace."
        }
    }
    func approvePolicy(policyId: String, version: UInt64) async {
        await performPolicyAction(action: "approve", policyId: policyId, version: version)
    }

    func rejectPolicy(policyId: String, version: UInt64) async {
        await performPolicyAction(action: "reject", policyId: policyId, version: version)
    }

    func activatePolicy(policyId: String, version: UInt64) async {
        await performPolicyAction(action: "activate", policyId: policyId, version: version)
    }

    func quickApplyPolicy(policyId: String, version: UInt64) async {
        await approvePolicy(policyId: policyId, version: version)
        guard error == nil else { return }
        await activatePolicy(policyId: policyId, version: version)
        if error == nil {
            message = "Policy \(policyId) v\(version) activated for new sessions."
        }
    }

    func rollbackPolicy(policyId: String, targetVersion: UInt64? = nil) async {
        await performPolicyAction(action: "rollback", policyId: policyId, targetVersion: targetVersion)
    }

    func proposePolicy(policyId: String? = nil) async {
        await performPolicyAction(action: "propose", policyId: policyId)
    }

    @discardableResult
    func scoreRun(
        runId: String,
        taskId: String,
        criteria: [RunScoreCriterionDraft],
        scorer: String = "evidence-checks"
    ) async -> Bool {
        guard supported, supportsScoring, !isMutating, let session = sessionID, let request else { return false }
        let spec: [String: Any]
        switch EvaluationInspectorLogic.buildAcceptanceSpecPayload(taskId: taskId, criteria: criteria) {
        case .success(let payload):
            spec = payload
        case .failure(let validationError):
            self.error = validationError.localizedDescription
            return false
        }

        let scope = generation
        isMutating = true
        error = nil
        defer { if generation == scope { isMutating = false } }
        do {
            let params: [String: Any] = [
                "sessionId": session,
                "runId": runId,
                "specification": spec,
                "scorer": scorer,
            ]
            let response = try await request("_arabica/evaluation/score", params)
            guard generation == scope, !Task.isCancelled else { return false }
            let next = try EvaluationSnapshot.decode(response, session: session)
            mergeSnapshot(next, for: session)
            queriedAt = Date()
            message = "Scored run \(String(runId.prefix(8))) with \(criteria.count) \(criteria.count == 1 ? "criterion" : "criteria")."
            return true
        } catch {
            guard generation == scope, !Task.isCancelled else { return false }
            self.error = "Failed to score run: \(error.localizedDescription)"
            return false
        }
    }

    private func performPolicyAction(
        action: String,
        policyId: String? = nil,
        version: UInt64? = nil,
        targetVersion: UInt64? = nil
    ) async {
        guard supported, !isMutating, let session = sessionID, let request else { return }
        let scope = generation
        isMutating = true
        error = nil
        defer { if generation == scope { isMutating = false } }
        do {
            var params: [String: Any] = ["sessionId": session, "action": action]
            if let policyId { params["policyId"] = policyId }
            if let version { params["version"] = version }
            if let targetVersion { params["targetVersion"] = targetVersion }
            let response = try await request("_arabica/evaluation/policy/action", params)
            guard generation == scope, !Task.isCancelled else { return }
            let next = try EvaluationSnapshot.decode(response, session: session)
            mergeSnapshot(next, for: session)
            queriedAt = Date()
            message = "Policy \(action) completed."
        } catch {
            guard generation == scope, !Task.isCancelled else { return }
            self.error = "Failed to \(action) policy: \(error.localizedDescription)"
        }
    }

    func poll() async {
        await load(refresh: false, silent: true)
        while !Task.isCancelled {
            do { try await Task.sleep(for: .seconds(5)) } catch { return }
            await load(refresh: false, silent: true)
        }
    }
}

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
