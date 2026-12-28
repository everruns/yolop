// Provider model discovery.
//
// Queries the provider's models API through the everruns drivers
// (`LlmDriver::list_models`), falling back to a direct OpenAI-compatible
// `GET <base>/models` for custom endpoints the drivers decline (Ollama,
// Gemini's OpenAI surface, proxies). Discovered models are enriched with
// the everruns-core model profile registry so the UI can show human-readable
// names and descriptions even when the provider's API returns bare ids.

use crate::config::{Settings, SettingsStore};
use crate::runtime::{Provider, ProviderChoice};
use anyhow::{Context, Result, anyhow};
use everruns_contracts::DiscoveredModel;
use everruns_contracts::model_profiles::get_model_profile;
use everruns_contracts::{DriverId, ProviderEndpoint};
use futures::StreamExt;
use std::collections::HashSet;
use std::sync::Arc;

const MAX_MODELS_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_DISCOVERED_MODELS: usize = 10_000;
const MAX_MODEL_METADATA_BYTES: usize = 4 * 1024;
const MAX_MODEL_CAPABILITIES: usize = 64;

/// One model offered by a provider, ready for display: bare id plus
/// human-readable metadata merged from the provider's API response and the
/// everruns-core profile registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiscoveredProviderModel {
    pub model_id: String,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub context_length: Option<u64>,
}

/// Query the provider's models API for the given choice. Returns `Ok(None)`
/// when the provider (or its custom endpoint) does not support model
/// listing; callers should fall back to curated suggestions in that case.
pub(crate) async fn discover_provider_models(
    choice: &ProviderChoice,
    settings: &Settings,
    store: &Arc<SettingsStore>,
) -> Result<Option<Vec<DiscoveredProviderModel>>> {
    if matches!(choice, ProviderChoice::Sim) {
        return Ok(None);
    }
    let target = match choice.model_with_provider(settings) {
        Ok(target) => target,
        // No Codex login stored: fall back to the curated list instead of
        // surfacing a login error from the picker.
        Err(_) if matches!(choice, ProviderChoice::Codex { .. }) => return Ok(None),
        Err(err) => return Err(err),
    };
    // Yolop never registers Bedrock (no Bedrock driver below) or the llmsim
    // discovery driver; treat discovery as unsupported rather than erroring.
    // 0.17.26 turned `DriverId` into a string-backed id with associated
    // constants (providers are no longer a closed driver enum), so these
    // compare by value rather than matching as patterns.
    if target.provider_type == DriverId::Bedrock || target.provider_type == DriverId::LlmSim {
        return Ok(None);
    }
    #[cfg(test)]
    if let Some(ids) = store
        .test_catalogs
        .lock()
        .unwrap()
        .get(choice.provider_name())
    {
        return Ok(Some(
            ids.iter()
                .map(|id| DiscoveredProviderModel {
                    model_id: id.clone(),
                    display_name: None,
                    description: None,
                    context_length: None,
                })
                .collect(),
        ));
    }
    let config = target.driver_config();
    let registry = crate::runtime::registered_drivers(store.clone());
    let driver = registry.create_chat_driver(&config)?;

    // 0.17.26 hands endpoint + auth policy to the driver per call. Drivers
    // built through the registry come back already bound to their provider's
    // endpoint (the factory wraps them via `Provider::into_boxed_driver`), so
    // the argument here is ignored by the bound wrapper — same as upstream's
    // own `discover_provider_models`.
    let models = complete_provider_model_discovery(
        driver.list_models(&ProviderEndpoint::default()).await?,
        target.base_url.as_deref(),
        target.api_key.as_deref(),
    )
    .await?;
    let Some(models) = models else {
        return Ok(None);
    };
    let models = limit_discovered_models(models);

    // Whatever the provider said about these models is metadata the effort
    // selector and per-turn defaults cannot ask for themselves (they are
    // synchronous); cache it while we have it. Kept before the chat filter so
    // the record matches the catalog, not this call's presentation.
    crate::runtime::discovered_profiles::remember(&target.provider_type, &models);
    let mut models = retain_chat_models(models);
    models.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.model_id.cmp(&b.model_id))
    });
    Ok(Some(enrich_with_profiles(&target.provider_type, models)))
}

