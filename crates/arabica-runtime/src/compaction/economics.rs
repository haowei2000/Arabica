use super::*;

pub(crate) fn effective_pointer_gc_checkpoint_batches(policy: PointerGcProjectionPolicy) -> usize {
    let configured = policy.checkpoint_batches.max(1);
    if policy.strategy == RuntimeCompactionStrategy::FileBackedGc {
        // File-backed batches are independently atomic and verified. Keep
        // epochs small enough to expose savings before medium-length runs end;
        // the profitability, reset-debt, and cooldown gates still decide
        // whether each complete epoch is actually admitted.
        configured.min(MAX_FILE_BACKED_GC_CHECKPOINT_BATCHES)
    } else {
        configured
    }
}

pub(crate) fn estimate_tokens_for_bytes(
    bytes: usize,
    previous_request_bytes: usize,
    previous_input_tokens: u64,
) -> u64 {
    if bytes == 0 {
        return 0;
    }
    if previous_request_bytes == 0 || previous_input_tokens == 0 {
        return bytes.div_ceil(FALLBACK_BYTES_PER_TOKEN) as u64;
    }
    let numerator = (bytes as u128).saturating_mul(previous_input_tokens as u128);
    let denominator = previous_request_bytes as u128;
    u64::try_from(numerator.div_ceil(denominator)).unwrap_or(u64::MAX)
}

pub(crate) fn estimate_cache_reset_tokens(
    stable_prefix_tokens: u64,
    economics: PointerGcRunEconomics,
) -> (u64, bool) {
    if economics.previous_request_bytes > 0 && economics.previous_input_tokens > 0 {
        let reset_tokens = if economics.observed_cached_input_tokens > 0
            || economics.previous_cached_input_tokens > 0
        {
            economics
                .previous_input_tokens
                .saturating_mul(POINTER_GC_CACHE_WARMUP_REQUESTS)
        } else {
            0
        };
        (reset_tokens, true)
    } else {
        (stable_prefix_tokens, false)
    }
}

pub(crate) fn estimate_uncached_saved_tokens(
    total_saved_tokens: u64,
    economics: PointerGcRunEconomics,
) -> u64 {
    estimate_weighted_saved_tokens(total_saved_tokens, economics, 0)
}

pub(crate) fn estimate_weighted_saved_tokens(
    total_saved_tokens: u64,
    economics: PointerGcRunEconomics,
    cached_input_cost_bps: u32,
) -> u64 {
    if total_saved_tokens == 0 || economics.previous_input_tokens == 0 {
        return total_saved_tokens;
    }
    let input_tokens = if economics.observed_input_tokens > 0 {
        economics.observed_input_tokens
    } else {
        economics.previous_input_tokens
    };
    let cached_tokens = if economics.observed_input_tokens > 0 {
        economics.observed_cached_input_tokens.min(input_tokens)
    } else {
        economics.previous_cached_input_tokens.min(input_tokens)
    };
    let uncached_tokens = input_tokens.saturating_sub(cached_tokens);
    let cached_input_cost_bps = cached_input_cost_bps.min(PROBABILITY_SCALE_BPS) as u128;
    let weighted_input_bps = (uncached_tokens as u128)
        .saturating_mul(PROBABILITY_SCALE_BPS as u128)
        .saturating_add((cached_tokens as u128).saturating_mul(cached_input_cost_bps));
    let numerator = (total_saved_tokens as u128).saturating_mul(weighted_input_bps);
    let denominator = (input_tokens as u128).saturating_mul(PROBABILITY_SCALE_BPS as u128);
    u64::try_from(numerator.div_ceil(denominator)).unwrap_or(u64::MAX)
}

pub(crate) fn scale_cache_reset_cost(reset_tokens: u64, cached_input_cost_bps: u32) -> u64 {
    let uncached_premium_bps =
        PROBABILITY_SCALE_BPS.saturating_sub(cached_input_cost_bps.min(PROBABILITY_SCALE_BPS));
    let numerator = (reset_tokens as u128).saturating_mul(uncached_premium_bps as u128);
    u64::try_from(numerator.div_ceil(PROBABILITY_SCALE_BPS as u128)).unwrap_or(u64::MAX)
}

pub(crate) fn probability_weighted_remaining_steps_bps(
    remaining_step_budget: usize,
    continuation_probability_bps: u32,
) -> u64 {
    let continuation_probability_bps =
        continuation_probability_bps.min(PROBABILITY_SCALE_BPS) as u128;
    let scale = PROBABILITY_SCALE_BPS as u128;
    let mut probability_bps = scale;
    let mut weighted_steps_bps = 0_u128;
    for _ in 0..remaining_step_budget {
        weighted_steps_bps = weighted_steps_bps.saturating_add(probability_bps);
        probability_bps = probability_bps.saturating_mul(continuation_probability_bps) / scale;
        if probability_bps == 0 {
            break;
        }
    }
    u64::try_from(weighted_steps_bps).unwrap_or(u64::MAX)
}

/// Treat the configured continuation probability as a beta-prior mean and
/// update it with the successful continuations already observed in this run.
/// A run only reaches the next projection after the preceding model call
/// continued, so every prior model step is a real positive observation. The
/// minimum reuse window supplies the prior sample mass: admission remains
/// conservative early, then adapts when a run is demonstrably long-lived.
pub(crate) fn posterior_continuation_probability_bps(
    prior_probability_bps: u32,
    observed_continuations: usize,
    prior_weight: usize,
) -> u32 {
    let prior_probability_bps = prior_probability_bps.min(PROBABILITY_SCALE_BPS) as u128;
    let prior_weight = prior_weight.max(1) as u128;
    let observed_continuations = observed_continuations as u128;
    let numerator = prior_probability_bps
        .saturating_mul(prior_weight)
        .saturating_add(observed_continuations.saturating_mul(PROBABILITY_SCALE_BPS as u128));
    let denominator = prior_weight.saturating_add(observed_continuations);
    u32::try_from(numerator / denominator).unwrap_or(PROBABILITY_SCALE_BPS)
}

pub(crate) fn pointer_gc_is_profitable(
    estimated_cache_reset_tokens: u64,
    estimated_saved_tokens_per_call: u64,
    weighted_remaining_steps_bps: u64,
    effort: usize,
) -> bool {
    let expected_savings = (estimated_saved_tokens_per_call as u128)
        .saturating_mul(weighted_remaining_steps_bps as u128);
    let required_return = (estimated_cache_reset_tokens as u128)
        .saturating_mul(effort.max(1) as u128)
        .saturating_mul(PROBABILITY_SCALE_BPS as u128);
    expected_savings >= required_return
}

pub(crate) fn cumulative_pointer_gc_effort(base_effort: usize, prior_admissions: usize) -> usize {
    base_effort
        .max(1)
        .saturating_mul(prior_admissions.saturating_add(1))
}

pub(crate) fn pointer_gc_epoch_blockers(
    economics: PointerGcRunEconomics,
    minimum_reuse_steps: usize,
) -> (bool, bool) {
    let blocked_by_reset_debt = economics.reset_debt_tokens > 0;
    let blocked_by_cooldown = economics.admission_count > 0
        && economics.calls_since_last_admission < minimum_reuse_steps.max(1);
    (blocked_by_reset_debt, blocked_by_cooldown)
}
