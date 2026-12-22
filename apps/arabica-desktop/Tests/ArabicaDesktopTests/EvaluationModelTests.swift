import XCTest
@testable import ArabicaDesktop

@MainActor
final class EvaluationModelTests: XCTestCase {
    private func view(_ session: String = "session", report: Bool = true, accepted: Bool? = nil) -> [String: Any] {
        let result: [String: Any] = ["plugin": ["id": "observational", "version": 1],
                                   "evidence_fingerprint": "evidence", "data": ["groups": [], "diagnostics": []]]
        var value: [String: Any] = ["schema_version": 1, "workspace_id": "workspace", "session_id": session,
            "worker_status": ["completed": 2, "failed": 0, "dropped": 0],
            "report": report ? ["checkpoint": ["session_id": session, "workspace_id": "workspace", "sequence": 42],
                               "context": result, "model": result] : NSNull()]
        if let accepted { value["refresh_accepted"] = accepted }
        return value
    }

    func testCapabilityRequiresSupportedVersionAndMethods() {
        XCTAssertFalse(EvaluationCapability.supported(by: [:]))
        let capability: [String: Any] = ["schemaVersion": 1, "get": "_arabica/evaluation/get", "refresh": "_arabica/evaluation/refresh"]
        XCTAssertTrue(EvaluationCapability.supported(by: ["_meta": ["arabica.evaluation": capability]]))
        var unsupported = capability
        unsupported["schemaVersion"] = 2
        XCTAssertFalse(EvaluationCapability.supported(by: ["_meta": ["arabica.evaluation": unsupported]]))
    }

    func testRejectsOtherSessionOrUnsupportedSchema() throws {
        XCTAssertThrowsError(try EvaluationSnapshot.decode(view("other"), session: "session"))
        var response = view()
        response["schema_version"] = 2
        XCTAssertThrowsError(try EvaluationSnapshot.decode(response, session: "session"))
        XCTAssertEqual(try EvaluationSnapshot.decode(view(), session: "session").report?.checkpoint.sequence, 42)
    }

    func testRunTimingAndUnknownAcceptanceDecodeWithoutInventingSuccess() throws {
        var response = view()
        var report = response["report"] as! [String: Any]
        var snapshot: [String: Any] = ["run_id": "run", "session_id": "session", "workspace_id": "workspace",
            "terminal_status": "completed", "timing": ["wall_ms": 2000, "approval_wait_ms": 500, "active_ms": 1500,
                "model_call_ms_total": 900, "model_calls": 2, "usage_reported_calls": 1]]
        report["runs"] = [["snapshot": snapshot, "acceptance": ["coverage_bps": 0, "results": []]]]
        response["report"] = report
        let decoded = try EvaluationSnapshot.decode(response, session: "session").report!.runs!.first!
        XCTAssertEqual(decoded.snapshot.timing.active_ms, 1500)
        XCTAssertNil(decoded.snapshot.timing.runner_ms_total)
        XCTAssertNil(decoded.acceptance?.verified_success)
        snapshot["session_id"] = "other"
        report["runs"] = [["snapshot": snapshot]]
        response["report"] = report
        XCTAssertThrowsError(try EvaluationSnapshot.decode(response, session: "session"))
    }

    func testObservedToolsDecodeInTheRuntimeShape() throws {
        var response = view()
        var report = response["report"] as! [String: Any]
        let snapshot: [String: Any] = ["run_id": "run", "session_id": "session", "workspace_id": "workspace",
            "terminal_status": "completed", "timing": ["model_call_ms_total": 900, "model_calls": 2, "usage_reported_calls": 1],
            "tools": [
                ["call_id": "a", "name": "list_dir", "is_error": false, "runner_outcome": "succeeded"],
                ["call_id": "b", "name": "shell", "is_error": true, "runner_outcome": "succeeded"],
                ["call_id": "c", "name": "write_file", "runner_outcome": "cancelled"],
                ["call_id": "d", "name": "grep"],
            ]]
        report["runs"] = [["snapshot": snapshot]]
        response["report"] = report
        let tools = try EvaluationSnapshot.decode(response, session: "session").report!.runs!.first!.snapshot.tools!
        XCTAssertEqual(tools.map(\.failed), [false, true, true, false])
    }

