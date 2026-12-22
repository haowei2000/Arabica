import Combine
import Foundation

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
    // A newer read or a write invalidates outstanding reads in this session.
    private var latestRead = UUID()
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
        guard supported, !isMutating, let session = sessionID, let request else { return }
        if silent {
            guard !isPolling, !isRequesting else { return }
        } else {
            guard !isRequesting else { return }
        }
        let scope = generation
        let read = UUID()
        latestRead = read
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
            guard generation == scope, latestRead == read, !Task.isCancelled else { return }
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
            guard generation == scope, latestRead == read, !Task.isCancelled else { return }
            self.error = "Could not read evaluation status. Retry or reconnect the workspace."
        }
    }
    func approvePolicy(policyId: String, version: UInt64) async {
        await performPolicyAction(action: .approve, policyId: policyId, version: version)
    }

    func rejectPolicy(policyId: String, version: UInt64) async {
        await performPolicyAction(action: .reject, policyId: policyId, version: version)
    }

    func activatePolicy(policyId: String, version: UInt64) async {
        await performPolicyAction(action: .activate, policyId: policyId, version: version)
    }

    func quickApplyPolicy(policyId: String, version: UInt64) async {
        await performPolicyAction(action: .quickApply, policyId: policyId, version: version)
    }

    func rollbackPolicy(policyId: String, targetVersion: UInt64? = nil) async {
        await performPolicyAction(action: .rollback, policyId: policyId, targetVersion: targetVersion)
    }

    func proposePolicy(policyId: String? = nil) async {
        await performPolicyAction(action: .propose, policyId: policyId)
    }

    @discardableResult
    func scoreRun(
        runId: String,
        taskId: String,
        criteria: [RunScoreCriterionDraft],
        scorer: String = "evidence-checks"
    ) async -> Bool {
        guard supportsScoring, !isMutating, sessionID != nil else { return false }
        let spec: [String: Any]
        switch EvaluationInspectorLogic.buildAcceptanceSpecPayload(taskId: taskId, criteria: criteria) {
        case .success(let payload):
            spec = payload
        case .failure(let validationError):
            self.error = validationError.localizedDescription
            return false
        }

        return await mutate("score run") { session, request, scope in
            let params: [String: Any] = [
                "sessionId": session,
                "runId": runId,
                "specification": spec,
                "scorer": scorer,
            ]
            let response = try await request("_arabica/evaluation/score", params)
            guard try self.accept(response, session: session, scope: scope) else { return false }
            self.message = "Scored run \(String(runId.prefix(8))) with \(criteria.count) \(criteria.count == 1 ? "criterion" : "criteria")."
            return true
        }
    }

    private func accept(_ response: [String: Any], session: String, scope: UUID) throws -> Bool {
        guard generation == scope, !Task.isCancelled else { return false }
        let next = try EvaluationSnapshot.decode(response, session: session)
        mergeSnapshot(next, for: session)
        queriedAt = Date()
        return true
    }

    @discardableResult
    private func mutate(
        _ action: String,
        _ operation: (String, Request, UUID) async throws -> Bool
    ) async -> Bool {
        guard supported, !isMutating, !Task.isCancelled, let session = sessionID, let request else { return false }
        let scope = generation
        latestRead = UUID()
        isMutating = true
        error = nil
        message = nil
        defer { if generation == scope { isMutating = false } }
        do {
            return try await operation(session, request, scope)
        } catch {
            guard generation == scope, !Task.isCancelled else { return false }
            self.error = "Failed to \(action): \(error.localizedDescription)"
            return false
        }
    }

    private enum PolicyAction: String {
        case approve, reject, activate, rollback, propose, quickApply
    }

    private func performPolicyAction(
        action: PolicyAction,
        policyId: String? = nil,
        version: UInt64? = nil,
        targetVersion: UInt64? = nil
    ) async {
        await mutate(action == .quickApply ? "apply policy" : "\(action.rawValue) policy") { session, request, scope in
            var params: [String: Any] = ["sessionId": session]
            if let policyId { params["policyId"] = policyId }
            if let version { params["version"] = version }
            if let targetVersion { params["targetVersion"] = targetVersion }
            let steps: [PolicyAction] = action == .quickApply ? [.approve, .activate] : [action]
            for step in steps {
                params["action"] = step.rawValue
                let response = try await request("_arabica/evaluation/policy/action", params)
                guard try self.accept(response, session: session, scope: scope) else { return false }
            }
            if action == .quickApply, let policyId, let version {
                self.message = "Policy \(policyId) v\(version) activated for new sessions."
            } else {
                self.message = "Policy \(action.rawValue) completed."
            }
            return true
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