/// Bound catalogs returned by both drivers and the direct HTTP fallback before
/// sorting, enriching, or retaining them. Drivers own their HTTP parsing, but
/// their results still must not amplify an oversized catalog in yolop's cache.
fn limit_discovered_models(models: Vec<DiscoveredModel>) -> Vec<DiscoveredModel> {
    models
        .into_iter()
        .filter(|model| {
            !model.model_id.is_empty()
                && !model
                    .model_id
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace())
                && model.model_id.len() <= MAX_MODEL_METADATA_BYTES
                && model
                    .display_name
                    .as_ref()
                    .is_none_or(|value| value.len() <= MAX_MODEL_METADATA_BYTES)
                && model
                    .owned_by
                    .as_ref()
                    .is_none_or(|value| value.len() <= MAX_MODEL_METADATA_BYTES)
                && model.capabilities.len() <= MAX_MODEL_CAPABILITIES
                && model
                    .capabilities
                    .iter()
                    .all(|value| value.len() <= MAX_MODEL_METADATA_BYTES)
                && model.discovered_profile.as_ref().is_none_or(|profile| {
                    profile.name.len() <= MAX_MODEL_METADATA_BYTES
                        && profile.family.len() <= MAX_MODEL_METADATA_BYTES
                        && profile
                            .description
                            .as_ref()
                            .is_none_or(|value| value.len() <= MAX_MODEL_METADATA_BYTES)
                        && profile.supported_parameters.len() <= MAX_MODEL_CAPABILITIES
                        && profile
                            .supported_parameters
                            .iter()
                            .all(|value| value.len() <= MAX_MODEL_METADATA_BYTES)
                })
        })
        .take(MAX_DISCOVERED_MODELS)
        .collect()
}

/// Complete driver discovery for compatible endpoints and normalize ids into
/// the same form chat requests use. Turn preflight shares this path so a
/// driver's `None` cannot bypass a catalog that the endpoint does expose.
pub(crate) async fn complete_provider_model_discovery(
    models: Option<Vec<DiscoveredModel>>,
    base_url: Option<&str>,
    api_key: Option<&str>,
) -> Result<Option<Vec<DiscoveredModel>>> {
    let models = match models {
        Some(models) => Some(models),
        // The everruns drivers decline discovery for unrecognized custom
        // endpoints (Ollama, Gemini's OpenAI-compatible surface, custom
        // OpenRouter proxies). Those endpoints still expose the
        // OpenAI-compatible `GET <base>/models`, so query it directly.
        None => match base_url {
            Some(base_url) => list_openai_compatible_models(base_url, api_key).await?,
            None => None,
        },
    };
    let Some(mut models) = models else {
        return Ok(None);
    };

    for model in &mut models {
        // Gemini's OpenAI-compatible surface reports ids as `models/<id>`;
        // the bare id is what chat calls (and profile lookups) expect.
        if let Some(bare) = model.model_id.strip_prefix("models/") {
            model.model_id = bare.to_string();
        }
    }
    Ok(Some(models))
}

/// Keep only models yolop can actually chat with.
///
/// Since 0.17.24 the drivers no longer filter discovery down to chat models —
/// embedding models are discoverable so they can be configured separately in
/// hosted Everruns. Yolop only ever selects a chat model, so anything that
/// declares capabilities without `chat` is dropped here. An empty capability
/// list means "not reported" (the OpenAI-compatible fallback below, Ollama,
/// proxies) and is kept, so unknown endpoints degrade open rather than
/// presenting an empty picker.
fn retain_chat_models(models: Vec<DiscoveredModel>) -> Vec<DiscoveredModel> {
    models
        .into_iter()
        .filter(|model| {
            model.capabilities.is_empty()
                || model
                    .capabilities
                    .iter()
                    .any(|capability| capability == "chat")
        })
        .collect()
}

const DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn bare_model_id_from_spec(spec: &str) -> &str {
    spec.split_whitespace().next().unwrap_or(spec)
}

/// Explicit switches must never silently substitute a fallback. Startup still
/// permits offline configuration and recovery when discovery is down.
pub(crate) async fn validate_selection(
    choice: &ProviderChoice,
    settings: &Settings,
    store: &Arc<SettingsStore>,
) -> Result<bool> {
    crate::ensure_provider_is_built_in(choice)?;
    choice.model_with_provider(settings)?;
    let provider = choice.provider_name();
    let models = tokio::time::timeout(
        DISCOVERY_TIMEOUT,
        discover_provider_models(choice, settings, store),
    )
    .await
    .map_err(|_| anyhow!("{provider} catalog timed out. Retry or use /provider."))?
    .map_err(|err| catalog_error(provider, &err))?;
    let Some(models) = models else {
        return Ok(false);
    };
    let id = choice.model_id();
    anyhow::ensure!(
        models.iter().any(|model| model.model_id == id),
        "model `{id}` is not available from {provider}; use /model search <query> or /provider"
    );
    Ok(true)
}

pub(crate) fn catalog_error(provider: &str, error: &anyhow::Error) -> anyhow::Error {
    let status = error
        .downcast_ref::<everruns_contracts::error::AgentLoopError>()
        .and_then(|e| e.http_status())
        .or_else(|| {
            error
                .downcast_ref::<reqwest::Error>()
                .and_then(|e| e.status())
                .map(|s| s.as_u16())
        });
    match status {
        Some(code @ (401 | 403)) => anyhow!(
            "{provider} catalog access denied (HTTP {code}). Use /login {provider} or /setup web."
        ),
        Some(429) => {
            anyhow!("{provider} rate limit (HTTP 429). Retry later or switch with /provider.")
        }
        Some(code) => {
            anyhow!("{provider} catalog unavailable (HTTP {code}). Retry or use /provider.")
        }
        None => anyhow!("{provider} catalog unavailable. Check connectivity or /login {provider}."),
    }
}

pub(crate) async fn reconcile_provider_with_catalog(
    choice: ProviderChoice,
    settings: &Settings,
    store: &Arc<SettingsStore>,
    explicit: bool,
) -> Result<(ProviderChoice, Vec<String>)> {
    let discovered = tokio::time::timeout(
        DISCOVERY_TIMEOUT,
        discover_provider_models(&choice, settings, store),
    )
    .await;

    let Ok(Ok(Some(models))) = discovered else {
        return Ok((choice, vec![]));
    };
    if models.is_empty() && !explicit {
        return Ok((choice, vec![]));
    }

    let ids: HashSet<String> = models.iter().map(|m| m.model_id.clone()).collect();
    let model_id = choice.model_id().to_string();
    if ids.contains(&model_id) {
        return Ok((choice, vec![]));
    }

    if explicit {
        return Err(anyhow!(
            "model `{model_id}` is not available from {}; use `yolop config models search <query> --provider {}` to choose an advertised model",
            choice.provider_name(),
            choice.provider_name()
        ));
    }
    let fallback = pick_catalog_fallback(&choice, &ids, &models);
    let note = format!(
        "model \"{model_id}\" not available on {}; using {} instead",
        choice.provider_name(),
        fallback.label()
    );
    Ok((fallback, vec![note]))
}

fn pick_catalog_fallback(
    choice: &ProviderChoice,
    ids: &HashSet<String>,
    models: &[DiscoveredProviderModel],
) -> ProviderChoice {
    let provider = choice.provider_name();
    let default =
        ProviderChoice::default_for_provider_name(provider).unwrap_or_else(|_| choice.clone());

    if ids.contains(default.model_id()) {
        return default;
    }

    for suggestion in ProviderChoice::model_suggestions_for_provider(provider) {
        let bare = bare_model_id_from_spec(suggestion);
        if ids.contains(bare)
            && let Ok(resolved) = default.resolve_model_spec(suggestion)
        {
            return resolved;
        }
    }

    if let Some(first) = models.first()
        && let Ok(resolved) = default.resolve_model_spec(&first.model_id)
    {
        return resolved;
    }

    default
}