    func testRefreshAcceptanceRetainsCachedReportWhenWorkerReturnsNoReport() async {
        let model = EvaluationModel()
        var requests: [String] = []
        model.connect(supported: true) { method, params in
            requests.append(method)
            XCTAssertEqual(params["sessionId"] as? String, "session")
            return self.view(report: requests.count == 1, accepted: method.hasSuffix("refresh") ? true : nil)
        }
        model.select("session")
        await model.load()
        await model.load(refresh: true)
        XCTAssertEqual(requests, ["_arabica/evaluation/get", "_arabica/evaluation/refresh"])
        XCTAssertEqual(model.snapshot?.report?.checkpoint.sequence, 42)
        XCTAssertEqual(model.message, "Refresh queued. Cached results remain available.")
        XCTAssertFalse(model.isRequesting)
    }

    func testLateResponseCannotReplaceSelectedSession() async {
        let model = EvaluationModel()
        var pending: CheckedContinuation<[String: Any], Error>?
        model.connect(supported: true) { _, _ in
            try await withCheckedThrowingContinuation { pending = $0 }
        }
        model.select("session")
        let query = Task { await model.load() }
        while pending == nil { await Task.yield() }
        model.select("other")
        pending?.resume(returning: view())
        await query.value
        XCTAssertEqual(model.sessionID, "other")
        XCTAssertNil(model.snapshot)
        XCTAssertFalse(model.isRequesting)
    }

    func testReconnectDiscardsOldResponseEvenForSameSessionID() async {
        let model = EvaluationModel()
        var pending: CheckedContinuation<[String: Any], Error>?
        model.connect(supported: true) { _, _ in try await withCheckedThrowingContinuation { pending = $0 } }
        model.select("session")
        let query = Task { await model.load() }
        while pending == nil { await Task.yield() }
        model.reset()
        model.connect(supported: true) { _, _ in self.view(report: false) }
        model.select("session")
        pending?.resume(returning: view())
        await query.value
        XCTAssertNil(model.snapshot)
    }

    func testQueryFailureAndRejectedRefreshDoNotEraseReport() async {
        let model = EvaluationModel()
        var calls = 0
        model.connect(supported: true) { _, _ in
            calls += 1
            if calls == 3 { throw ACPError.remote("private detail") }
            return self.view(accepted: calls == 2 ? false : nil)
        }
        model.select("session")
        await model.load()
        await model.load(refresh: true)
        XCTAssertEqual(model.message, "Refresh was not queued. Try again shortly.")
        await model.load()
        XCTAssertEqual(model.snapshot?.report?.checkpoint.sequence, 42)
        XCTAssertNotNil(model.error)
        XCTAssertFalse(model.error?.contains("private detail") ?? true)
        model.select("other")
        XCTAssertNil(model.snapshot)
        model.select("session")
        XCTAssertEqual(model.snapshot?.report?.checkpoint.sequence, 42)
    }

    func testUnsupportedAgentDoesNotSendExtensionRequests() async {
        let model = EvaluationModel()
        model.connect(supported: false) { _, _ in XCTFail("unexpected request"); return [:] }
        model.select("session")
        await model.load(refresh: true)
        XCTAssertFalse(model.isRequesting)
        XCTAssertNil(model.snapshot)
    }

