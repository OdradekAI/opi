//! Common output, sampling and thinking options used by chat request preparation.

use std::collections::BTreeMap;

use crate::model_info::{ModelInfo, SamplingParams, ThinkingLevel, WireCompat};
use crate::provider::Request;
use crate::transcript::TranscriptContext;

/// Answer tokens reserved when thinking shares the response ceiling.
pub const MIN_ANSWER_TOKENS: u64 = 1_024;

/// Default thinking budgets in ascending order, before applying any ceiling.
pub const DEFAULT_THINKING_BUDGETS: [(ThinkingLevel, u64); 4] = [
    (ThinkingLevel::Minimal, 1_024),
    (ThinkingLevel::Low, 2_048),
    (ThinkingLevel::Medium, 8_192),
    (ThinkingLevel::High, 16_384),
];

/// Map extended reasoning levels to the high token budget. This does not
/// change the provider's reasoning effort or the model's sampling level.
pub const fn clamp_reasoning(level: ThinkingLevel) -> ThinkingLevel {
    match level {
        ThinkingLevel::XHigh | ThinkingLevel::Max => ThinkingLevel::High,
        level => level,
    }
}

/// Get the override or default token budget for a requested level.
/// Extended levels use the high entry. Off returns `None`.
pub fn thinking_budget_for_level(
    level: ThinkingLevel,
    overrides: Option<&BTreeMap<ThinkingLevel, u64>>,
) -> Option<u64> {
    let level = clamp_reasoning(level);
    let (_, default) = DEFAULT_THINKING_BUDGETS
        .iter()
        .find(|(key, _)| *key == level)?;
    Some(
        overrides
            .and_then(|values| values.get(&level))
            .copied()
            .unwrap_or(*default),
    )
}

/// Fit a thinking budget while leaving room for the answer.
pub fn clamp_thinking_budget_to_answer_room(budget: u64, ceiling: u64) -> u64 {
    budget.min(ceiling.saturating_sub(MIN_ANSWER_TOKENS))
}

/// Compute the total response cap and provisional thinking budget for a
/// provider that counts both against one ceiling. `None` uses the model cap.
/// When another bound reduces the total further, apply
/// [`clamp_thinking_budget_to_answer_room`] with that final total.
pub fn adjust_max_tokens_for_thinking(
    base_max_tokens: Option<u64>,
    model_max_tokens: u64,
    budget: u64,
) -> (u64, u64) {
    let max_tokens = base_max_tokens.map_or(model_max_tokens, |base| {
        base.saturating_add(budget).min(model_max_tokens)
    });
    let thinking_budget = if max_tokens <= budget {
        clamp_thinking_budget_to_answer_room(budget, max_tokens)
    } else {
        budget
    };
    (max_tokens, thinking_budget)
}

/// Fit a requested output limit to the estimated context and its safety room.
/// A known window preserves an explicit zero. For an unspecified window this
/// calculation floors the limit at one. Registering a chat model still
/// requires a positive context window.
pub fn clamp_max_tokens_to_context(
    model: &ModelInfo,
    context: &TranscriptContext,
    max_tokens: u64,
) -> u64 {
    fit_output_tokens(max_tokens, context_output_room(model, context))
}

pub(crate) fn fit_output_tokens(max_tokens: u64, context_room: Option<u64>) -> u64 {
    context_room.map_or_else(|| max_tokens.max(1), |available| max_tokens.min(available))
}

pub(crate) fn context_output_room(model: &ModelInfo, context: &TranscriptContext) -> Option<u64> {
    let window = model.capabilities.context_window;
    if window == 0 {
        return None;
    }
    // Canonical tool declarations and timestamps preserve the usage anchor and
    // its tail. Passing replayed values separately can double-count declarations.
    let occupied = crate::context::estimate_context_tokens(None, context.messages(), &[]).tokens;
    const SAFETY_TOKENS: u64 = 4_096;
    const FALLBACK_OUTPUT_TOKENS: u64 = 32_768;
    let free = window.saturating_sub(occupied);
    let proportional_margin = (u128::from(occupied) * 15).div_ceil(100) as u64;
    let proportional_room = free.saturating_sub(proportional_margin.max(SAFETY_TOKENS));
    let available = if proportional_room < FALLBACK_OUTPUT_TOKENS {
        free.saturating_sub(SAFETY_TOKENS)
            .min(FALLBACK_OUTPUT_TOKENS)
    } else {
        proportional_room
    };
    Some(available.max(1))
}

/// Resolve model and per-request sampling for a requested thinking level.
/// Non-reasoning models use the off entry. A reasoning model uses the nearest
/// supported level, preferring a higher one before trying lower levels.
pub fn resolve_sampling_params(
    model: &ModelInfo,
    requested_level: ThinkingLevel,
    request: Option<&SamplingParams>,
) -> Option<SamplingParams> {
    let effective = if model.capabilities.supports_thinking {
        model
            .thinking_level_map
            .nearest_supported(requested_level)
            .unwrap_or(ThinkingLevel::None)
    } else {
        ThinkingLevel::None
    };
    crate::model_info::resolve_sampling_params(model, effective, request)
}

pub(crate) fn is_anthropic_token_budget(model: &ModelInfo) -> bool {
    matches!(&model.compat, WireCompat::AnthropicMessages(compat) if !compat.force_adaptive_thinking)
}

pub(crate) fn prepare_simple_thinking(model: &ModelInfo, request: &mut Request) {
    if !request.thinking.enabled {
        return;
    }
    if is_anthropic_token_budget(model) {
        // Numeric thinking derives its budget from the caller's level, even
        // if the model maps that level to a different native effort.
        if request.thinking.budget_tokens.is_none() {
            request.thinking.budget_tokens =
                thinking_budget_for_level(request.thinking.level, None);
        }
        // The simple entry fits numeric thinking inside the model's implicit
        // response ceiling. Advanced preparation still validates explicit
        // budgets supplied without an explicit output limit.
        request
            .max_tokens
            .get_or_insert(model.capabilities.max_output_tokens);
    }
    if let Some(level) = model
        .thinking_level_map
        .nearest_supported(request.thinking.level)
    {
        request.thinking.level = level;
    }
}