/// Merge each discovered model with metadata from the everruns-core model
/// profile registry. The core profile wins for descriptions (curated, short);
/// the provider's API response wins for display names (it knows its own
/// catalog best — e.g. OpenRouter's `name` field), with the core profile
/// filling the gap for APIs that return bare ids (e.g. OpenAI).
fn enrich_with_profiles(
    provider_type: &DriverId,
    models: Vec<DiscoveredModel>,
) -> Vec<DiscoveredProviderModel> {
    models
        .into_iter()
        .map(|model| {
            let core_profile = get_model_profile(provider_type, &model.model_id);
            let api_profile = model.discovered_profile;
            let display_name = model
                .display_name
                .filter(|name| !name.is_empty() && *name != model.model_id)
                .or_else(|| core_profile.as_ref().map(|profile| profile.name.clone()));
            let description = core_profile
                .as_ref()
                .and_then(|profile| profile.description.clone())
                .or_else(|| {
                    api_profile
                        .as_ref()
                        .and_then(|profile| profile.description.clone())
                });
            let context_length = api_profile
                .as_ref()
                .and_then(|p| p.limits.as_ref())
                .or_else(|| core_profile.as_ref().and_then(|p| p.limits.as_ref()))
                .and_then(|limits| u64::try_from(limits.context).ok())
                .filter(|n| *n > 0);
            DiscoveredProviderModel {
                model_id: model.model_id,
                display_name,
                description,
                context_length,
            }
        })
        .collect()
}

#[derive(serde::Deserialize)]
struct OpenAiCompatibleModelsResponse {
    data: Vec<OpenAiCompatibleModel>,
}

#[derive(serde::Deserialize)]
struct OpenAiCompatibleModel {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    context_length: Option<i32>,
    #[serde(default)]
    created: Option<i64>,
    #[serde(default)]
    owned_by: Option<String>,
}

/// Discovery fallback for OpenAI-compatible endpoints the everruns drivers
/// don't recognize: `GET <base>/models` with bearer auth.
async fn list_openai_compatible_models(
    base_url: &str,
    api_key: Option<&str>,
) -> Result<Option<Vec<DiscoveredModel>>> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut request = reqwest::Client::new().get(&url);
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let response = request
        .send()
        .await
        .with_context(|| format!("fetch models from {url}"))?;
    if matches!(response.status().as_u16(), 404 | 405 | 501) {
        return Ok(None);
    }
    let response = response.error_for_status()?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_MODELS_RESPONSE_BYTES as u64)
    {
        return Err(anyhow!("models API at {url} returned too much data"));
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("read models response from {url}"))?;
        if body.len().saturating_add(chunk.len()) > MAX_MODELS_RESPONSE_BYTES {
            return Err(anyhow!("models API at {url} returned too much data"));
        }
        body.extend_from_slice(&chunk);
    }
    let parsed: OpenAiCompatibleModelsResponse = serde_json::from_slice(&body)
        .with_context(|| format!("parse models response from {url}"))?;
    let models = parsed
        .data
        .into_iter()
        .map(|model| DiscoveredModel {
            created_at: model
                .created
                .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0)),
            display_name: model.name,
            owned_by: model.owned_by,
            model_id: model.id.clone(),
            // The bare OpenAI-compatible `/models` shape reports no service
            // capabilities; leave it empty so `retain_chat_models` keeps them.
            capabilities: Vec::new(),
            discovered_profile: model.context_length.filter(|n| *n > 0).map(|context| {
                let mut profile = everruns_contracts::ModelProfile::minimal(&model.id);
                profile.limits = Some(everruns_contracts::ModelLimits {
                    context,
                    input: None,
                    output: 0,
                    max_media: None,
                });
                profile
            }),
        })
        .take(MAX_DISCOVERED_MODELS)
        .collect();
    Ok(Some(models))
}