    func testPolicyLifecycleDecodesWithProposalAndActivatedAt() throws {
        var response = view()
        response["policies"] = [
            [
                "policy_id": "default",
                "version": 2,
                "status": "active",
                "policy": [
                    "default_model": "claude-3-7-sonnet",
                    "after_tool_success": "claude-3-5-haiku",
                    "after_tool_error": "claude-3-7-sonnet",
                    "recovery_model": "claude-3-7-sonnet",
                    "recovery_after_no_progress_steps": 3,
                    "minimum_model_dwell_steps": 1,
                    "tool_routes": [
                        ["id": "bash", "model": "claude-3-7-sonnet", "priority": 10]
                    ]
                ],
                "reason": "Activated after review",
                "proposal": [
                    "proposal_id": "prop-1",
                    "base_policy_id": "default",
                    "base_version": 1,
                    "candidate_version": 2,
                    "rationale": "High tool failure rate on bash",
                    "evidence": [
                        "metric": "tool_failure_rate",
                        "observed_value": "0.35",
                        "threshold": "0.20",
                        "category": "error",
                        "source_fingerprint": "fp-1",
                        "tool_name": "bash"
                    ]
                ],
                "activated_at": "2026-10-21T12:00:00Z"
            ]
        ]
        let decoded = try EvaluationSnapshot.decode(response, session: "session")
        XCTAssertEqual(decoded.policies?.count, 1)
        let policy = decoded.policies!.first!
        XCTAssertEqual(policy.policy_id, "default")
        XCTAssertEqual(policy.version, 2)
        XCTAssertEqual(policy.status, "active")
        XCTAssertEqual(policy.policy.default_model, "claude-3-7-sonnet")
        XCTAssertEqual(policy.policy.tool_routes?.count, 1)
        XCTAssertEqual(policy.policy.tool_routes?.first?.id, "bash")
        XCTAssertEqual(policy.activated_at, "2026-10-21T12:00:00Z")
        XCTAssertEqual(policy.proposal?.proposal_id, "prop-1")
        XCTAssertEqual(policy.proposal?.evidence.tool_name, "bash")
    }

    func testPolicyActionsDispatchCorrectRPCAndParameters() async {
        let model = EvaluationModel()
        var dispatchedMethods: [String] = []
        var dispatchedParams: [[String: Any]] = []

        model.connect(supported: true) { method, params in
            dispatchedMethods.append(method)
            dispatchedParams.append(params)
            return self.view()
        }
        model.select("session")

        await model.approvePolicy(policyId: "default", version: 2)
        XCTAssertEqual(dispatchedMethods.last, "_arabica/evaluation/policy/action")
        XCTAssertEqual(dispatchedParams.last?["action"] as? String, "approve")
        XCTAssertEqual(dispatchedParams.last?["policyId"] as? String, "default")
        XCTAssertEqual(dispatchedParams.last?["version"] as? UInt64, 2)
        XCTAssertEqual(model.message, "Policy approve completed.")

        await model.activatePolicy(policyId: "default", version: 2)
        XCTAssertEqual(dispatchedParams.last?["action"] as? String, "activate")
        XCTAssertEqual(model.message, "Policy activate completed.")

        await model.rollbackPolicy(policyId: "default", targetVersion: 1)
        XCTAssertEqual(dispatchedParams.last?["action"] as? String, "rollback")
        XCTAssertEqual(dispatchedParams.last?["targetVersion"] as? UInt64, 1)
        XCTAssertEqual(model.message, "Policy rollback completed.")

        await model.proposePolicy(policyId: "default")
        XCTAssertEqual(dispatchedParams.last?["action"] as? String, "propose")
        XCTAssertEqual(dispatchedParams.last?["policyId"] as? String, "default")
        XCTAssertEqual(model.message, "Policy propose completed.")

        await model.quickApplyPolicy(policyId: "default", version: 3)
        XCTAssertEqual(dispatchedParams[dispatchedParams.count - 2]["action"] as? String, "approve")
        XCTAssertEqual(dispatchedParams.last?["action"] as? String, "activate")
        XCTAssertEqual(model.message, "Policy default v3 activated for new sessions.")
    }

    func testRunSelectionClearActuallyDeselectsAllRuns() {
        var selection: EvaluationRunSelection = .all
        XCTAssertTrue(selection.isSelected("run-1"))
        XCTAssertTrue(selection.isSelected("run-2"))

        selection.clear()
        XCTAssertFalse(selection.isSelected("run-1"))
        XCTAssertFalse(selection.isSelected("run-2"))

        selection.toggle("run-1", among: ["run-1", "run-2"])
        XCTAssertTrue(selection.isSelected("run-1"))
        XCTAssertFalse(selection.isSelected("run-2"))

        selection.selectAll()
        XCTAssertTrue(selection.isSelected("run-1"))
        XCTAssertTrue(selection.isSelected("run-2"))

        selection.toggle("run-1", among: ["run-1", "run-2"])
        XCTAssertFalse(selection.isSelected("run-1"))
        XCTAssertTrue(selection.isSelected("run-2"))
    }

