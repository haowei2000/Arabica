use super::economics::*;
use super::*;

#[derive(Debug)]
struct PreparedPointerBatch {
    full_entries: Vec<ShortMemoryEntry>,
    pointer: ShortMemoryEntry,
    removable_bytes: usize,
    archived_content: String,
    content_hash: String,
    memory_id: String,
    already_archived: bool,
}

pub(crate) fn replace_archivable_batches_with_pointers(
    history: &[EventEnvelope],
    entries: Vec<ShortMemoryEntry>,
    batches: &[EventBatch],
    visibility: &[EventVisibilityDecision],
    run_id: &RunId,
    policy: PointerGcProjectionPolicy<'_>,
    memory: &mut impl LongMemoryStore,
) -> Result<(Vec<ShortMemoryEntry>, Option<PointerGcAdmissionObservation>), RuntimeError> {
    let prepared = prepare_batches(batches, visibility, policy, memory)?;
    if prepared.is_empty() {
        return Ok((order_by_history(history, entries.into_iter()), None));
    }
    let selection = select_batches(&prepared, policy);
    let observation = estimate_admission(history, run_id, policy, &prepared, &selection);
    let entries = commit_batches(
        history,
        entries,
        prepared,
        selection,
        observation.admitted,
        memory,
    )?;
    Ok((entries, Some(observation)))
}

fn prepare_batches(
    batches: &[EventBatch],
    visibility: &[EventVisibilityDecision],
    policy: PointerGcProjectionPolicy<'_>,
    memory: &impl LongMemoryStore,
) -> Result<Vec<PreparedPointerBatch>, RuntimeError> {
    let visible_by_event_id: HashMap<_, _> = visibility
        .iter()
        .map(|decision| (decision.event_id.clone(), decision.visible))
        .collect();
    let mut prepared_batches = Vec::new();
    for batch in batches {
        if batch.load_state == MemoryLoadState::LoadAll
            || !is_archivable_batch(batch)
            || batch.raw_item_bytes == 0
            || (policy.strategy == RuntimeCompactionStrategy::FileBackedGc
                && !batch_is_fully_ttl_expired(batch, &visible_by_event_id))
        {
            continue;
        }
        let full_entries = ShortMemoryProjector::project_full(&batch.events);
        if full_entries.is_empty() {
            continue;
        }
        let archived_content = serde_json::to_string(&batch.events).map_err(|error| {
            RuntimeError::new(
                RuntimeErrorKind::InvalidLongMemory,
                format!("failed to serialize archived runtime evidence: {error}"),
            )
        })?;
        let content_hash = stable_content_hash(&archived_content);
        let memory_id = pointer_archive_path(batch, &content_hash);
        // A foreground async projection reads only the completed worker's
        // immutable ready set. It never races an in-progress archive write.
        let already_archived = if let Some(ready) = policy.ready_archives {
            ready.contains(&memory_id)
        } else if let Some(archive) = memory.get_archive(&memory_id).map_err(long_memory_error)? {
            if archive.content_hash != content_hash
                || stable_content_hash(&archive.content) != content_hash
                || archive.content != archived_content
            {
                return Err(RuntimeError::new(
                    RuntimeErrorKind::InvalidLongMemory,
                    format!("archived runtime evidence failed verification: {memory_id}"),
                ));
            }
            true
        } else {
            false
        };
        let pointer_item = ShortMemoryItem::MemoryPointer(MemoryPointer {
            path: memory_id.clone(),
            content_hash: content_hash.clone(),
            context_kind: batch.context_kind,
            event_count: batch.event_count,
            retrieval_hint: pointer_retrieval_hint(batch),
        });
        let pointer = ShortMemoryEntry {
            source_event_ids: batch
                .events
                .iter()
                .map(|event| event.event_id.to_string())
                .collect(),
            sequence: batch.sequence_start,
            item: pointer_item,
        };
        let pointer_bytes = short_memory_entry_bytes(&pointer);
        let removable_bytes = batch.raw_item_bytes.saturating_sub(pointer_bytes);
        if !already_archived && removable_bytes == 0 {
            continue;
        }
        prepared_batches.push(PreparedPointerBatch {
            full_entries,
            pointer,
            removable_bytes,
            archived_content,
            content_hash,
            memory_id,
            already_archived,
        });
    }
    Ok(prepared_batches)
}

struct CheckpointSelection {
    checkpointed_count: usize,
    committed_count: usize,
    selected_new_memory_ids: HashSet<String>,
}

