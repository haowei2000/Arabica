use super::*;

#[test]
fn short_closed_batches_stay_full_when_cache_return_is_insufficient() {
    let history = vec![
        history_event(
            1,
            Event::ToolCallRequested {
                call_id: "small-call".to_owned(),
                name: "read".to_owned(),
                arguments: serde_json::json!({}),
                provider_state: None,
            },
        ),
        history_event(
            2,
            Event::ToolCallCompleted {
                call_id: "small-call".to_owned(),
                name: "read".to_owned(),
                result: "ok".to_owned(),
                is_error: false,
            },
        ),
    ];
    let mut memory = LongMemoryManager::default();
    let projection = project_model_step(
        &history,
        &RunId::new("current-run"),
        &HashSet::new(),
        &ShortMemoryPolicy::batch_only(0),
        pointer_gc_policy(1, 100),
        HistoryProjection::Policy,
        &mut memory,
    )
    .expect("projection succeeds");

    assert!(projection.run_memory.is_empty());
    assert!(matches!(
        projection.short_memory.as_slice(),
        [
            ShortMemoryEntry {
                item: ShortMemoryItem::ToolCall(_),
                ..
            },
            ShortMemoryEntry {
                item: ShortMemoryItem::ToolResult(_),
                ..
            }
        ]
    ));
    assert_eq!(memory.archived_count().expect("archive count succeeds"), 0);
}

#[test]
fn file_backed_gc_never_uses_batch_keys_for_resident_events() {
    let history = vec![
        history_event(
            1,
            Event::ToolCallRequested {
                call_id: "call-1".to_owned(),
                name: "read_file".to_owned(),
                arguments: serde_json::json!({"path": "src/lib.rs"}),
                provider_state: None,
            },
        ),
        history_event(
            2,
            Event::ToolCallCompleted {
                call_id: "call-1".to_owned(),
                name: "read_file".to_owned(),
                result: "resident evidence".to_owned(),
                is_error: false,
            },
        ),
    ];
    let mut pointer_policy = pointer_gc_policy(1, 1);
    pointer_policy.strategy = RuntimeCompactionStrategy::FileBackedGc;
    let mut memory = LongMemoryManager::default();

    let projection = project_model_step(
        &history,
        &RunId::new("current-run"),
        &HashSet::new(),
        &ShortMemoryPolicy::default(),
        pointer_policy,
        HistoryProjection::Policy,
        &mut memory,
    )
    .expect("projection succeeds");

    assert!(
        projection
            .short_memory
            .iter()
            .all(|entry| { !matches!(entry.item, ShortMemoryItem::BatchKey(_)) })
    );
    assert!(matches!(
        projection.short_memory.as_slice(),
        [
            ShortMemoryEntry {
                item: ShortMemoryItem::ToolCall(_),
                ..
            },
            ShortMemoryEntry {
                item: ShortMemoryItem::ToolResult(_),
                ..
            }
        ]
    ));
}