    func testUnverifiedRunsReportUnverifiedScoreAndPreserveMissingDurations() {
        let unverifiedRun = EvaluationSnapshot.Run(
            snapshot: .init(
                run_id: "r1",
                session_id: "session",
                workspace_id: "workspace",
                terminal_status: "completed",
                timing: .init(
                    queue_ms: nil,
                    wall_ms: nil,
                    approval_wait_ms: nil,
                    active_ms: nil,
                    model_call_ms_total: 100,
                    runner_ms_total: nil,
                    model_calls: 1,
                    usage_reported_calls: 1
                ),
                tools: nil,
                policy_fingerprints: ["fp-aaa111222333"]
            ),
            acceptance: nil
        )
        let metrics = EvaluationInspectorLogic.computeAggregateMetrics(runs: [unverifiedRun])
        XCTAssertEqual(metrics.scoreState, .unverified)
        XCTAssertEqual(metrics.completedRuns, 1)
        XCTAssertEqual(metrics.scoredRuns, 0)
        XCTAssertNil(metrics.totalWallMs)
        XCTAssertNil(metrics.totalActiveMs)
        XCTAssertNil(metrics.totalApprovalWaitMs)
        XCTAssertEqual(EvaluationInspectorLogic.formatElapsed(nil), "—")
        XCTAssertEqual(EvaluationInspectorLogic.formatElapsed(1250), "1.25 s")

        let scoredRun = EvaluationSnapshot.Run(
            snapshot: .init(
                run_id: "r2",
                session_id: "session",
                workspace_id: "workspace",
                terminal_status: "completed",
                timing: .init(
                    queue_ms: nil,
                    wall_ms: 2000,
                    approval_wait_ms: 500,
                    active_ms: 1500,
                    model_call_ms_total: 800,
                    runner_ms_total: nil,
                    model_calls: 2,
                    usage_reported_calls: 2
                ),
                tools: nil,
                policy_fingerprints: ["fp-bbb444555666"]
            ),
            acceptance: .init(task_id: "t1", completion_bps: 10000, coverage_bps: 10000, verified_success: true, results: [])
        )
        let mixed = EvaluationInspectorLogic.computeAggregateMetrics(runs: [unverifiedRun, scoredRun])
        XCTAssertEqual(mixed.scoreState, .scored(rate: 1.0))
        XCTAssertEqual(mixed.scoredRuns, 1)
        XCTAssertEqual(mixed.passedRuns, 1)
        XCTAssertEqual(mixed.totalWallMs, 2000)
        XCTAssertEqual(mixed.totalActiveMs, 1500)
        XCTAssertEqual(mixed.totalApprovalWaitMs, 500)
    }

    func testPolicyFingerprintFilterMatchesExactFingerprints() {
        let timing = EvaluationSnapshot.Timing(
            queue_ms: nil, wall_ms: 100, approval_wait_ms: nil, active_ms: 100,
            model_call_ms_total: 50, runner_ms_total: nil, model_calls: 1, usage_reported_calls: 1
        )
        let r1 = EvaluationSnapshot.Run(
            snapshot: .init(
                run_id: "r1", session_id: "s", workspace_id: "w", terminal_status: "completed",
                timing: timing, tools: nil, policy_fingerprints: ["abcdef0123456789"]
            ),
            acceptance: nil
        )
        let r2 = EvaluationSnapshot.Run(
            snapshot: .init(
                run_id: "r2", session_id: "s", workspace_id: "w", terminal_status: "completed",
                timing: timing, tools: nil, policy_fingerprints: ["fedcba9876543210"]
            ),
            acceptance: nil
        )
        let available = EvaluationInspectorLogic.availablePolicyFingerprints(from: [r1, r2])
        XCTAssertEqual(available, ["abcdef0123456789", "fedcba9876543210"])
        XCTAssertEqual(EvaluationInspectorLogic.filterRuns([r1, r2], policyFilter: "all").map(\.id), ["r1", "r2"])
        XCTAssertEqual(EvaluationInspectorLogic.filterRuns([r1, r2], policyFilter: "abcdef0123456789").map(\.id), ["r1"])
    }