fn select_batches(
    prepared_batches: &[PreparedPointerBatch],
    policy: PointerGcProjectionPolicy<'_>,
) -> CheckpointSelection {
    let candidate_count = prepared_batches.len();
    let checkpoint_batches = effective_pointer_gc_checkpoint_batches(policy);
    let checkpointed_count = candidate_count / checkpoint_batches * checkpoint_batches;
    let committed_count = prepared_batches
        .iter()
        .filter(|batch| batch.already_archived)
        .count();
    let new_checkpoint_slots = checkpointed_count.saturating_sub(committed_count);
    let mut ranked_new_batches = prepared_batches
        .iter()
        .filter(|batch| !batch.already_archived)
        .collect::<Vec<_>>();
    if policy.strategy == RuntimeCompactionStrategy::FileBackedGc {
        ranked_new_batches.sort_by(|left, right| {
            right
                .removable_bytes
                .cmp(&left.removable_bytes)
                .then_with(|| left.pointer.sequence.cmp(&right.pointer.sequence))
        });
    } else {
        ranked_new_batches.sort_by_key(|batch| batch.pointer.sequence);
    }
    let selected_new_memory_ids = ranked_new_batches
        .into_iter()
        .take(new_checkpoint_slots)
        .map(|batch| batch.memory_id.clone())
        .collect::<HashSet<_>>();
    CheckpointSelection {
        checkpointed_count,
        committed_count,
        selected_new_memory_ids,
    }
}

fn estimate_admission(
    history: &[EventEnvelope],
    run_id: &RunId,
    policy: PointerGcProjectionPolicy<'_>,
    prepared_batches: &[PreparedPointerBatch],
    selection: &CheckpointSelection,
) -> PointerGcAdmissionObservation {
    let candidate_count = prepared_batches.len();
    let checkpointed_count = selection.checkpointed_count;
    let committed_count = selection.committed_count;
    let selected_new_memory_ids = &selection.selected_new_memory_ids;
    let new_checkpoint_count = selected_new_memory_ids.len();
    let stable_prefix_bytes = ShortMemoryProjector::project_full(history)
        .iter()
        .fold(0_usize, |total, entry| {
            total.saturating_add(short_memory_entry_bytes(entry))
        });
    let removable_bytes = prepared_batches
        .iter()
        .filter(|batch| selected_new_memory_ids.contains(&batch.memory_id))
        .map(|batch| batch.removable_bytes)
        .sum();
    let minimum_reuse_steps = policy.minimum_reuse_steps.max(1);
    let remaining_step_budget = policy.max_model_steps.saturating_sub(policy.model_step);
    let observed_continuations = policy.model_step;
    let effective_continuation_probability_bps = posterior_continuation_probability_bps(
        policy.continuation_probability_bps,
        observed_continuations,
        minimum_reuse_steps,
    );
    let weighted_remaining_steps_bps = probability_weighted_remaining_steps_bps(
        remaining_step_budget,
        effective_continuation_probability_bps,
    );
    let estimated_total_saved_tokens_per_call = estimate_tokens_for_bytes(
        removable_bytes,
        policy.economics.previous_request_bytes,
        policy.economics.previous_input_tokens,
    );
    let estimated_saved_tokens_per_call =
        estimate_uncached_saved_tokens(estimated_total_saved_tokens_per_call, policy.economics);
    let estimated_economic_saved_tokens_per_call = estimate_weighted_saved_tokens(
        estimated_total_saved_tokens_per_call,
        policy.economics,
        policy.cached_input_cost_bps,
    );
    let stable_prefix_tokens = estimate_tokens_for_bytes(
        stable_prefix_bytes,
        policy.economics.previous_request_bytes,
        policy.economics.previous_input_tokens,
    );
    let (raw_cache_reset_tokens, used_provider_cache_measurement) =
        estimate_cache_reset_tokens(stable_prefix_tokens, policy.economics);
    let estimated_cache_reset_tokens =
        scale_cache_reset_cost(raw_cache_reset_tokens, policy.cached_input_cost_bps);
    let prior_admissions = policy.economics.admission_count;
    let effective_effort = cumulative_pointer_gc_effort(policy.effort, prior_admissions);
    let (blocked_by_reset_debt, blocked_by_cooldown) =
        pointer_gc_epoch_blockers(policy.economics, minimum_reuse_steps);
    let checkpoint_is_profitable = policy.allow_new_archive_writes
        && match policy.admission_policy {
            PointerGcAdmissionPolicy::Profitability => {
                new_checkpoint_count > 0
                    && !blocked_by_reset_debt
                    && !blocked_by_cooldown
                    && pointer_gc_is_profitable(
                        estimated_cache_reset_tokens,
                        estimated_economic_saved_tokens_per_call,
                        weighted_remaining_steps_bps,
                        effective_effort,
                    )
            }
        };
    PointerGcAdmissionObservation {
        run_id: run_id.clone(),
        model_step: policy.model_step + 1,
        strategy: policy.strategy,
        admission_policy: policy.admission_policy,
        eligible_batches: candidate_count,
        checkpointed_batches: checkpointed_count,
        committed_batches: committed_count,
        new_checkpoint_batches: new_checkpoint_count,
        removable_bytes_per_call: removable_bytes,
        estimated_total_saved_tokens_per_call,
        estimated_saved_tokens_per_call,
        estimated_economic_saved_tokens_per_call,
        cached_input_cost_bps: policy.cached_input_cost_bps,
        previous_request_bytes: policy.economics.previous_request_bytes,
        previous_input_tokens: policy.economics.previous_input_tokens,
        previous_cached_input_tokens: policy.economics.previous_cached_input_tokens,
        observed_input_tokens: policy.economics.observed_input_tokens,
        observed_cached_input_tokens: policy.economics.observed_cached_input_tokens,
        estimated_cache_reset_tokens,
        used_provider_cache_measurement,
        remaining_step_budget,
        continuation_probability_bps: policy.continuation_probability_bps,
        observed_continuations,
        effective_continuation_probability_bps,
        weighted_remaining_steps_bps,
        effort: policy.effort,
        effective_effort,
        prior_admissions,
        reset_debt_tokens: policy.economics.reset_debt_tokens,
        calls_since_last_admission: policy.economics.calls_since_last_admission,
        minimum_reuse_steps,
        blocked_by_reset_debt,
        blocked_by_cooldown,
        admitted: checkpoint_is_profitable,
    }
}