#[test]
fn pointer_gc_compacts_only_complete_checkpoint_epochs() {
    let make_batch = |index: u64| {
        let call_id = format!("call-{index}");
        let events = vec![
            history_event(
                index * 2 - 1,
                Event::ToolCallRequested {
                    call_id: call_id.clone(),
                    name: "read_file".to_owned(),
                    arguments: serde_json::json!({"path": format!("src/{index}.rs")}),
                    provider_state: None,
                },
            ),
            history_event(
                index * 2,
                Event::ToolCallCompleted {
                    call_id: call_id.clone(),
                    name: "read_file".to_owned(),
                    result: format!("evidence-{index}-{}", "x".repeat(2_000)),
                    is_error: false,
                },
            ),
        ];
        EventBatch {
            context_key: format!("tool:{call_id}"),
            context_kind: MemoryBatchKind::Tool,
            run_id: Some(RunId::new("prior-run")),
            sequence_start: index * 2 - 1,
            sequence_end: index * 2,
            event_count: events.len(),
            estimated_tokens: 500,
            raw_item_bytes: 2_000,
            key_content_budget_bytes: 0,
            key_content: String::new(),
            key_content_bytes: 0,
            materialized_key_bytes: 0,
            key_admission_rank: None,
            key_admission: KeyAdmissionDecision::NotCandidate,
            load_state: MemoryLoadState::NoLoad,
            events,
        }
    };
    let batches: Vec<_> = (1..=4).map(make_batch).collect();
    let history: Vec<_> = batches
        .iter()
        .flat_map(|batch| batch.events.clone())
        .collect();
    let entries = ShortMemoryProjector::project_full(&history);

    let mut pending_memory = LongMemoryManager::default();
    let (pending, pending_observation) = replace_archivable_batches_with_pointers(
        &history[..6],
        ShortMemoryProjector::project_full(&history[..6]),
        &batches[..3],
        &[],
        &RunId::new("run-1"),
        pointer_gc_policy(4, 1),
        &mut pending_memory,
    )
    .expect("open epoch projection succeeds");
    assert_eq!(pending.len(), 6);
    assert_eq!(
        pending_memory
            .archived_count()
            .expect("archive count succeeds"),
        0
    );
    assert_eq!(
        pending_observation
            .expect("eligible batches are observed")
            .checkpointed_batches,
        0
    );

    let mut checkpoint_memory = LongMemoryManager::default();
    let (checkpointed, checkpoint_observation) = replace_archivable_batches_with_pointers(
        &history,
        entries,
        &batches,
        &[],
        &RunId::new("run-1"),
        pointer_gc_policy(4, 1),
        &mut checkpoint_memory,
    )
    .expect("checkpoint projection succeeds");
    assert_eq!(checkpointed.len(), 4);
    assert!(
        checkpointed
            .iter()
            .all(|entry| matches!(entry.item, ShortMemoryItem::MemoryPointer(_)))
    );
    assert_eq!(
        checkpoint_memory
            .archived_count()
            .expect("archive count succeeds"),
        4
    );
    assert!(
        checkpoint_observation
            .expect("checkpoint admission is observed")
            .admitted
    );

    let (committed, committed_observation) = replace_archivable_batches_with_pointers(
        &history,
        ShortMemoryProjector::project_full(&history),
        &batches,
        &[],
        &RunId::new("run-1"),
        pointer_gc_policy(4, 100),
        &mut checkpoint_memory,
    )
    .expect("committed epoch projection succeeds");
    assert!(
        committed
            .iter()
            .all(|entry| matches!(entry.item, ShortMemoryItem::MemoryPointer(_)))
    );
    let committed_observation = committed_observation.expect("committed checkpoint is observed");
    assert_eq!(committed_observation.committed_batches, 4);
    assert_eq!(committed_observation.new_checkpoint_batches, 0);
    assert!(!committed_observation.admitted);

    let mut conservative_memory = LongMemoryManager::default();
    let (conservative, conservative_observation) = replace_archivable_batches_with_pointers(
        &history,
        ShortMemoryProjector::project_full(&history),
        &batches,
        &[],
        &RunId::new("run-1"),
        pointer_gc_policy(4, 100),
        &mut conservative_memory,
    )
    .expect("conservative projection succeeds");
    assert_eq!(conservative.len(), 8);
    assert!(
        conservative
            .iter()
            .all(|entry| !matches!(entry.item, ShortMemoryItem::MemoryPointer(_)))
    );
    assert_eq!(
        conservative_memory
            .archived_count()
            .expect("archive count succeeds"),
        0
    );
    assert!(
        !conservative_observation
            .expect("rejected checkpoint is observed")
            .admitted
    );

    let mut measured_cache_memory = LongMemoryManager::default();
    let mut measured_cache_policy = pointer_gc_policy(4, 1);
    measured_cache_policy.continuation_probability_bps = 0;
    measured_cache_policy.economics = PointerGcRunEconomics {
        previous_request_bytes: 16_000,
        previous_input_tokens: 4_000,
        previous_cached_input_tokens: 3_000,
        ..PointerGcRunEconomics::default()
    };
    let (_, measured_cache_observation) = replace_archivable_batches_with_pointers(
        &history,
        ShortMemoryProjector::project_full(&history),
        &batches,
        &[],
        &RunId::new("run-1"),
        measured_cache_policy,
        &mut measured_cache_memory,
    )
    .expect("measured cache projection succeeds");
    let measured_cache_observation =
        measured_cache_observation.expect("measured cache decision is observed");
    assert_eq!(
        measured_cache_observation.estimated_cache_reset_tokens,
        8_000
    );
    assert!(
        measured_cache_observation.estimated_total_saved_tokens_per_call
            > measured_cache_observation.estimated_saved_tokens_per_call
    );
    assert_eq!(
        measured_cache_observation.weighted_remaining_steps_bps,
        10_000
    );
    assert!(!measured_cache_observation.admitted);
    assert_eq!(
        measured_cache_memory
            .archived_count()
            .expect("archive count succeeds"),
        0
    );
}