    func testRollbackTargetSelectsHighestPreviousVersionOfSamePolicy() {
        let details = EvaluationSnapshot.PolicyRecord.PolicyDetails(
            default_model: "m1", after_tool_success: nil, after_tool_error: nil,
            recovery_model: nil, recovery_after_no_progress_steps: nil,
            minimum_model_dwell_steps: nil, tool_routes: nil
        )
        let active = EvaluationSnapshot.PolicyRecord(
            policy_id: "default", version: 4, status: "active", policy: details,
            reason: "", proposal: nil, activated_at: nil
        )
        let policies = [
            EvaluationSnapshot.PolicyRecord(policy_id: "default", version: 1, status: "retired", policy: details, reason: "", proposal: nil, activated_at: nil),
            EvaluationSnapshot.PolicyRecord(policy_id: "other", version: 3, status: "retired", policy: details, reason: "", proposal: nil, activated_at: nil),
            EvaluationSnapshot.PolicyRecord(policy_id: "default", version: 2, status: "retired", policy: details, reason: "", proposal: nil, activated_at: nil),
            EvaluationSnapshot.PolicyRecord(policy_id: "default", version: 3, status: "rejected", policy: details, reason: "", proposal: nil, activated_at: nil),
            active,
        ]
        let target = EvaluationInspectorLogic.rollbackTarget(for: active, in: policies)
        XCTAssertEqual(target?.policy_id, "default")
        XCTAssertEqual(target?.version, 2)
    }

    func testQuickApplyFailureDoesNotOverwriteMessageAndActionPreservesCachedReport() async {
        let model = EvaluationModel()
        var call = 0
        model.connect(supported: true) { method, params in
            call += 1
            if method == "_arabica/evaluation/get" {
                return self.view(report: true)
            }
            if params["action"] as? String == "approve" {
                return self.view(report: false)
            }
            throw ACPError.remote("activate failed")
        }
        model.select("session")
        await model.load()
        XCTAssertEqual(model.snapshot?.report?.checkpoint.sequence, 42)

        await model.quickApplyPolicy(policyId: "default", version: 2)
        XCTAssertEqual(model.snapshot?.report?.checkpoint.sequence, 42)
        XCTAssertNotNil(model.error)
        XCTAssertNotEqual(model.message, "Policy default v2 activated for new sessions.")

        model.dismissMessage()
        XCTAssertNil(model.message)
    }

    func testCancelledApprovalDoesNotActivateOrPublishSuccess() async {
        let model = EvaluationModel()
        var actions: [String] = []
        model.connect(supported: true) { _, params in
            actions.append(params["action"] as! String)
            withUnsafeCurrentTask { $0?.cancel() }
            return self.view()
        }
        model.select("session")
        let operation = Task { await model.quickApplyPolicy(policyId: "default", version: 3) }
        await operation.value
        XCTAssertEqual(actions, ["approve"])
        XCTAssertNil(model.message)
        XCTAssertFalse(model.isMutating)
    }

    func testQuickApplyStopsWhenApprovalChangesSession() async {
        let model = EvaluationModel()
        var actions: [String] = []
        model.connect(supported: true) { _, params in
            actions.append(params["action"] as! String)
            model.select("other")
            return self.view()
        }
        model.select("session")
        await model.quickApplyPolicy(policyId: "default", version: 3)
        XCTAssertEqual(actions, ["approve"])
        XCTAssertNil(model.message)
        XCTAssertNil(model.snapshot)
    }