fn commit_batches(
    history: &[EventEnvelope],
    entries: Vec<ShortMemoryEntry>,
    prepared_batches: Vec<PreparedPointerBatch>,
    selection: CheckpointSelection,
    checkpoint_is_profitable: bool,
    memory: &mut impl LongMemoryStore,
) -> Result<Vec<ShortMemoryEntry>, RuntimeError> {
    let selected_new_memory_ids = selection.selected_new_memory_ids;
    let mut replaced_source_ids = HashSet::new();
    let mut replacements = Vec::<ShortMemoryEntry>::new();
    for batch in prepared_batches {
        replaced_source_ids.extend(batch.pointer.source_event_ids.iter().cloned());
        let newly_admitted =
            checkpoint_is_profitable && selected_new_memory_ids.contains(&batch.memory_id);
        if !batch.already_archived && !newly_admitted {
            // Keep rejected evidence exact and append-only. TTL eligibility is
            // recorded in the pure projection, but prompt compaction happens
            // only after the cache-aware admission gate accepts it.
            replacements.extend(batch.full_entries);
            continue;
        }
        if !batch.already_archived {
            memory
                .put_archive(&batch.memory_id, batch.archived_content, batch.content_hash)
                .map_err(long_memory_error)?;
        }
        replacements.push(batch.pointer);
    }
    let retained = entries.into_iter().filter(|entry| {
        !entry
            .source_event_ids
            .iter()
            .any(|id| replaced_source_ids.contains(id))
    });
    Ok(order_by_history(history, retained.chain(replacements)))
}

fn order_by_history(
    history: &[EventEnvelope],
    entries: impl Iterator<Item = ShortMemoryEntry>,
) -> Vec<ShortMemoryEntry> {
    let history_position: HashMap<_, _> = history
        .iter()
        .enumerate()
        .map(|(index, event)| (event.event_id.to_string(), index))
        .collect();
    let mut positioned = Vec::<(usize, usize, ShortMemoryEntry)>::new();
    for (ordinal, entry) in entries.enumerate() {
        let position = entry
            .source_event_ids
            .iter()
            .filter_map(|event_id| history_position.get(event_id).copied())
            .min()
            .unwrap_or(usize::MAX);
        positioned.push((position, ordinal, entry));
    }
    positioned.sort_by_key(|(position, item_ordinal, _)| (*position, *item_ordinal));
    positioned.into_iter().map(|(_, _, entry)| entry).collect()
}

fn batch_is_fully_ttl_expired(
    batch: &EventBatch,
    visible_by_event_id: &HashMap<EventId, bool>,
) -> bool {
    !batch.events.is_empty()
        && batch.events.iter().all(|event| {
            visible_by_event_id
                .get(&event.event_id)
                .is_some_and(|visible| !visible)
        })
}

