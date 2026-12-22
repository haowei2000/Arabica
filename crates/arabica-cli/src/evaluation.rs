//! Host composition for detached evaluation workers, shared per ARABICA_HOME.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use arabica_adapters::EvaluationWorker;
use arabica_session::SessionEventObserver;

static WORKERS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<EvaluationWorker>>>> = OnceLock::new();

pub(crate) fn worker(home: &Path) -> Option<Arc<EvaluationWorker>> {
    let mut workers = WORKERS.get_or_init(Default::default).lock().ok()?;
    if let Some(worker) = workers.get(home) {
        return Some(worker.clone());
    }
    let config_home = home.to_path_buf();
    let worker = Arc::new(
        EvaluationWorker::start(home.to_path_buf(), 64, move || {
            crate::config::user_config_evaluation(&config_home)
                .map_err(|_| "invalid evaluation configuration".into())
        })
        .ok()?,
    );
    workers.insert(home.to_path_buf(), worker.clone());
    Some(worker)
}

pub(crate) fn attach(observers: &mut Vec<Arc<dyn SessionEventObserver>>, home: &Path) {
    if let Some(worker) = worker(home) {
        observers.push(worker);
    }
}

#[derive(clap::Subcommand, Debug)]
pub enum EvaluationAction {
    /// Freeze and inspect per-run timing and acceptance evidence for a session.
    Runs {
        session_id: String,
        #[arg(long)]
        workspace_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Score immutable terminal evidence using an explicit JSON acceptance spec.
    Score {
        session_id: String,
        run_id: String,
        #[arg(long)]
        specification: PathBuf,
        #[arg(long)]
        workspace_id: Option<String>,
        #[arg(long, default_value = "evidence-checks")]
        scorer: String,
        #[arg(long)]
        json: bool,
    },
    /// Compare actual scored trials listed in a JSON manifest; never replays
    /// one policy's history as if a different policy had executed it.
    Compare {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Read the most recently persisted report without starting an Agent.
    Show {
        session_id: String,
        /// Workspace defaults to the current directory's workspace.
        #[arg(long)]
        workspace_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect persisted policy versions and generated candidates.
    Policies {
        #[arg(long)]
        policy_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Generate bounded policy candidate proposals informed by evaluated evidence.
    Propose {
        #[arg(long)]
        session_id: Option<String>,
        #[arg(long)]
        policy_id: Option<String>,
        #[arg(long)]
        workspace_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Approve an evaluated candidate policy version for promotion.
    Approve {
        policy_id: String,
        version: u64,
        #[arg(long)]
        json: bool,
    },
    /// Reject a candidate or evaluated policy version.
    Reject {
        policy_id: String,
        version: u64,
        #[arg(long)]
        json: bool,
    },
    /// Activate an approved policy version for new sessions/runs.
    Activate {
        policy_id: String,
        version: u64,
        #[arg(long)]
        json: bool,
    },
    /// Rollback the active policy version to a previous version.
    Rollback {
        policy_id: String,
        #[arg(long)]
        target_version: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Evaluate a session offline and generate an evolved candidate policy version if warranted.
    Evolve {
        session_id: String,
        #[arg(long)]
        workspace_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Run the decoupled evaluation worker as an independent background daemon process.
    Daemon {
        #[arg(long, default_value_t = 64)]
        capacity: usize,
    },
}

pub async fn run(action: EvaluationAction) -> i32 {
    match action {
        EvaluationAction::Runs {
            session_id,
            workspace_id,
            json,
        } => run_quality(session_id, workspace_id, None, json),
        EvaluationAction::Score {
            session_id,
            run_id,
            specification,
            workspace_id,
            scorer,
            json,
        } => run_quality(
            session_id,
            workspace_id,
            Some((run_id, specification, scorer)),
            json,
        ),
        EvaluationAction::Compare { manifest, json } => run_compare(manifest, json),
        EvaluationAction::Show {
            session_id,
            workspace_id,
            json,
        } => run_show(session_id, workspace_id, json),
        EvaluationAction::Policies { policy_id, json } => run_policies(policy_id, json),
        EvaluationAction::Propose {
            session_id,
            policy_id,
            workspace_id,
            json,
        } => run_propose(session_id, policy_id, workspace_id, json),
        EvaluationAction::Approve {
            policy_id,
            version,
            json,
        } => run_approve(policy_id, version, json),
        EvaluationAction::Reject {
            policy_id,
            version,
            json,
        } => run_reject(policy_id, version, json),
        EvaluationAction::Activate {
            policy_id,
            version,
            json,
        } => run_activate(policy_id, version, json),
        EvaluationAction::Rollback {
            policy_id,
            target_version,
            json,
        } => run_rollback(policy_id, target_version, json),
        EvaluationAction::Evolve {
            session_id,
            workspace_id,
            json,
        } => run_evolve(session_id, workspace_id, json),
        EvaluationAction::Daemon { capacity } => run_daemon(capacity).await,
    }
}

type QualityResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn bounded_json<T: serde::de::DeserializeOwned>(path: &Path) -> QualityResult<T> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 1024 * 1024 {
        return Err("evaluation input exceeds one MiB".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn workspace_identity(id: Option<String>) -> QualityResult<arabica_protocol::WorkspaceId> {
    Ok(match id {
        Some(id) => arabica_protocol::WorkspaceId::new(id),
        None => crate::host::workspace_id_for(&std::env::current_dir()?),
    })
}

fn session_runs(
    home: &Path,
    workspace: &arabica_protocol::WorkspaceId,
    session: &arabica_protocol::SessionId,
    db: &mut arabica_adapters::SqliteEvaluationStore,
) -> QualityResult<Vec<arabica_runtime::RunEvaluation>> {
    use arabica_session::SessionStore;
    let stored = arabica_adapters::SqliteSessionRepository::new(home).read(workspace, session)?;
    let mut runs = Vec::new();
    for snapshot in arabica_runtime::run_evidence_snapshots(&stored.events) {
        let snapshot = db.resolve_run_snapshot(snapshot)?;
        let acceptance = db.latest_acceptance(&snapshot)?;
        runs.push(arabica_runtime::RunEvaluation {
            snapshot,
            acceptance,
        });
    }
    Ok(runs)
}

fn print_quality<T: serde::Serialize>(result: QualityResult<T>, json: bool) -> i32 {
    match result {
        Ok(value) => {
            let encoded = if json {
                serde_json::to_string(&value)
            } else {
                serde_json::to_string_pretty(&value)
            };
            match encoded {
                Ok(encoded) => {
                    println!("{encoded}");
                    0
                }
                Err(_) => {
                    eprintln!("error: could not serialize evaluation report");
                    1
                }
            }
        }
        Err(error) => {
            eprintln!("error: run evaluation failed: {error}");
            1
        }
    }
}

pub(crate) fn score_session_run(
    home: &Path,
    workspace: &arabica_protocol::WorkspaceId,
    session: &arabica_protocol::SessionId,
    run_id: &str,
    specification: &arabica_runtime::AcceptanceSpec,
    scorer: &str,
) -> QualityResult<arabica_runtime::RunEvaluation> {
    specification.validate()?;
    let mut db = arabica_adapters::SqliteEvaluationStore::open(&home.join("evaluation.sqlite3"))?;
    let mut runs = session_runs(home, workspace, session, &mut db)?;
    let run = runs
        .iter_mut()
        .find(|run| run.snapshot.run_id.0 == run_id)
        .ok_or("terminal run not found in this session")?;
    let registry = arabica_runtime::EvaluationRegistry::builtins(
        &arabica_runtime::EvaluationConfig::default(),
    )?;
    let acceptance = registry.acceptance(scorer, &run.snapshot, specification)?;
    db.save_acceptance(&run.snapshot, specification, &acceptance)?;
    run.acceptance = Some(acceptance);
    Ok(run.clone())
}

fn run_quality(
    session: String,
    workspace: Option<String>,
    score: Option<(String, PathBuf, String)>,
    json: bool,
) -> i32 {
    let result = (|| -> QualityResult<Vec<arabica_runtime::RunEvaluation>> {
        let home = arabica_adapters::default_arabica_home()?;
        let workspace = workspace_identity(workspace)?;
        let session = arabica_protocol::SessionId::new(session);
        if let Some((run_id, path, scorer)) = score {
            let specification: arabica_runtime::AcceptanceSpec = bounded_json(&path)?;
            let scored = score_session_run(
                &home,
                &workspace,
                &session,
                &run_id,
                &specification,
                &scorer,
            )?;
            return Ok(vec![scored]);
        }
        let mut db =
            arabica_adapters::SqliteEvaluationStore::open(&home.join("evaluation.sqlite3"))?;
        session_runs(&home, &workspace, &session, &mut db)
    })();
    print_quality(result, json)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ComparisonManifest {
    trials: Vec<ComparisonReference>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ComparisonReference {
    candidate: String,
    repetition: u32,
    workspace_id: String,
    session_id: String,
    run_id: String,
}

fn run_compare(manifest: PathBuf, json: bool) -> i32 {
    let result = (|| -> QualityResult<Vec<arabica_runtime::PolicyComparisonSummary>> {
        let manifest: ComparisonManifest = bounded_json(&manifest)?;
        let home = arabica_adapters::default_arabica_home()?;
        let mut db =
            arabica_adapters::SqliteEvaluationStore::open(&home.join("evaluation.sqlite3"))?;
        let mut trials = Vec::new();
        for reference in manifest.trials {
            let workspace = arabica_protocol::WorkspaceId::new(reference.workspace_id);
            let session = arabica_protocol::SessionId::new(reference.session_id);
            let evaluation = session_runs(&home, &workspace, &session, &mut db)?
                .into_iter()
                .find(|run| run.snapshot.run_id.0 == reference.run_id)
                .ok_or("comparison terminal run not found")?;
            trials.push(arabica_runtime::PolicyComparisonTrial {
                candidate: reference.candidate,
                repetition: reference.repetition,
                evaluation,
            });
        }
        db.save_policy_comparison(&trials)
    })();
    print_quality(result, json)
}

fn run_show(session_id: String, workspace_id: Option<String>, json: bool) -> i32 {
    let result = (|| -> Result<arabica_adapters::EvaluationView, Box<dyn std::error::Error + Send + Sync>> {
        let home = arabica_adapters::default_arabica_home()?;
        let workspace = match workspace_id {
            Some(id) => arabica_protocol::WorkspaceId::new(id),
            None => crate::host::workspace_id_for(&std::env::current_dir()?),
        };
        let session = arabica_protocol::SessionId::new(session_id);
        let report = arabica_adapters::SqliteEvaluationStore::read_latest(&home.join("evaluation.sqlite3"), &workspace, &session)?;
        let policies = arabica_adapters::SqliteEvaluationStore::read_policy_versions(&home.join("evaluation.sqlite3"), None).unwrap_or_default();
        Ok(arabica_adapters::EvaluationView { schema_version: 1, workspace_id: workspace, session_id: session, worker_status: None, refresh_accepted: None, report, policies })
    })();
    match result {
        Ok(view) => {
            if json {
                println!("{}", serde_json::to_string(&view).expect("evaluation view"));
            } else if let Some(report) = view.report {
                println!(
                    "Evaluation checkpoint: {} · context: {} v{} · model: {} v{}",
                    report.checkpoint.sequence,
                    report.context.plugin.id,
                    report.context.plugin.version,
                    report.model.plugin.id,
                    report.model.plugin.version
                );
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).expect("evaluation report")
                );
            } else {
                println!(
                    "No persisted evaluation for session {}. Agent execution is unaffected.",
                    view.session_id
                );
            }
            0
        }
        Err(_) => {
            eprintln!("error: evaluation database unavailable or incompatible");
            1
        }
    }
}

fn run_policies(policy_id: Option<String>, json: bool) -> i32 {
    let result = (|| -> Result<Vec<arabica_runtime::GeneratedPolicyRecord>, Box<dyn std::error::Error + Send + Sync>> {
        let home = arabica_adapters::default_arabica_home()?;
        let path = home.join("evaluation.sqlite3");
        arabica_adapters::SqliteEvaluationStore::read_policy_versions(&path, policy_id.as_deref())
    })();
    match result {
        Ok(policies) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&policies).expect("policies json")
                );
            } else if policies.is_empty() {
                println!("No policy versions recorded.");
            } else {
                for p in policies {
                    println!(
                        "Policy: {} v{} [{}] (default model: {})",
                        p.policy_id, p.version, p.status, p.policy.default_model
                    );
                    if let Some(prop) = &p.proposal {
                        println!("  Proposal: {}", prop.rationale);
                        println!(
                            "  Evidence: metric={} (observed={}, threshold={})",
                            prop.evidence.metric,
                            prop.evidence.observed_value,
                            prop.evidence.threshold
                        );
                    }
                    if let Some(act) = &p.activated_at {
                        println!("  Activated at: {act}");
                    }
                    println!("  Reason: {}\n", p.reason);
                }
            }
            0
        }
        Err(_) => {
            eprintln!("error: evaluation database unavailable or incompatible");
            1
        }
    }
}

pub(super) fn propose_policies(
    db: &mut arabica_adapters::SqliteEvaluationStore,
    home: &Path,
    cwd: &Path,
    session_id: Option<String>,
    policy_id: Option<String>,
    workspace_id: Option<String>,
) -> QualityResult<Vec<arabica_runtime::GeneratedPolicyRecord>> {
    let base_records = if let Some(pid) = policy_id.as_deref() {
        let active = db.get_active_policy(pid)?;
        if let Some(act) = active {
            vec![act]
        } else {
            db.list_policy_versions(Some(pid))?
        }
    } else {
        let active_list = db.list_policy_versions(None)?;
        if !active_list.is_empty() {
            active_list
        } else if let Ok(configured) = crate::config::user_config_blend_policies(home, cwd) {
            let mut seeded = Vec::new();
            for (_id, policy) in configured {
                let seed = arabica_runtime::GeneratedPolicyRecord::new(
                    policy.policy_id.clone(),
                    policy.version,
                    "active",
                    policy,
                    None,
                    "configured base policy",
                );
                db.save_policy_version(&seed)?;
                seeded.push(seed);
            }
            seeded
        } else {
            Vec::new()
        }
    };

    if base_records.is_empty() {
        return Err("no base policies found to propose candidates from".into());
    }

    let fast_models = vec![
        "fast".into(),
        "cheap".into(),
        "haiku".into(),
        "flash".into(),
    ];
    let strong_models = vec![
        "strong".into(),
        "opus".into(),
        "sonnet".into(),
        "pro".into(),
    ];
    let recovery_models = vec!["strong".into(), "recovery".into(), "opus".into()];
    let catalog =
        arabica_runtime::AvailableModelCatalog::new(fast_models, strong_models, recovery_models);

    let mut tool_errors = Vec::new();
    let mut report = None;
    let mut evidence_fp = None;

    if let Some(sid) = session_id {
        let workspace = match workspace_id {
            Some(id) => arabica_protocol::WorkspaceId::new(id),
            None => crate::host::workspace_id_for(cwd),
        };
        let session = arabica_protocol::SessionId::new(sid);
        let sessions = arabica_adapters::SqliteSessionRepository::new(home);
        use arabica_session::SessionStore;
        let stored = sessions.read(&workspace, &session)?;
        let config = crate::config::user_config_evaluation(home).unwrap_or_default();
        let evidence = arabica_runtime::EvaluationEvidence::from_history(&stored.events);
        let registry = arabica_runtime::EvaluationRegistry::builtins(&config)?;
        let model_eval = registry.model(&config.model_strategy, &evidence)?;
        evidence_fp = Some(evidence.fingerprint.clone());

        for env in &stored.events {
            if let arabica_protocol::Event::ToolCallCompleted {
                name,
                is_error: true,
                ..
            } = &env.event
            {
                tool_errors.push((name.clone(), 1_u64));
            }
        }
        if let Some(group) = model_eval.data.groups.first() {
            report = Some(group.report.clone());
        }
    }

    let mut proposed_records = Vec::new();
    for base in &base_records {
        let proposals = arabica_runtime::generate_bounded_proposals(
            &base.policy,
            &catalog,
            &[],
            report.as_ref(),
            &tool_errors,
            evidence_fp.clone(),
        );
        for prop in proposals {
            let rec = arabica_runtime::GeneratedPolicyRecord::new(
                prop.base_policy_id.clone(),
                prop.candidate_version,
                "candidate",
                prop.proposed_policy.clone(),
                prop.evidence.source_fingerprint.clone(),
                prop.rationale.clone(),
            )
            .with_proposal(prop);
            db.save_policy_version(&rec)?;
            proposed_records.push(rec);
        }
    }

    Ok(proposed_records)
}

fn run_propose(
    session_id: Option<String>,
    policy_id: Option<String>,
    workspace_id: Option<String>,
    json: bool,
) -> i32 {
    let result = arabica_adapters::default_arabica_home()
        .map_err(Into::into)
        .and_then(|home| {
            let mut db =
                arabica_adapters::SqliteEvaluationStore::open(&home.join("evaluation.sqlite3"))?;
            propose_policies(
                &mut db,
                &home,
                &std::env::current_dir()?,
                session_id,
                policy_id,
                workspace_id,
            )
        });
    match result {
        Ok(proposed) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&proposed).expect("proposals json")
                );
            } else if proposed.is_empty() {
                println!("Evidence evaluation complete. No candidate proposals generated.");
            } else {
                for rec in proposed {
                    println!(
                        "Generated proposal: {} v{} [{}]",
                        rec.policy_id, rec.version, rec.status
                    );
                    if let Some(prop) = &rec.proposal {
                        println!("  Rationale: {}", prop.rationale);
                        println!(
                            "  Evidence: metric={} (observed={}, threshold={})",
                            prop.evidence.metric,
                            prop.evidence.observed_value,
                            prop.evidence.threshold
                        );
                    }
                }
            }
            0
        }
        Err(e) => {
            eprintln!("error: policy proposal generation failed: {e}");
            1
        }
    }
}

fn run_approve(policy_id: String, version: u64, json: bool) -> i32 {
    let result = (|| -> Result<arabica_runtime::GeneratedPolicyRecord, Box<dyn std::error::Error + Send + Sync>> {
        let home = arabica_adapters::default_arabica_home()?;
        let mut db = arabica_adapters::SqliteEvaluationStore::open(&home.join("evaluation.sqlite3"))?;
        db.approve_policy(&policy_id, version)
    })();
    match result {
        Ok(record) => {
            if json {
                println!("{}", serde_json::to_string(&record).expect("approved json"));
            } else {
                println!(
                    "Approved policy: {} v{} [{}]",
                    record.policy_id, record.version, record.status
                );
            }
            0
        }
        Err(e) => {
            eprintln!("error: failed to approve policy: {e}");
            1
        }
    }
}

fn run_reject(policy_id: String, version: u64, json: bool) -> i32 {
    let result = (|| -> Result<arabica_runtime::GeneratedPolicyRecord, Box<dyn std::error::Error + Send + Sync>> {
        let home = arabica_adapters::default_arabica_home()?;
        let mut db = arabica_adapters::SqliteEvaluationStore::open(&home.join("evaluation.sqlite3"))?;
        db.reject_policy(&policy_id, version)
    })();
    match result {
        Ok(record) => {
            if json {
                println!("{}", serde_json::to_string(&record).expect("rejected json"));
            } else {
                println!(
                    "Rejected policy: {} v{} [{}]",
                    record.policy_id, record.version, record.status
                );
            }
            0
        }
        Err(e) => {
            eprintln!("error: failed to reject policy: {e}");
            1
        }
    }
}

fn run_activate(policy_id: String, version: u64, json: bool) -> i32 {
    let result = (|| -> Result<arabica_runtime::GeneratedPolicyRecord, Box<dyn std::error::Error + Send + Sync>> {
        let home = arabica_adapters::default_arabica_home()?;
        let mut db = arabica_adapters::SqliteEvaluationStore::open(&home.join("evaluation.sqlite3"))?;
        db.activate_policy_version(&policy_id, version)
    })();
    match result {
        Ok(record) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&record).expect("activated json")
                );
            } else {
                println!(
                    "Activated policy: {} v{} [{}] (default model: {})",
                    record.policy_id, record.version, record.status, record.policy.default_model
                );
            }
            0
        }
        Err(e) => {
            eprintln!("error: failed to activate policy: {e}");
            1
        }
    }
}