    func testSilentPollingDoesNotBlockConcurrentPolicyAction() async {
        let model = EvaluationModel()
        var pollContinuation: CheckedContinuation<[String: Any], Error>?
        var actionCalled = false

        model.connect(supported: true) { method, _ in
            if method == "_arabica/evaluation/get" {
                return try await withCheckedThrowingContinuation { pollContinuation = $0 }
            }
            actionCalled = true
            return self.view(report: true)
        }
        model.select("session")

        let pollTask = Task { await model.load(refresh: false, silent: true) }
        while pollContinuation == nil { await Task.yield() }

        XCTAssertTrue(model.isPolling)
        XCTAssertFalse(model.isRequesting)
        XCTAssertFalse(model.isMutating)

        await model.approvePolicy(policyId: "default", version: 2)
        XCTAssertTrue(actionCalled)
        XCTAssertFalse(model.isMutating)

        var old = view()
        var report = old["report"] as! [String: Any]
        report["checkpoint"] = ["session_id": "session", "workspace_id": "workspace", "sequence": 41]
        old["report"] = report
        pollContinuation?.resume(returning: old)
        await pollTask.value
        XCTAssertEqual(model.snapshot?.report?.checkpoint.sequence, 42)
        XCTAssertFalse(model.isPolling)
    }

    func testTokenFormattingDiagnosticsAndMultiplePendingProposals() throws {
        XCTAssertEqual(EvaluationInspectorLogic.formatTokens(nil, nil), "—")
        XCTAssertEqual(EvaluationInspectorLogic.formatTokens(850, 120), "850 / 120")
        XCTAssertEqual(EvaluationInspectorLogic.formatTokens(12_400, 1_500_000), "12.4k / 1.5M")

        var response = view()
        var report = response["report"] as! [String: Any]
        report["context"] = [
            "plugin": ["id": "behavior-clusters", "version": 1],
            "evidence_fingerprint": "ev1",
            "data": [
                "groups": [],
                "diagnostics": [["type": "insufficient_samples", "found": 3, "required": 12]]
            ]
        ]
        report["model"] = [
            "plugin": ["id": "observational", "version": 1],
            "evidence_fingerprint": "ev2",
            "data": [
                "groups": [],
                "diagnostics": [["type": "missing_or_changing_model_registry", "runs": 2]]
            ]
        ]
        report["runs"] = [[
            "snapshot": [
                "run_id": "run-tok",
                "session_id": "session",
                "workspace_id": "workspace",
                "terminal_status": "completed",
                "timing": [
                    "wall_ms": 1200,
                    "active_ms": 1000,
                    "first_response_ms": 320,
                    "model_call_ms_total": 900,
                    "model_calls": 3,
                    "input_tokens": 2400,
                    "output_tokens": 600,
                    "usage_reported_calls": 3
                ]
            ]
        ]]
        response["report"] = report
        let decoded = try EvaluationSnapshot.decode(response, session: "session")
        let diags = EvaluationInspectorLogic.allDiagnostics(from: decoded.report)
        XCTAssertEqual(diags.count, 2)
        XCTAssertEqual(diags[0].source, "Context")
        XCTAssertEqual(diags[1].source, "Model")

        let agg = EvaluationInspectorLogic.computeAggregateMetrics(runs: decoded.report?.runs ?? [])
        XCTAssertEqual(agg.totalModelCalls, 3)
        XCTAssertEqual(agg.totalUsageReportedCalls, 3)
        XCTAssertEqual(agg.totalInputTokens, 2400)
        XCTAssertEqual(agg.totalOutputTokens, 600)

        let details = EvaluationSnapshot.PolicyRecord.PolicyDetails(
            default_model: "m1", after_tool_success: nil, after_tool_error: nil,
            recovery_model: nil, recovery_after_no_progress_steps: nil,
            minimum_model_dwell_steps: nil, tool_routes: nil
        )
        let pending = EvaluationInspectorLogic.pendingProposals(from: [
            .init(policy_id: "default", version: 1, status: "active", policy: details, reason: "", proposal: nil, activated_at: nil),
            .init(policy_id: "default", version: 2, status: "candidate", policy: details, reason: "", proposal: nil, activated_at: nil),
            .init(policy_id: "default", version: 3, status: "evaluated", policy: details, reason: "", proposal: nil, activated_at: nil),
            .init(policy_id: "default", version: 4, status: "rejected", policy: details, reason: "", proposal: nil, activated_at: nil),
        ])
        XCTAssertEqual(pending.map(\.version), [3, 2])
    }

