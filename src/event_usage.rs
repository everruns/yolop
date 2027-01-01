//! Auxiliary calls contribute spend without replacing conversation context.
use everruns_core::{Event, EventData};

pub(crate) fn is_auxiliary_generation(event: &Event) -> bool {
    matches!(&event.data, EventData::LlmGeneration(data)
        if data.messages.is_empty() && data.tools.is_empty()
            && data.output.text.is_none() && data.output.tool_calls.is_empty()
            && data.request_body.is_none())
        && event
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("completion_operation_id"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
}

/// Prompt-side token count for an LLM generation — the full context sent to the
/// model (non-cached input plus both cache buckets, which are disjoint from
/// `input_tokens`). This is the current context-window fill, taken from the most
/// recent generation rather than accumulated across the turn.
pub(crate) fn context_tokens_for_event(event: &Event) -> Option<u32> {
    let EventData::LlmGeneration(data) = &event.data else {
        return None;
    };
    if crate::event_usage::is_auxiliary_generation(event) {
        return None;
    }
    let usage = data.metadata.usage.as_ref()?;
    Some(
        usage
            .input_tokens
            .saturating_add(usage.cache_read_tokens.unwrap_or(0))
            .saturating_add(usage.cache_creation_tokens.unwrap_or(0)),
    )
}

pub(crate) fn context_window(model: &crate::runtime::ModelState) -> Option<u32> {
    let driver = crate::runtime::Provider::from_name(&model.provider_name())?.driver_id()?;
    let profile =
        everruns_contracts::model_profiles::get_model_profile(&driver, &model.model_id())?;
    u32::try_from(profile.limits?.context).ok()
}