#[test]
fn file_backed_gc_compacts_only_fully_ttl_expired_batches() {
    let make_batch = |index: u64| {
        let call_id = format!("call-{index}");
        let events = vec![
            history_event(
                index * 2 - 1,
                Event::ToolCallRequested {
                    call_id: call_id.clone(),
                    name: "read_file".to_owned(),
                    arguments: serde_json::json!({"path": format!("src/{index}.rs")}),
                    provider_state: None,
                },
            ),
            history_event(
                index * 2,
                Event::ToolCallCompleted {
                    call_id: call_id.clone(),
                    name: "read_file".to_owned(),
                    result: format!("evidence-{index}-{}", "x".repeat(2_000)),
                    is_error: false,
                },
            ),
        ];
        EventBatch {
            context_key: format!("tool:{call_id}"),
            context_kind: MemoryBatchKind::Tool,
            run_id: Some(RunId::new("prior-run")),
            sequence_start: index * 2 - 1,
            sequence_end: index * 2,
            event_count: events.len(),
            estimated_tokens: 500,
            raw_item_bytes: 2_000,
            key_content_budget_bytes: 0,
            key_content: String::new(),
            key_content_bytes: 0,
            materialized_key_bytes: 0,
            key_admission_rank: None,
            key_admission: KeyAdmissionDecision::NotCandidate,
            load_state: MemoryLoadState::NoLoad,
            events,
        }
    };
    let batches = vec![make_batch(1), make_batch(2)];
    let history: Vec<_> = batches
        .iter()
        .flat_map(|batch| batch.events.clone())
        .collect();
    let visibility: Vec<_> = history
        .iter()
        .map(|event| EventVisibilityDecision {
            event_id: event.event_id.clone(),
            sequence: event.sequence,
            memory_class: MemoryClass::Working,
            relation_key: None,
            accumulated_decay: 1,
            ttl_events: Some(0),
            pinned: false,
            protected_by_recency_floor: false,
            visible: event.sequence == 4,
        })
        .collect();
    let mut policy = pointer_gc_policy(1, 1);
    policy.strategy = RuntimeCompactionStrategy::FileBackedGc;
    policy.continuation_probability_bps = PROBABILITY_SCALE_BPS;
    let archive_root = std::env::temp_dir().join(format!(
        "structure-fbgc-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos()
    ));
    let mut memory =
        LongMemoryManager::with_file_archive(&archive_root).expect("file archive opens");

    let ready = HashSet::new();
    let foreground_policy = PointerGcProjectionPolicy {
        allow_new_archive_writes: false,
        ready_archives: Some(&ready),
        ..policy
    };
    let (foreground, foreground_observation) = replace_archivable_batches_with_pointers(
        &history,
        ShortMemoryProjector::project_full(&history),
        &batches,
        &visibility,
        &RunId::new("run-1"),
        foreground_policy,
        &mut memory,
    )
    .expect("foreground keeps exact evidence while archive is pending");
    assert!(
        foreground
            .iter()
            .all(|entry| !matches!(entry.item, ShortMemoryItem::MemoryPointer(_)))
    );
    assert!(!foreground_observation.expect("candidate observed").admitted);
    assert_eq!(memory.archived_count().expect("archive count succeeds"), 0);

    let (entries, observation) = replace_archivable_batches_with_pointers(
        &history,
        ShortMemoryProjector::project_full(&history),
        &batches,
        &visibility,
        &RunId::new("run-1"),
        policy,
        &mut memory,
    )
    .expect("file-backed projection succeeds");

    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.item, ShortMemoryItem::MemoryPointer(_)))
            .count(),
        1
    );
    let pointer_path = entries
        .iter()
        .find_map(|entry| match &entry.item {
            ShortMemoryItem::MemoryPointer(pointer) => Some(pointer.path.clone()),
            _ => None,
        })
        .expect("one file pointer is projected");
    assert!(archive_root.join(&pointer_path).is_file());
    let ready = HashSet::from([pointer_path.clone()]);
    let resumed_policy = PointerGcProjectionPolicy {
        ready_archives: Some(&ready),
        ..foreground_policy
    };
    let (resumed, _) = replace_archivable_batches_with_pointers(
        &history,
        ShortMemoryProjector::project_full(&history),
        &batches,
        &visibility,
        &RunId::new("run-1"),
        resumed_policy,
        &mut memory,
    )
    .expect("completed archive is adopted without a foreground write");
    assert!(
        resumed
            .iter()
            .any(|entry| matches!(entry.item, ShortMemoryItem::MemoryPointer(_)))
    );
    assert!(entries.iter().any(|entry| {
        matches!(&entry.item, ShortMemoryItem::ToolCall(call) if call.call_id == "call-2")
    }));
    let observation = observation.expect("eligible batch is observed");
    assert_eq!(
        observation.strategy,
        RuntimeCompactionStrategy::FileBackedGc
    );
    assert_eq!(observation.eligible_batches, 1);
    assert!(observation.admitted);
    assert_eq!(memory.archived_count().expect("archive count succeeds"), 1);
    std::fs::remove_dir_all(archive_root).expect("file archive fixture is removed");
}