pub(crate) fn provider_is_usable(settings: &Settings, provider: &str) -> bool {
    match provider {
        "llmsim" => true,
        // Suspended for security (see src/drivers/local.rs): the driver always
        // errors, so no weights state makes the provider usable. Reporting
        // false keeps automatic fallback (notably ACP's, which must land on
        // something that answers) from installing a guaranteed-error provider.
        // Restore the weights gate when the engine returns.
        "local" => false,
        "ollama" => provider_env_present("ollama") || settings.has_token("ollama"),
        "custom" => crate::runtime::custom_base_url(settings).is_some(),
        "codex" => provider_env_present("codex") || settings.has_codex_auth(),
        _ => provider_env_present(provider) || settings.has_token(provider),
    }
}

/// Whether any real provider is connected. `llmsim` is excluded: it always
/// answers, but it is the offline stand-in rather than a provider the user
/// signed in to, so a workspace with nothing but `llmsim` still needs setup.
pub(crate) fn any_provider_connected(settings: &Settings) -> bool {
    crate::runtime::SUPPORTED_PROVIDERS
        .iter()
        .any(|provider| *provider != "llmsim" && provider_is_usable(settings, provider))
}

fn provider_env_present(provider: &str) -> bool {
    let names: &[&str] = Provider::from_name(provider)
        .map(|p| p.presence_env_vars())
        .unwrap_or(&[]);
    names.iter().any(|name| {
        std::env::var(name)
            .map(|value| !value.is_empty())
            .unwrap_or(false)
    })
}