    func testBuildAcceptanceSpecPayloadValidationAndScoreRunRPC() async {
        let emptyTask = EvaluationInspectorLogic.buildAcceptanceSpecPayload(taskId: "  ", criteria: [])
        XCTAssertEqual(emptyTask.error, .emptyTaskId)

        let dupCriteria = [
            RunScoreCriterionDraft(criterionId: "c1", kind: .outputContains, value: "ok", required: true),
            RunScoreCriterionDraft(criterionId: "c1", kind: .toolSucceeded, value: "shell", required: false),
        ]
        XCTAssertEqual(
            EvaluationInspectorLogic.buildAcceptanceSpecPayload(taskId: "t1", criteria: dupCriteria).error,
            .duplicateCriterionId("c1")
        )

        let badRegex = [
            RunScoreCriterionDraft(criterionId: "r1", kind: .outputRegex, value: "[unclosed", required: true)
        ]
        XCTAssertEqual(
            EvaluationInspectorLogic.buildAcceptanceSpecPayload(taskId: "t1", criteria: badRegex).error,
            .invalidRegex("r1")
        )

        let model = EvaluationModel()
        var capturedMethod: String?
        var capturedParams: [String: Any]?
        model.connect(supported: true) { method, params in
            capturedMethod = method
            capturedParams = params
            return self.view(report: true)
        }
        model.select("session")
        let validCriteria = [
            RunScoreCriterionDraft(criterionId: "has-answer", kind: .outputContains, value: "done", required: true),
            RunScoreCriterionDraft(criterionId: "tool-ok", kind: .toolSucceeded, value: "shell", required: false),
        ]
        let ok = await model.scoreRun(runId: "run-12345678", taskId: "task-1", criteria: validCriteria)
        XCTAssertTrue(ok)
        XCTAssertEqual(capturedMethod, "_arabica/evaluation/score")
        XCTAssertEqual(capturedParams?["runId"] as? String, "run-12345678")
        XCTAssertEqual(capturedParams?["scorer"] as? String, "evidence-checks")
        XCTAssertEqual(model.message, "Scored run run-1234 with 2 criteria.")

        let capWithScore: [String: Any] = [
            "_meta": [
                "arabica.evaluation": [
                    "schemaVersion": 1,
                    "get": "_arabica/evaluation/get",
                    "refresh": "_arabica/evaluation/refresh",
                    "score": "_arabica/evaluation/score",
                ]
            ]
        ]
        XCTAssertTrue(EvaluationCapability.supportsScoring(by: capWithScore))
        XCTAssertFalse(EvaluationCapability.supportsScoring(by: [:]))

        let unsupportedModel = EvaluationModel()
        unsupportedModel.connect(supported: true, supportsScoring: false) { _, _ in
            XCTFail("score should not be sent when scoring capability is absent")
            return [:]
        }
        unsupportedModel.select("session")
        let blocked = await unsupportedModel.scoreRun(runId: "r1", taskId: "t1", criteria: validCriteria)
        XCTAssertFalse(blocked)

        let runWithTools = EvaluationSnapshot.Run(
            snapshot: .init(
                run_id: "r-tools", session_id: "session", workspace_id: "workspace",
                terminal_status: "completed",
                timing: .init(model_call_ms_total: 100, model_calls: 1, usage_reported_calls: 1),
                tools: [
                    .init(call_id: "1", name: "shell", is_error: false, runner_outcome: "succeeded"),
                    .init(call_id: "2", name: "write_file", is_error: false, runner_outcome: "succeeded"),
                    .init(call_id: "3", name: "shell", is_error: false, runner_outcome: "succeeded"),
                ],
                policy_fingerprints: nil
            ),
            acceptance: nil
        )
        let toolPresets = EvaluationInspectorLogic.presetCriteria(for: runWithTools, preset: .allObservedTools)
        XCTAssertEqual(toolPresets.map(\.value), ["shell", "write_file"])
        XCTAssertTrue(toolPresets.allSatisfy { $0.kind == .toolSucceeded })
    }
}

private extension Result {
    var error: Failure? {
        if case .failure(let err) = self { return err }
        return nil
    }
}