pub(crate) fn is_archivable_batch(batch: &EventBatch) -> bool {
    match batch.context_kind {
        MemoryBatchKind::Tool => {
            let mut has_requested = false;
            for event in &batch.events {
                if let Event::ToolCallRequested { call_id, .. } = &event.event {
                    has_requested = true;
                    let call_id = call_id.as_str();
                    let completed = batch.events.iter().any(|other| {
                        matches!(&other.event, Event::ToolCallCompleted { call_id: completed_id, .. } if completed_id.as_str() == call_id)
                    });
                    if !completed {
                        return false;
                    }
                }
            }
            has_requested
        }
        MemoryBatchKind::Reasoning => true,
        MemoryBatchKind::Turn => batch.events.iter().any(|event| {
            matches!(
                event.event,
                Event::RunCompleted { .. } | Event::RunFailed { .. } | Event::RunCancelled
            )
        }),
        MemoryBatchKind::Context | MemoryBatchKind::Task | MemoryBatchKind::Artifact => true,
        MemoryBatchKind::Transient | MemoryBatchKind::Misc => false,
    }
}

pub(crate) fn pointer_retrieval_hint(batch: &EventBatch) -> String {
    match batch.context_kind {
        MemoryBatchKind::Tool => {
            let requested = batch.events.iter().find_map(|event| match &event.event {
                Event::ToolCallRequested { call_id, name, .. } => Some((call_id, name)),
                _ => None,
            });
            let completed = batch.events.iter().find_map(|event| match &event.event {
                Event::ToolCallCompleted {
                    result, is_error, ..
                } => Some((result, *is_error)),
                _ => None,
            });
            match (requested, completed) {
                (Some((call_id, name)), Some((result, is_error))) => {
                    format!(
                        "tool={name} status={} sequence={}-{} call_id={call_id} result_bytes={}; exact typed arguments and output are recoverable",
                        if is_error { "error" } else { "success" },
                        batch.sequence_start,
                        batch.sequence_end,
                        result.len(),
                    )
                }
                _ => "closed tool interaction; retrieve for exact arguments, output, or evidence"
                    .to_owned(),
            }
        }
        MemoryBatchKind::Turn => {
            "completed run turn; retrieve for exact messages and terminal state".to_owned()
        }
        MemoryBatchKind::Reasoning => {
            "provider reasoning continuation state; retrieve only for exact same-provider replay"
                .to_owned()
        }
        MemoryBatchKind::Context => {
            "context interaction; retrieve for exact paths and disclosed content".to_owned()
        }
        MemoryBatchKind::Task => "task interaction; retrieve for exact task state".to_owned(),
        MemoryBatchKind::Artifact => {
            "artifact interaction; retrieve for exact artifact evidence".to_owned()
        }
        MemoryBatchKind::Transient | MemoryBatchKind::Misc => {
            "archived runtime evidence; retrieve for exact content".to_owned()
        }
    }
}

pub(crate) fn pointer_archive_path(batch: &EventBatch, content_hash: &str) -> String {
    let category = match batch.context_kind {
        MemoryBatchKind::Tool => {
            let tool_name = batch.events.iter().find_map(|event| match &event.event {
                Event::ToolCallRequested { name, .. } => Some(safe_path_segment(name)),
                _ => None,
            });
            format!("tool/{}", tool_name.unwrap_or_else(|| "unknown".to_owned()))
        }
        MemoryBatchKind::Turn => "turn".to_owned(),
        MemoryBatchKind::Reasoning => "reasoning".to_owned(),
        MemoryBatchKind::Context => "context".to_owned(),
        MemoryBatchKind::Task => "task".to_owned(),
        MemoryBatchKind::Artifact => "artifact".to_owned(),
        MemoryBatchKind::Transient => "transient".to_owned(),
        MemoryBatchKind::Misc => "misc".to_owned(),
    };
    let status = batch.events.iter().find_map(|event| match event.event {
        Event::ToolCallCompleted { is_error, .. } => {
            Some(if is_error { "error" } else { "success" })
        }
        Event::RunFailed { .. } => Some("failed"),
        Event::RunCompleted { .. } => Some("completed"),
        Event::RunCancelled => Some("cancelled"),
        _ => None,
    });
    let status = status.unwrap_or("closed");
    let raw_hash = content_hash.strip_prefix("sha256:").unwrap_or(content_hash);
    let short_hash = if raw_hash.len() > 20 {
        &raw_hash[..20]
    } else {
        raw_hash
    };
    format!(
        "m/{category}/{:06}-{:06}-{status}-{short_hash}.json",
        batch.sequence_start, batch.sequence_end
    )
}

fn safe_path_segment(value: &str) -> String {
    let mut segment = String::with_capacity(value.len().min(48));
    for character in value.chars().take(48) {
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
            segment.push(character.to_ascii_lowercase());
        } else if !segment.ends_with('-') {
            segment.push('-');
        }
    }
    let segment = segment.trim_matches('-');
    if segment.is_empty() {
        "unknown".to_owned()
    } else {
        segment.to_owned()
    }
}

pub(crate) fn stable_content_hash(content: &str) -> String {
    let hash = Sha256::digest(content.as_bytes());
    format!("sha256:{}", hex::encode(hash))
}