fn run_rollback(policy_id: String, target_version: Option<u64>, json: bool) -> i32 {
    let result = (|| -> Result<arabica_runtime::GeneratedPolicyRecord, Box<dyn std::error::Error + Send + Sync>> {
        let home = arabica_adapters::default_arabica_home()?;
        let mut db = arabica_adapters::SqliteEvaluationStore::open(&home.join("evaluation.sqlite3"))?;
        db.rollback_policy(&policy_id, target_version)
    })();
    match result {
        Ok(record) => {
            if json {
                println!("{}", serde_json::to_string(&record).expect("rollback json"));
            } else {
                println!(
                    "Rolled back policy: {} to v{} [{}] (default model: {})",
                    record.policy_id, record.version, record.status, record.policy.default_model
                );
            }
            0
        }
        Err(e) => {
            eprintln!("error: failed to rollback policy: {e}");
            1
        }
    }
}

fn run_evolve(session_id: String, workspace_id: Option<String>, json: bool) -> i32 {
    let result = (|| -> Result<Vec<arabica_runtime::GeneratedPolicyRecord>, Box<dyn std::error::Error + Send + Sync>> {
        let home = arabica_adapters::default_arabica_home()?;
        let workspace = match workspace_id {
            Some(id) => arabica_protocol::WorkspaceId::new(id),
            None => crate::host::workspace_id_for(&std::env::current_dir()?),
        };
        let session = arabica_protocol::SessionId::new(session_id.clone());
        let sessions = arabica_adapters::SqliteSessionRepository::new(&home);
        use arabica_session::SessionStore;
        let stored = sessions.read(&workspace, &session)?;
        let config = crate::config::user_config_evaluation(&home).unwrap_or_default();
        let evidence = arabica_runtime::EvaluationEvidence::from_history(&stored.events);
        let registry = arabica_runtime::EvaluationRegistry::builtins(&config)?;
        let model_eval = registry.model(&config.model_strategy, &evidence)?;

        let mut db = arabica_adapters::SqliteEvaluationStore::open(&home.join("evaluation.sqlite3"))?;
        let mut candidate_bases = db.list_policy_versions(None)?;
        if candidate_bases.is_empty()
            && let Ok(policies) =
                crate::config::user_config_blend_policies(&home, &std::env::current_dir()?)
        {
            for (_id, policy) in policies {
                let seed = arabica_runtime::GeneratedPolicyRecord::new(
                    policy.policy_id.clone(),
                    policy.version,
                    "active",
                    policy.clone(),
                    None,
                    "configured base policy",
                );
                let _ = db.save_policy_version(&seed);
                candidate_bases.push(seed);
            }
        }

        let mut evolved_records = Vec::new();
        for group in &model_eval.data.groups {
            for base in &candidate_bases {
                if let Some(evolved) = arabica_runtime::evolve_blend_policy(
                    &base.policy,
                    &group.report,
                    Some(evidence.fingerprint.clone()),
                ) {
                    db.save_policy_version(&evolved)?;
                    evolved_records.push(evolved);
                }
            }
        }
        Ok(evolved_records)
    })();
    match result {
        Ok(evolved_records) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&evolved_records).expect("evolved json")
                );
            } else if evolved_records.is_empty() {
                println!("Session evaluation complete. No policy evolution candidate generated.");
            } else {
                for rec in evolved_records {
                    println!(
                        "Generated policy candidate: {} v{} [{}]",
                        rec.policy_id, rec.version, rec.status
                    );
                    println!("  Reason: {}", rec.reason);
                }
            }
            0
        }
        Err(e) => {
            eprintln!("error: offline policy evolution failed: {e}");
            1
        }
    }
}