#[tokio::test]
async fn file_backed_gc_does_not_wait_for_an_in_flight_archive_worker() {
    let archive_root = std::env::temp_dir().join(format!(
        "structure-async-fbgc-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos()
    ));
    let session_id = SessionId::new("session-1");
    let workspace_id = WorkspaceId::new("workspace-1");
    let mut runtime = CoreRuntime::with_memory_configuration(
        RecordingModel::successful(),
        NoopRunner,
        ShortMemoryPolicy::default(),
        false,
        RuntimeArchiveStore::File {
            root: archive_root.clone(),
        },
    );
    runtime.set_compaction_strategy(RuntimeCompactionStrategy::FileBackedGc);
    runtime.set_async_file_backed_gc(true);
    runtime
        .open_session(&session_id, &workspace_id)
        .expect("session opens");
    let (release, waiting) = tokio::sync::oneshot::channel::<()>();
    runtime.background_file_backed_gc.insert(
        workspace_id,
        std::thread::spawn(move || {
            let _ = waiting.blocking_recv();
            Ok(BackgroundFileBackedGcOutcome {
                observation: None,
                committed_archive_ids: HashSet::new(),
            })
        }),
    );

    let events = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        handle(
            &mut runtime,
            &session_id,
            Some(&RunId::new("run-1")),
            &[],
            &Command::MessageSend {
                images: Vec::new(),
                content: "hello".to_owned(),
            },
        ),
    )
    .await
    .expect("model request is independent of the archive worker")
    .expect("run succeeds");
    assert!(matches!(events.last(), Some(Event::RunCompleted { .. })));
    assert!(runtime.async_file_backed_gc_pending());
    release.send(()).expect("worker release succeeds");
    let task = runtime
        .background_file_backed_gc
        .remove(&WorkspaceId::new("workspace-1"))
        .expect("worker exists");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker exits");
    task.join().expect("worker joins").expect("worker succeeds");
    std::fs::remove_dir_all(archive_root).expect("archive fixture is removed");
}

