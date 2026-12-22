//! Typed ACP extensions consumed by desktop/editor clients. No session lock.

use agent_client_protocol::schema::v1::SessionId;
use agent_client_protocol::{Error, JsonRpcMessage, JsonRpcRequest, UntypedMessage};
use serde::{Deserialize, Serialize};

macro_rules! request {
    ($name:ident, $method:literal) => {
        #[derive(Clone, Debug, Serialize, Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        pub(super) struct $name {
            pub session_id: SessionId,
        }
        impl JsonRpcMessage for $name {
            fn matches_method(method: &str) -> bool {
                method == $method
            }
            fn method(&self) -> &str {
                $method
            }
            fn to_untyped_message(&self) -> Result<UntypedMessage, Error> {
                UntypedMessage::new($method, self)
            }
            fn parse_message(method: &str, params: &impl Serialize) -> Result<Self, Error> {
                if !Self::matches_method(method) {
                    return Err(Error::method_not_found());
                }
                let value = serde_json::to_value(params).map_err(|_| Error::invalid_params())?;
                serde_json::from_value(value).map_err(|_| Error::invalid_params())
            }
        }
        impl JsonRpcRequest for $name {
            type Response = serde_json::Value;
        }
    };
}
request!(GetEvaluationRequest, "_arabica/evaluation/get");
request!(RefreshEvaluationRequest, "_arabica/evaluation/refresh");

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum PolicyAction {
    Propose,
    Approve,
    Reject,
    Activate,
    Rollback,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PolicyActionRequest {
    pub session_id: SessionId,
    pub action: PolicyAction,
    pub policy_id: Option<String>,
    pub version: Option<u64>,
    pub target_version: Option<u64>,
}

impl JsonRpcMessage for PolicyActionRequest {
    fn matches_method(method: &str) -> bool {
        method == "_arabica/evaluation/policy/action"
    }
    fn method(&self) -> &str {
        "_arabica/evaluation/policy/action"
    }
    fn to_untyped_message(&self) -> Result<UntypedMessage, Error> {
        UntypedMessage::new("_arabica/evaluation/policy/action", self)
    }
    fn parse_message(method: &str, params: &impl Serialize) -> Result<Self, Error> {
        if !Self::matches_method(method) {
            return Err(Error::method_not_found());
        }
        let value = serde_json::to_value(params).map_err(|_| Error::invalid_params())?;
        serde_json::from_value(value).map_err(|_| Error::invalid_params())
    }
}

impl JsonRpcRequest for PolicyActionRequest {
    type Response = serde_json::Value;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ScoreRunRequest {
    pub session_id: SessionId,
    pub run_id: String,
    pub specification: arabica_runtime::AcceptanceSpec,
    #[serde(default)]
    pub scorer: Option<String>,
}

impl JsonRpcMessage for ScoreRunRequest {
    fn matches_method(method: &str) -> bool {
        method == "_arabica/evaluation/score"
    }
    fn method(&self) -> &str {
        "_arabica/evaluation/score"
    }
    fn to_untyped_message(&self) -> Result<UntypedMessage, Error> {
        UntypedMessage::new("_arabica/evaluation/score", self)
    }
    fn parse_message(method: &str, params: &impl Serialize) -> Result<Self, Error> {
        if !Self::matches_method(method) {
            return Err(Error::method_not_found());
        }
        let value = serde_json::to_value(params).map_err(|_| Error::invalid_params())?;
        serde_json::from_value(value).map_err(|_| Error::invalid_params())
    }
}

impl JsonRpcRequest for ScoreRunRequest {
    type Response = serde_json::Value;
}

pub(super) fn query(
    state: &super::AcpState,
    session: &SessionId,
    refresh: bool,
) -> Result<serde_json::Value, Error> {
    let entry = state
        .entry(session)
        .ok_or_else(|| Error::invalid_params().data("unknown session"))?;
    let view = crate::evaluation::view(
        &state.arabica_home,
        crate::host::workspace_id_for(&entry.cwd),
        entry.arabica_session_id.clone(),
        refresh,
    );
    serde_json::to_value(view).map_err(|_| Error::internal_error())
}

pub(super) fn policy_action(
    state: &super::AcpState,
    req: &PolicyActionRequest,
) -> Result<serde_json::Value, Error> {
    let entry = state
        .entry(&req.session_id)
        .ok_or_else(|| Error::invalid_params().data("unknown session"))?;
    let home = &state.arabica_home;
    let mut db = arabica_adapters::SqliteEvaluationStore::open(&home.join("evaluation.sqlite3"))
        .map_err(|e| Error::internal_error().data(e.to_string()))?;
    let policy_id = || {
        req.policy_id
            .as_deref()
            .ok_or_else(|| Error::invalid_params().data("missing policyId"))
    };
    let version = || {
        req.version
            .ok_or_else(|| Error::invalid_params().data("missing version"))
    };

    match req.action {
        PolicyAction::Approve => db.approve_policy(policy_id()?, version()?),
        PolicyAction::Reject => db.reject_policy(policy_id()?, version()?),
        PolicyAction::Activate => db.activate_policy_version(policy_id()?, version()?),
        PolicyAction::Rollback => db.rollback_policy(policy_id()?, req.target_version),
        PolicyAction::Propose => {
            crate::evaluation::propose_policies(
                &mut db,
                home,
                &entry.cwd,
                Some(entry.arabica_session_id.0.clone()),
                req.policy_id.clone(),
                Some(crate::host::workspace_id_for(&entry.cwd).0),
            )
            .map_err(|e| Error::internal_error().data(e.to_string()))?;
            return query(state, &req.session_id, false);
        }
    }
    .map_err(|e| Error::internal_error().data(e.to_string()))?;
    query(state, &req.session_id, false)
}

pub(super) fn score_run(
    state: &super::AcpState,
    req: &ScoreRunRequest,
) -> Result<serde_json::Value, Error> {
    let entry = state
        .entry(&req.session_id)
        .ok_or_else(|| Error::invalid_params().data("unknown session"))?;
    if req.run_id.trim().is_empty() {
        return Err(Error::invalid_params().data("missing runId"));
    }
    req.specification
        .validate()
        .map_err(|e| Error::invalid_params().data(e.to_string()))?;

    let workspace = crate::host::workspace_id_for(&entry.cwd);
    let scorer = req.scorer.as_deref().unwrap_or("evidence-checks");
    let scored = crate::evaluation::score_session_run(
        &state.arabica_home,
        &workspace,
        &entry.arabica_session_id,
        &req.run_id,
        &req.specification,
        scorer,
    )
    .map_err(|e| Error::invalid_params().data(e.to_string()))?;

    let mut view = crate::evaluation::view(
        &state.arabica_home,
        workspace,
        entry.arabica_session_id.clone(),
        true,
    );
    if let Some(report) = view.report.as_mut() {
        if let Some(existing) = report
            .runs
            .iter_mut()
            .find(|run| run.snapshot.run_id == scored.snapshot.run_id)
        {
            *existing = scored;
        } else {
            report.runs.push(scored);
        }
    }
    serde_json::to_value(view).map_err(|_| Error::internal_error())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn score_run_request_parses_acceptance_spec_payload() {
        let payload = serde_json::json!({
            "sessionId": "session-1",
            "runId": "run-1",
            "specification": {
                "task_id": "check-output",
                "version": 1,
                "criteria": [
                    {
                        "id": "has-marker",
                        "check": { "type": "output_contains", "value": "done" },
                        "required": true
                    }
                ]
            }
        });
        let req = ScoreRunRequest::parse_message("_arabica/evaluation/score", &payload)
            .expect("valid score request");
        assert_eq!(req.run_id, "run-1");
        assert_eq!(req.specification.task_id, "check-output");
        assert_eq!(req.specification.criteria.len(), 1);
        assert!(req.specification.validate().is_ok());
    }
}