async fn run_daemon(capacity: usize) -> i32 {
    let home = match arabica_adapters::default_arabica_home() {
        Ok(h) => h,
        Err(_) => {
            eprintln!("error: could not resolve ARABICA_HOME");
            return 1;
        }
    };
    println!(
        "Arabica evaluation daemon running (capacity: {}, home: {})...",
        capacity,
        home.display()
    );
    if worker(&home).is_none() {
        eprintln!("error: failed to start background evaluation worker");
        return 1;
    }
    println!("Evaluation daemon active. Press Ctrl+C to stop.");
    let _ = tokio::signal::ctrl_c().await;
    println!("Evaluation daemon stopped.");
    0
}

pub(crate) fn view(
    home: &Path,
    workspace: arabica_protocol::WorkspaceId,
    session: arabica_protocol::SessionId,
    refresh: bool,
) -> arabica_adapters::EvaluationView {
    let worker = worker(home);
    let refresh_accepted = refresh.then(|| {
        worker
            .as_ref()
            .is_some_and(|worker| worker.refresh(workspace.clone(), session.clone()))
    });
    let report = worker
        .as_ref()
        .and_then(|worker| worker.latest(&workspace, &session));
    let worker_status = worker.as_ref().map(|worker| worker.status());
    let policies = arabica_adapters::SqliteEvaluationStore::read_policy_versions(
        &home.join("evaluation.sqlite3"),
        None,
    )
    .unwrap_or_default();
    arabica_adapters::EvaluationView {
        schema_version: 1,
        workspace_id: workspace,
        session_id: session,
        worker_status,
        refresh_accepted,
        report,
        policies,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arabica_adapters::{NewSession, SqliteSessionStore};
    use arabica_protocol::{
        CommandId, Event, EventEnvelope, EventId, PROTOCOL_VERSION, RunId, SessionId, WorkspaceId,
    };
    use arabica_runtime::{AcceptanceCheck, AcceptanceCriterion, AcceptanceSpec};
    use arabica_session::EventVisibility;

    #[test]
    fn score_session_run_persists_acceptance_for_terminal_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = WorkspaceId::new("ws-score");
        let session = SessionId::new("sess-score");
        let run_id = RunId::new("run-score-1");
        let store = SqliteSessionStore::create(
            dir.path(),
            NewSession {
                workspace_id: &workspace,
                session_id: &session,
                cwd: Path::new("/workspace"),
                profile: None,
                instructions_sha256: None,
            },
        )
        .expect("create session store");

        let events = vec![
            EventEnvelope {
                protocol_version: PROTOCOL_VERSION.to_owned(),
                event_id: EventId::new("evt-1"),
                command_id: CommandId::new("cmd-1"),
                workspace_id: workspace.clone(),
                session_id: session.clone(),
                run_id: Some(run_id.clone()),
                sequence: 1,
                occurred_at_ms: 1_000,
                event: Event::RunStarted,
            },
            EventEnvelope {
                protocol_version: PROTOCOL_VERSION.to_owned(),
                event_id: EventId::new("evt-2"),
                command_id: CommandId::new("cmd-1"),
                workspace_id: workspace.clone(),
                session_id: session.clone(),
                run_id: Some(run_id.clone()),
                sequence: 2,
                occurred_at_ms: 1_500,
                event: Event::RunCompleted {
                    output: Some("all checks done".into()),
                },
            },
        ];
        for event in &events {
            store
                .append(event, EventVisibility::Client)
                .expect("append event");
        }

        let spec = AcceptanceSpec {
            task_id: "verify-done".into(),
            version: 1,
            criteria: vec![
                AcceptanceCriterion::new(
                    "contains-done",
                    AcceptanceCheck::OutputContains {
                        value: "done".into(),
                    },
                )
                .required(),
            ],
        };

        let scored = score_session_run(
            dir.path(),
            &workspace,
            &session,
            &run_id.0,
            &spec,
            "evidence-checks",
        )
        .expect("score run");

        let acceptance = scored.acceptance.expect("acceptance persisted");
        assert_eq!(acceptance.verified_success, Some(true));
        assert_eq!(acceptance.results.len(), 1);
        assert_eq!(acceptance.results[0].criterion_id, "contains-done");

        let db =
            arabica_adapters::SqliteEvaluationStore::open(&dir.path().join("evaluation.sqlite3"))
                .expect("open eval db");
        let reloaded = db
            .latest_acceptance(&scored.snapshot)
            .expect("read acceptance")
            .expect("acceptance row exists");
        assert_eq!(reloaded.verified_success, Some(true));
    }
}