/// One bounded chat request using the host's drivers, without a tool loop.
pub(crate) async fn ping_model(
    choice: &ProviderChoice,
    settings: std::sync::Arc<crate::config::SettingsStore>,
) -> Result<()> {
    use everruns_contracts::{LlmCallConfig, Message, MessageRole};
    crate::ensure_provider_is_built_in(choice)?;
    let target = choice.model_with_provider(&settings.snapshot())?;
    let mut registry = crate::runtime::registered_drivers(settings);
    everruns_llmsim::register_driver(&mut registry);
    let config = target.driver_config();
    let driver = registry.create_chat_driver(&config)?;
    let mut call = LlmCallConfig::new(target.model);
    // Reasoning tokens share this allowance on some providers. Tiny answer-only
    // caps can exhaust it before a reasoning model emits even a short pong.
    call.max_tokens = Some(1024);
    call.reasoning_effort = choice
        .reasoning_effort()
        .map(|effort| {
            everruns_contracts::ReasoningEffort::parse(effort)
                .ok_or_else(|| anyhow!("unknown reasoning effort `{effort}`"))
        })
        .transpose()?;
    call.limits = everruns_contracts::turn_collector::TurnLimits::default()
        .with_total(std::time::Duration::from_secs(60))
        .with_first_event(std::time::Duration::from_secs(30))
        .with_max_response_bytes(64 * 1024)
        .requiring_terminal_event();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        driver.chat_completion(
            &ProviderEndpoint::default(),
            vec![Message::text(MessageRole::User, "Reply briefly with pong.")],
            &call,
        ),
    )
    .await
    .map_err(|_| anyhow!("model ping timed out after 60s"))??;
    anyhow::ensure!(
        !response.text.trim().is_empty(),
        "model ping returned no answer text"
    );
    anyhow::ensure!(
        response.tool_calls.as_ref().is_none_or(Vec::is_empty),
        "model ping returned tool calls without tools"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_is_unusable_while_the_engine_is_suspended() {
        // Regression guard: `local` was reported usable whenever the engine was
        // compiled in, which put it ahead of `llmsim` in ACP's automatic
        // fallback and handed the session a provider whose first turn fails.
        // While the engine is suspended for security, the driver always
        // errors, so `local` must never be offered for fallback, weights or
        // no weights.
        let settings = Settings::default();
        assert!(
            !provider_is_usable(&settings, "local"),
            "local must not be offered for fallback while its driver is disabled"
        );
    }

    fn bare_discovered(model_id: &str) -> DiscoveredModel {
        DiscoveredModel {
            model_id: model_id.to_string(),
            display_name: None,
            created_at: None,
            owned_by: None,
            capabilities: vec!["chat".to_string()],
            discovered_profile: None,
        }
    }

    fn discovered_with_capabilities(model_id: &str, capabilities: &[&str]) -> DiscoveredModel {
        let mut model = bare_discovered(model_id);
        model.capabilities = capabilities.iter().map(|c| c.to_string()).collect();
        model
    }

    #[test]
    fn embedding_models_are_excluded_from_chat_discovery() {
        // 0.17.24 stopped filtering driver discovery down to chat models so
        // embedding models could be configured separately upstream. Yolop only
        // ever picks a chat model, so an embeddings-only entry must not reach
        // the picker — nor `pick_catalog_fallback`, which can auto-select the
        // newest discovered model.
        let models = vec![
            discovered_with_capabilities("text-embedding-3-large", &["embeddings"]),
            discovered_with_capabilities("gpt-5.5", &["chat"]),
        ];

        let kept = retain_chat_models(models);

        assert_eq!(
            kept.iter().map(|m| m.model_id.as_str()).collect::<Vec<_>>(),
            vec!["gpt-5.5"]
        );
    }

    #[test]
    fn models_without_declared_capabilities_are_kept() {
        // The OpenAI-compatible fallback and any driver that does not report
        // capabilities leave the list empty; treat unknown as usable rather
        // than silently emptying the picker for Ollama and proxy endpoints.
        let kept = retain_chat_models(vec![discovered_with_capabilities("llama3.3", &[])]);

        assert_eq!(kept.len(), 1);
    }

    #[test]
    fn discovery_limits_catalog_count_and_metadata() {
        let mut oversized = bare_discovered(&"x".repeat(MAX_MODEL_METADATA_BYTES + 1));
        oversized.capabilities.clear();
        let models = std::iter::once(oversized)
            .chain((0..=MAX_DISCOVERED_MODELS).map(|index| {
                let mut model = bare_discovered(&format!("model-{index}"));
                model.capabilities.clear();
                model
            }))
            .collect();

        let limited = limit_discovered_models(models);

        assert_eq!(limited.len(), MAX_DISCOVERED_MODELS);
        assert!(
            limited
                .iter()
                .all(|model| model.model_id.len() <= MAX_MODEL_METADATA_BYTES)
        );
    }

    fn test_store() -> Arc<SettingsStore> {
        let temp = tempfile::tempdir().unwrap();
        Arc::new(SettingsStore::open(temp.path().join("settings.toml")))
    }

    #[tokio::test]
    async fn catalog_failures_distinguish_missing_routes_from_rejected_requests() {
        for (status, advice) in [
            (401, "/login ollama"),
            (403, "/login ollama"),
            (429, "rate limit"),
            (503, "catalog unavailable"),
            (404, ""),
            (405, ""),
            (501, ""),
        ] {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let choice = ProviderChoice::Ollama {
                model: "fixture".into(),
                base_url: format!("http://{}/v1", server.server_addr()),
                reasoning_effort: None,
            };
            let task = std::thread::spawn(move || {
                let request = server
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                assert_eq!(request.url(), "/v1/models");
                request
                    .respond(
                        tiny_http::Response::from_string("secret from gateway")
                            .with_status_code(status),
                    )
                    .unwrap();
            });
            let result = validate_selection(&choice, &Settings::default(), &test_store()).await;
            task.join().unwrap();
            if advice.is_empty() {
                assert!(!result.unwrap());
            } else {
                let message = result.unwrap_err().to_string();
                assert!(message.contains(advice), "{message}");
                assert!(message.contains(&status.to_string()));
                assert!(!message.contains("secret"));
            }
        }
        let message = catalog_error("custom", &anyhow!("secret")).to_string();
        assert!(message.contains("connectivity"));
        assert!(!message.contains("secret"));
    }

    #[tokio::test]
    async fn discovery_is_unsupported_for_llmsim() {
        // The offline simulator has no models API; discovery must signal
        // "unsupported" (not error) so callers keep their curated lists.
        let result =
            discover_provider_models(&ProviderChoice::Sim, &Settings::default(), &test_store())
                .await
                .expect("llmsim discovery should not error");
        assert!(result.is_none());
    }

    #[test]
    fn enrichment_fills_names_and_descriptions_from_core_profiles() {
        // OpenAI's models API returns bare ids; the core profile registry
        // supplies the human-readable name and description.
        let enriched = enrich_with_profiles(&DriverId::OpenAI, vec![bare_discovered("gpt-5.5")]);

        assert_eq!(enriched.len(), 1);
        assert_eq!(enriched[0].model_id, "gpt-5.5");
        assert_eq!(enriched[0].display_name.as_deref(), Some("GPT-5.5"));
        assert!(
            enriched[0]
                .description
                .as_deref()
                .is_some_and(|description| description.contains("reasoning model")),
            "core profile description should be carried over: {:?}",
            enriched[0].description
        );
    }

    #[test]
    fn enrichment_prefers_api_display_name_over_core_profile() {
        let mut model = bare_discovered("gpt-5.5");
        model.display_name = Some("GPT-5.5 (via gateway)".to_string());

        let enriched = enrich_with_profiles(&DriverId::OpenAI, vec![model]);

        assert_eq!(
            enriched[0].display_name.as_deref(),
            Some("GPT-5.5 (via gateway)")
        );
    }

    #[test]
    fn pick_catalog_fallback_prefers_provider_default_when_available() {
        use super::pick_catalog_fallback;
        use std::collections::HashSet;

        let choice = ProviderChoice::default_for_provider_name("openai").unwrap();
        let ids: HashSet<String> = ["gpt-6.2-sol", "gpt-4o"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let models = vec![
            DiscoveredProviderModel {
                model_id: "gpt-4o".to_string(),
                display_name: None,
                description: None,
                context_length: None,
            },
            DiscoveredProviderModel {
                model_id: "gpt-6.2-sol".to_string(),
                display_name: None,
                description: None,
                context_length: None,
            },
        ];

        let unavailable = ProviderChoice::OpenAi {
            model: "gpt-4o-mini".to_string(),
            reasoning_effort: Some("medium".to_string()),
        };
        let fallback = pick_catalog_fallback(&unavailable, &ids, &models);
        assert_eq!(fallback.label(), choice.label());
    }

    #[test]
    fn pick_catalog_fallback_rejects_model_ids_with_terminal_controls() {
        let choice = ProviderChoice::default_for_provider_name("openai").unwrap();
        let malicious_id = "evil\u{1b}]52;c;Y2xpcGJvYXJk\u{7}";
        let ids = HashSet::from([malicious_id.to_string()]);
        let models = vec![DiscoveredProviderModel {
            model_id: malicious_id.to_string(),
            display_name: None,
            description: None,
            context_length: None,
        }];

        let fallback = pick_catalog_fallback(&choice, &ids, &models);

        assert_eq!(fallback.label(), choice.label());
        assert!(!fallback.model_id().chars().any(char::is_control));
    }

    #[test]
    fn enrichment_keeps_unknown_models_with_bare_ids() {
        let enriched = enrich_with_profiles(
            &DriverId::OpenAI,
            vec![bare_discovered("totally-new-model")],
        );

        assert_eq!(enriched[0].model_id, "totally-new-model");
        assert!(enriched[0].display_name.is_none());
        assert!(enriched[0].description.is_none());
    }

    /// Drivers decline listing for unrecognized custom endpoints (here: a
    /// localhost "Ollama"); discovery must then query the OpenAI-compatible
    /// `GET <base>/models` itself.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn discovery_falls_back_to_openai_compatible_endpoint() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().expect("mock server addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = r#"{"object":"list","data":[
                {"id":"llama3.2:latest","object":"model","created":1700000000,"owned_by":"library"},
                {"id":"models/qwen3","object":"model"}
            ]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len(),
            );
            stream
                .write_all(response.as_bytes())
                .expect("write response");
        });

        let provider = ProviderChoice::Ollama {
            model: "llama3.2".to_string(),
            base_url: format!("http://{addr}/v1"),
            reasoning_effort: None,
        };
        let models = discover_provider_models(&provider, &Settings::default(), &test_store())
            .await
            .expect("fallback discovery should succeed")
            .expect("openai-compatible endpoint lists models");
        server.join().expect("mock server thread");

        let ids: Vec<&str> = models.iter().map(|m| m.model_id.as_str()).collect();
        assert!(ids.contains(&"llama3.2:latest"), "ids: {ids:?}");
        // Gemini-style `models/` prefixes are normalized to bare ids.
        assert!(ids.contains(&"qwen3"), "ids: {ids:?}");
    }

    /// The driver path is the one 0.17.24 changed, and it cannot be mocked:
    /// the OpenAI driver deliberately declines discovery for custom base URLs,
    /// so a localhost mock always falls through to the OpenAI-compatible
    /// branch instead. Only a live hosted endpoint exercises the branch that
    /// reports `capabilities`, so the embedding-exclusion proof lives here.
    /// Resolve a provider API key for a live test, mirroring
    /// `tests/integration.rs`'s helper of the same name.
    ///
    /// Returns `None` (the caller then returns early) when the key is absent,
    /// so a plain `cargo test` stays offline without `#[ignore]` — an ignored
    /// test is one nothing ever runs. `YOLOP_REQUIRE_LIVE_TESTS=1` turns a
    /// missing key into a hard failure so a misconfigured secret cannot report
    /// a false green. Presence check only: the value is never read into memory.
    fn live_key_or_skip(var: &str) -> Option<()> {
        if std::env::var_os(var).is_some_and(|value| !value.is_empty()) {
            return Some(());
        }
        assert!(
            std::env::var_os("YOLOP_REQUIRE_LIVE_TESTS").is_none(),
            "{var} is required when YOLOP_REQUIRE_LIVE_TESTS is set"
        );
        eprintln!("skipping live test: {var} not set");
        None
    }

    #[tokio::test]
    async fn discovery_openai_live_excludes_embedding_models() {
        let Some(_) = live_key_or_skip("OPENAI_API_KEY") else {
            return;
        };
        let provider = ProviderChoice::default_for_provider_name("openai").unwrap();
        let models = discover_provider_models(&provider, &Settings::default(), &test_store())
            .await
            .expect("openai discovery should succeed")
            .expect("openai supports model listing");

        assert!(!models.is_empty(), "openai should report models");
        let embeddings: Vec<&str> = models
            .iter()
            .map(|m| m.model_id.as_str())
            .filter(|id| id.starts_with("text-embedding-"))
            .collect();
        assert!(
            embeddings.is_empty(),
            "embedding models must not reach the chat picker: {embeddings:?}"
        );
    }

    #[tokio::test]
    async fn discovery_openrouter_live() {
        let Some(_) = live_key_or_skip("OPENROUTER_API_KEY") else {
            return;
        };
        let provider = ProviderChoice::default_for_provider_name("openrouter").unwrap();
        let models = discover_provider_models(&provider, &Settings::default(), &test_store())
            .await
            .expect("openrouter discovery should succeed")
            .expect("openrouter supports model listing");
        assert!(!models.is_empty(), "openrouter should report models");
        assert!(
            models.iter().all(|m| !m.model_id.is_empty()),
            "every discovered model needs an id"
        );
    }

    #[tokio::test]
    async fn codex_without_login_returns_none() {
        // Without a stored login there is nothing to list with: discovery
        // must signal "no catalog" (not an error) so callers keep the
        // curated Codex list. Skip when a personal token is configured so a
        // real login never triggers network access in tests.
        if std::env::var("CODEX_ACCESS_TOKEN").is_ok() {
            return;
        }
        let choice = ProviderChoice::default_for_provider_name("codex").unwrap();
        let discovered = discover_provider_models(&choice, &Settings::default(), &test_store())
            .await
            .expect("codex discovery without login should not error");
        assert!(discovered.is_none());
    }
}