#[tokio::test]
async fn background_file_archive_becomes_visible_on_a_later_request() {
    let archive_root = std::env::temp_dir().join(format!(
        "structure-async-fbgc-adoption-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after epoch")
            .as_nanos()
    ));
    let session_id = SessionId::new("session-1");
    let workspace_id = WorkspaceId::new("workspace-1");
    let history = vec![
        history_event(
            1,
            Event::ToolCallRequested {
                call_id: "call-1".to_owned(),
                name: "read_file".to_owned(),
                arguments: serde_json::json!({"path":"src/main.rs"}),
                provider_state: None,
            },
        ),
        history_event(
            2,
            Event::ToolCallCompleted {
                call_id: "call-1".to_owned(),
                name: "read_file".to_owned(),
                result: "x".repeat(4_000),
                is_error: false,
            },
        ),
    ];
    let policy = ShortMemoryPolicy {
        default_ttl_events: 0,
        recency_floor: 0,
        recent_turns_load_all: 0,
        ttl_overrides: BTreeMap::new(),
        decay_rules: Vec::new(),
        ..ShortMemoryPolicy::default()
    };
    let mut runtime = CoreRuntime::with_memory_configuration(
        RecordingModel::successful(),
        NoopRunner,
        policy,
        false,
        RuntimeArchiveStore::File {
            root: archive_root.clone(),
        },
    );
    runtime.set_compaction_strategy(RuntimeCompactionStrategy::FileBackedGc);
    runtime.set_async_file_backed_gc(true);
    runtime.set_pointer_gc_checkpoint_batches(1);
    runtime.set_pointer_gc_continuation_probability_bps(PROBABILITY_SCALE_BPS);
    runtime.set_pointer_gc_min_reuse_steps(1);
    runtime.set_max_model_steps_per_run(128);
    runtime
        .open_session(&session_id, &workspace_id)
        .expect("session opens");

    let mut first = TestEventLog::new(&history, &session_id, Some(&RunId::new("run-1")));
    RuntimeEngine::handle(
        &mut runtime,
        &session_id,
        Some(&RunId::new("run-1")),
        &mut first,
        &Command::MessageSend {
            images: Vec::new(),
            content: "first".to_owned(),
        },
    )
    .await
    .expect("first run succeeds");
    assert!(
        runtime
            .model()
            .request
            .as_ref()
            .expect("request recorded")
            .short_memory
            .iter()
            .all(|entry| !matches!(entry.item, ShortMemoryItem::MemoryPointer(_)))
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while runtime.async_file_backed_gc_pending() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("archive worker finishes");
    assert!(
        runtime
            .long_memory(&workspace_id)
            .expect("memory open")
            .archive_count()
            .expect("count succeeds")
            > 0
    );

    let mut second = TestEventLog::new(&first.history, &session_id, Some(&RunId::new("run-2")));
    RuntimeEngine::handle(
        &mut runtime,
        &session_id,
        Some(&RunId::new("run-2")),
        &mut second,
        &Command::MessageSend {
            images: Vec::new(),
            content: "second".to_owned(),
        },
    )
    .await
    .expect("second run succeeds");
    assert!(
        runtime
            .model()
            .request
            .as_ref()
            .expect("request recorded")
            .short_memory
            .iter()
            .any(|entry| matches!(entry.item, ShortMemoryItem::MemoryPointer(_)))
    );
    if let Some(task) = runtime.background_file_backed_gc.remove(&workspace_id) {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !task.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("second worker finishes");
        task.join()
            .expect("second worker joins")
            .expect("second worker succeeds");
    }
    std::fs::remove_dir_all(archive_root).expect("archive fixture is removed");
}

#[test]
fn file_backed_gc_caps_checkpoint_epoch_for_medium_runs() {
    let mut policy = pointer_gc_policy(8, 1);
    policy.strategy = RuntimeCompactionStrategy::FileBackedGc;
    policy.minimum_reuse_steps = 8;
    assert_eq!(effective_pointer_gc_checkpoint_batches(policy), 4);

    policy.checkpoint_batches = 2;
    assert_eq!(effective_pointer_gc_checkpoint_batches(policy), 2);

    policy.strategy = RuntimeCompactionStrategy::PointerGc;
    policy.checkpoint_batches = 8;
    assert_eq!(effective_pointer_gc_checkpoint_batches(policy), 8);
}

#[test]
fn file_backed_pointers_substitute_exact_continuation_items() {
    let tool_call = |call_id: &str| {
        RuntimeItem::ToolCall(ToolCallItem {
            id: None,
            call_id: call_id.to_owned(),
            name: "shell".to_owned(),
            arguments: serde_json::json!({"command": call_id}),
            provider_state: None,
        })
    };
    let history = vec![
        history_event(
            1,
            Event::ModelResponseItem {
                model_step: 0,
                item_index: 0,
                item: RuntimeItem::Reasoning(arabica_model::ReasoningItem {
                    id: Some("reasoning-1".to_owned()),
                    summary: Vec::new(),
                    provider_state: None,
                }),
            },
        ),
        history_event(
            2,
            Event::ModelResponseItem {
                model_step: 0,
                item_index: 1,
                item: tool_call("call-1"),
            },
        ),
        history_event(
            3,
            Event::ToolCallRequested {
                call_id: "call-1".to_owned(),
                name: "shell".to_owned(),
                arguments: serde_json::json!({"command": "old"}),
                provider_state: None,
            },
        ),
        history_event(
            4,
            Event::ToolCallCompleted {
                call_id: "call-1".to_owned(),
                name: "shell".to_owned(),
                result: "x".repeat(5_000),
                is_error: false,
            },
        ),
        history_event(
            5,
            Event::ModelResponseItem {
                model_step: 1,
                item_index: 0,
                item: tool_call("call-2"),
            },
        ),
        history_event(
            6,
            Event::ToolCallRequested {
                call_id: "call-2".to_owned(),
                name: "shell".to_owned(),
                arguments: serde_json::json!({"command": "current"}),
                provider_state: None,
            },
        ),
        history_event(
            7,
            Event::ToolCallCompleted {
                call_id: "call-2".to_owned(),
                name: "shell".to_owned(),
                result: "current exact output".to_owned(),
                is_error: false,
            },
        ),
    ];
    let pointer = |source_event_ids: Vec<String>, sequence| ShortMemoryEntry {
        source_event_ids,
        sequence,
        item: ShortMemoryItem::MemoryPointer(MemoryPointer {
            path: format!("m/archive/{sequence}.json"),
            content_hash: format!("sha256:{sequence}"),
            context_kind: MemoryBatchKind::Tool,
            event_count: 1,
            retrieval_hint: "archived test evidence".to_owned(),
        }),
    };
    let entries = [
        pointer(vec!["event-1".to_owned()], 1),
        pointer(vec!["event-3".to_owned(), "event-4".to_owned()], 3),
    ];
    let baseline = exact_run_continuation(
        &history,
        &RunId::new("prior-run"),
        &ContinuationSubstitution::default(),
    );
    let substitution = continuation_substitution(&history, entries.iter());
    let continuation = exact_run_continuation(&history, &RunId::new("prior-run"), &substitution);

    assert_eq!(substitution.call_ids, HashSet::from(["call-1".to_owned()]));
    assert!(continuation.iter().all(|item| !matches!(
        item,
        RuntimeItem::Reasoning(reasoning) if reasoning.id.as_deref() == Some("reasoning-1")
    )));
    assert!(continuation.iter().all(|item| !matches!(
        item,
        RuntimeItem::ToolCall(call) if call.call_id == "call-1"
    )));
    assert!(continuation.iter().all(|item| !matches!(
        item,
        RuntimeItem::ToolResult(result) if result.call_id == "call-1"
    )));
    assert!(
        continuation
            .iter()
            .any(|item| matches!(item, RuntimeItem::ToolCall(call) if call.call_id == "call-2"))
    );
    assert!(
        continuation.iter().any(
            |item| matches!(item, RuntimeItem::ToolResult(result) if result.call_id == "call-2")
        )
    );
    let baseline_bytes = serde_json::to_vec(&baseline)
        .expect("baseline serializes")
        .len();
    let substituted_bytes = serde_json::to_vec(&(&entries, &continuation))
        .expect("substituted request projection serializes")
        .len();
    assert!(substituted_bytes < baseline_bytes);
}
