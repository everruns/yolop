//! The model list: one ordered, cross-provider menu of the models a user
//! actually switches between.
//!
//! Providers publish hundreds of models. Before this capability, `/model`
//! showed one provider's whole catalog and ACP was offered every discovered
//! model of every credentialed provider, which is a catalog, not a choice. The
//! list is the choice: `[[models]]` in settings (see
//! [`crate::config::model_list`]), served to the `/model` picker, the status
//! bar, and ACP's `session/set_config_option` model options.
//!
//! Administration follows the attached-CLI pattern extensions and session
//! coordination use (`knowledge/specs/conversational-control.md`): `yolop
//! config models ...` rather than model tools, so the agent can edit the list
//! on request without the schemas costing prompt budget every turn. `yolop
//! The persistent `config` command delegates catalog operations here. Runtime switching
//! remains on the existing `models` control route and uses
//! [`SetupController::change_provider`], the same call `/setup provider <name> <model>` makes.

use crate::capabilities::host::SetupController;
use crate::capabilities::model_discovery::{
    discover_provider_models, ping_model, provider_is_usable,
};
use crate::config::SettingsStore;
use crate::config::model_list::{ModelEntry, default_models};
use crate::control::{ControlCapability, ControlRequest, ControlResponse, ControlRoute};
use crate::runtime::ProviderChoice;
use crate::runtime::SUPPORTED_PROVIDERS;
use async_trait::async_trait;
use clap::{Args, Subcommand};
use everruns_contracts::ReasoningEffort;
use everruns_core::{Capability, CapabilityStatus, ToolExecutionResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) const MODEL_LIST_CAPABILITY_ID: &str = "model_list";

const MAX_SEARCH_RESULTS: usize = 50;
// Keep room for the attached-control envelope and rendered output.
const MAX_SEARCH_RESULT_BYTES: usize = 16 * 1024;

/// A constant so the shared `yolop` prompt block can be measured against
/// the always-on prompt budget without constructing a session.
pub(crate) const MODEL_LIST_CONTROL_ROUTE: ControlRoute = ControlRoute {
    resource: "models",
    cli_subcommand: "config",
    summary: "inspect or change persistent settings and manage models",
};

#[derive(Subcommand, Debug)]
pub(crate) enum ModelsCliCommand {
    /// Show the model list.
    #[command(
        after_help = "Examples:\n  See the menu with credentials status:\n    yolop config models list\n\n  Only models you can use now:\n    yolop config models list --connected"
    )]
    List {
        /// Emit the full machine-readable result.
        #[arg(long)]
        json: bool,
        /// Show only entries whose provider has a credential.
        #[arg(long)]
        connected: bool,
    },
    /// Add a model to the list.
    #[command(
        after_help = "Examples:\n  Add a labeled model at the end of the menu:\n    yolop config models add codex gpt-5.6-sol --label sol\n\n  Add a high-effort entry as the first choice:\n    yolop config models add openai gpt-5.6 --effort high --position 1"
    )]
    Add(AddArgs),
    /// Remove a model from the list.
    #[command(
        after_help = "Examples:\n  Drop an entry from the menu:\n    yolop config models rm codex/gpt-5.6-sol"
    )]
    Rm {
        /// `provider/model`, `provider:model`, or a model id unique in the list.
        model: String,
    },
    /// Move a model to a different position (1-based).
    #[command(
        after_help = "Examples:\n  Make an entry the first choice:\n    yolop config models move codex/gpt-5.6-sol 1"
    )]
    Move {
        /// `provider/model`, `provider:model`, or a model id unique in the list.
        model: String,
        /// New 1-based position.
        position: usize,
    },
    /// Search a provider catalog by model id or name.
    #[command(
        after_help = "Examples:\n  Discover exact IDs in a provider catalog:\n    yolop config models search nemotron --provider openrouter"
    )]
    Search {
        query: String,
        /// Provider to search (default: configured or auto-detected provider).
        #[arg(long)]
        provider: Option<String>,
    },
    /// Send one small, chargeable ping without tools or session history.
    #[command(
        after_help = "Examples:\n  Test an exact provider/model target:\n    yolop config models test openrouter/nvidia/nemotron-3-ultra-550b-a55b:free\n\n  Test a model from your menu by label:\n    yolop config models test review"
    )]
    Test {
        /// A listed reference or label, or an unlisted `provider/model`.
        model: String,
    },
    /// Restore the built-in default list.
    #[command(after_help = "Examples:\n  Throw away menu edits:\n    yolop config models reset")]
    Reset,
}

#[derive(Args, Debug)]
pub(crate) struct AddArgs {
    /// Provider the model is reached through.
    provider: String,
    /// Provider-relative model id (`gpt-5.6-sol`, `anthropic/claude-opus-4-8`).
    model: String,
    /// Reasoning effort to apply with this entry.
    #[arg(long)]
    effort: Option<String>,
    /// Display name shown instead of `provider/model`.
    #[arg(long)]
    label: Option<String>,
    /// 1-based position to insert at (default: end of the list).
    #[arg(long)]
    position: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum ModelListAction {
    List {
        json: bool,
        /// Show only entries whose provider has a credential. The listing
        /// otherwise shows every entry, marking the ones needing sign-in:
        /// hiding a row from the command that edits it is how a user loses
        /// track of their own list. The credential filter belongs to the
        /// *offered* menu (`offered_models`), not to this listing.
        connected: bool,
    },
    Add {
        provider: String,
        model: String,
        effort: Option<String>,
        label: Option<String>,
        position: Option<usize>,
    },
    Rm {
        model: String,
    },
    Move {
        model: String,
        position: usize,
    },
    Use {
        model: String,
    },
    Search {
        query: String,
        provider: Option<String>,
    },
    Test {
        model: String,
    },
    Reset,
}

impl From<ModelsCliCommand> for ModelListAction {
    fn from(command: ModelsCliCommand) -> Self {
        match command {
            ModelsCliCommand::List { json, connected } => Self::List { json, connected },
            ModelsCliCommand::Add(args) => Self::Add {
                provider: args.provider,
                model: args.model,
                effort: args.effort,
                label: args.label,
                position: args.position,
            },
            ModelsCliCommand::Rm { model } => Self::Rm { model },
            ModelsCliCommand::Move { model, position } => Self::Move { model, position },
            ModelsCliCommand::Search { query, provider } => Self::Search { query, provider },
            ModelsCliCommand::Test { model } => Self::Test { model },
            ModelsCliCommand::Reset => Self::Reset,
        }
    }
}

pub(crate) struct ModelListCapability {
    settings: Arc<SettingsStore>,
    /// Present only when the capability runs inside a live session. The
    /// detached CLI can edit the list (an ordinary global-settings write) but
    /// cannot switch a session that does not exist.
    controller: Option<SetupController>,
}

impl ModelListCapability {
    pub(crate) fn new(settings: Arc<SettingsStore>, controller: Option<SetupController>) -> Self {
        Self {
            settings,
            controller,
        }
    }

    /// Resolve a user-supplied model reference against the list.
    ///
    /// Accepts `provider/model`, `provider:model`, or a bare model id when it
    /// names exactly one entry — ambiguity is an error rather than a guess,
    /// because the whole point of the list is that one model can be reachable
    /// through more than one provider.
    pub(crate) fn find(models: &[ModelEntry], reference: &str) -> Result<usize, String> {
        let reference = reference.trim();
        if reference.is_empty() {
            return Err("name a model from the list; run `yolop config models list`".to_string());
        }
        let qualified = |entry: &ModelEntry| {
            let key = entry.key();
            reference == key || reference == format!("{}/{}", entry.provider, entry.model)
        };
        if let Some(index) = models.iter().position(qualified) {
            return Ok(index);
        }
        let labels: Vec<usize> = models
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.label.as_deref() == Some(reference))
            .map(|(index, _)| index)
            .collect();
        match labels.as_slice() {
            [index] => return Ok(*index),
            [] => {}
            _ => return Err(format!("model label `{reference}` is ambiguous")),
        }
        let matches: Vec<usize> = models
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.model == reference)
            .map(|(index, _)| index)
            .collect();
        match matches.as_slice() {
            [index] => Ok(*index),
            [] => Err(format!(
                "`{reference}` is not on the model list; run `yolop config models list`, or add it with `yolop config models add <provider> {reference}`"
            )),
            _ => {
                let providers: Vec<&str> = matches
                    .iter()
                    .map(|index| models[*index].provider.as_str())
                    .collect();
                Err(format!(
                    "`{reference}` is on the list for {}; qualify it as `<provider>/{reference}`",
                    providers.join(" and ")
                ))
            }
        }
    }

    fn use_reference(reference: &str) -> (&str, Option<&str>) {
        reference
            .rsplit_once(':')
            .filter(|(_, effort)| ReasoningEffort::parse(effort).is_some())
            .map_or((reference, None), |(model, effort)| (model, Some(effort)))
    }

    fn entry_json(&self, entry: &ModelEntry, index: usize, usable: bool, current: bool) -> Value {
        json!({
            "position": index + 1,
            "provider": entry.provider,
            "model": entry.model,
            "effort": entry.effort,
            "label": entry.label,
            "display": entry.display(),
            "connected": usable,
            "current": current,
        })
    }

    fn current_key(&self) -> Option<String> {
        let controller = self.controller.as_ref()?;
        let choice = controller.current_choice();
        Some(format!("{}:{}", choice.provider_name(), choice.model_id()))
    }

    fn list_value(&self, all: bool) -> Value {
        let settings = self.settings.snapshot();
        let current = self.current_key();
        let models = settings.model_list();
        let entries: Vec<Value> = models
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let usable = provider_is_usable(&settings, &entry.provider);
                let is_current = current.as_deref() == Some(entry.key().as_str());
                (entry, index, usable, is_current)
            })
            .filter(|(_, _, usable, is_current)| all || *usable || *is_current)
            .map(|(entry, index, usable, is_current)| {
                self.entry_json(entry, index, usable, is_current)
            })
            .collect();
        json!({
            "models": entries,
            "configured": !settings.models.is_empty(),
            "hidden": models.len() - entries.len(),
        })
    }

    /// Read the list, change it, write the whole thing back. Every mutation
    /// goes through here so ordering is explicit and there is one write path.
    fn write(&self, models: Vec<ModelEntry>) -> Result<(), String> {
        self.settings
            .set_models(models)
            .map_err(|err| format!("could not save the model list: {err}"))
    }

    pub(crate) async fn manage(
        &self,
        args: &str,
        current: &ProviderChoice,
    ) -> Result<String, String> {
        let (verb, target) = args
            .trim()
            .split_once(char::is_whitespace)
            .unwrap_or((args.trim(), ""));
        let target = target.trim();
        let action = match verb {
            "" | "list" => ModelListAction::List {
                json: false,
                connected: false,
            },
            "add" => {
                let (provider, model) = target
                    .split_once('/')
                    .ok_or("Use /model add provider/model")?;
                ModelListAction::Add {
                    provider: provider.into(),
                    model: model.into(),
                    label: None,
                    effort: None,
                    position: None,
                }
            }
            "remove" | "rm" => ModelListAction::Rm {
                model: target.into(),
            },
            "move" => {
                let (model, position) = target
                    .rsplit_once(' ')
                    .ok_or("Use /model move provider/model position")?;
                ModelListAction::Move {
                    model: model.into(),
                    position: position.parse().map_err(|_| "Expected a position")?,
                }
            }
            "search" => {
                let (query, provider) = target
                    .rsplit_once(" --provider ")
                    .unwrap_or((target, current.provider_name()));
                ModelListAction::Search {
                    query: query.into(),
                    provider: Some(provider.into()),
                }
            }
            "test" => ModelListAction::Test {
                model: if target.is_empty() {
                    format!("{}/{}", current.provider_name(), current.model_id())
                } else {
                    target.into()
                },
            },
            _ => ModelListAction::Use { model: args.into() },
        };
        let response = ControlResponse::from_tool_result(self.execute_action(&action).await);
        let text = render_response(&action, &response);
        if response.ok { Ok(text) } else { Err(text) }
    }

    pub(crate) async fn execute_cli_request(&self, request: &ControlRequest) -> anyhow::Result<()> {
        let action = serde_json::from_value::<ModelListAction>(request.action.clone())?;
        if matches!(action, ModelListAction::Use { .. }) {
            anyhow::bail!(
                "switching models requires a running Yolop session; invoke the command through that session's Bash"
            );
        }
        let response = ControlResponse::from_tool_result(self.execute_action(&action).await);
        let rendered = self.render_control(&request.action, &response);
        if response.ok {
            println!("{rendered}");
            Ok(())
        } else {
            anyhow::bail!(rendered)
        }
    }

    pub(crate) async fn execute_action(&self, action: &ModelListAction) -> ToolExecutionResult {
        let mut models = self.settings.snapshot().model_list();
        match action {
            ModelListAction::List { connected, .. } => {
                ToolExecutionResult::Success(self.list_value(!*connected))
            }
            ModelListAction::Add {
                provider,
                model,
                effort,
                label,
                position,
            } => {
                let provider = provider.trim();
                if !SUPPORTED_PROVIDERS.contains(&provider) {
                    return ToolExecutionResult::tool_error(format!(
                        "unknown provider `{provider}`; expected one of {}",
                        SUPPORTED_PROVIDERS.join(", ")
                    ));
                }
                let model = model.trim();
                if model.is_empty() {
                    return ToolExecutionResult::tool_error("model id is required");
                }
                let entry = ModelEntry {
                    provider: provider.to_string(),
                    model: model.to_string(),
                    effort: effort.clone(),
                    label: label.clone(),
                };
                // Adding a model already on the list updates it in place rather
                // than growing a duplicate row in the picker.
                if let Some(existing) = models.iter_mut().find(|item| item.key() == entry.key()) {
                    *existing = entry.clone();
                } else {
                    let at = position
                        .map(|position| position.saturating_sub(1).min(models.len()))
                        .unwrap_or(models.len());
                    models.insert(at, entry.clone());
                }
                if let Err(error) = self.write(models) {
                    return ToolExecutionResult::tool_error(error);
                }
                ToolExecutionResult::Success(json!({
                    "added": entry.display(),
                    "models": self.list_value(true)["models"],
                }))
            }
            ModelListAction::Rm { model } => {
                let index = match Self::find(&models, model) {
                    Ok(index) => index,
                    Err(error) => return ToolExecutionResult::tool_error(error),
                };
                let removed = models.remove(index);
                if let Err(error) = self.write(models) {
                    return ToolExecutionResult::tool_error(error);
                }
                ToolExecutionResult::Success(json!({
                    "removed": removed.display(),
                    "models": self.list_value(true)["models"],
                }))
            }
            ModelListAction::Move { model, position } => {
                let index = match Self::find(&models, model) {
                    Ok(index) => index,
                    Err(error) => return ToolExecutionResult::tool_error(error),
                };
                if *position == 0 || *position > models.len() {
                    return ToolExecutionResult::tool_error(format!(
                        "position must be between 1 and {}",
                        models.len()
                    ));
                }
                let entry = models.remove(index);
                models.insert(position - 1, entry.clone());
                if let Err(error) = self.write(models) {
                    return ToolExecutionResult::tool_error(error);
                }
                ToolExecutionResult::Success(json!({
                    "moved": entry.display(),
                    "position": position,
                    "models": self.list_value(true)["models"],
                }))
            }
            ModelListAction::Use { model } => {
                let (reference, effort) = Self::use_reference(model);
                let index = match Self::find(&models, reference) {
                    Ok(index) => index,
                    Err(error) => return ToolExecutionResult::tool_error(error),
                };
                let entry = &models[index];
                let Some(controller) = &self.controller else {
                    return ToolExecutionResult::tool_error(
                        "switching models requires a running Yolop session; invoke the existing `models use` control route through that session",
                    );
                };
                // One implementation: this is exactly what `/setup provider
                // <name> <model> [effort]` does, so provider and model switch
                // together and persist the same way.
                let spec = effort
                    .map(|effort| format!("{} {effort}", entry.model))
                    .unwrap_or_else(|| entry.spec());
                let result = controller
                    .change_provider(&format!("{} {spec}", entry.provider))
                    .await;
                match result {
                    Ok(command) if command.success => ToolExecutionResult::Success(json!({
                        "using": entry.display(),
                        "detail": command.message,
                    })),
                    Ok(command) => ToolExecutionResult::tool_error(command.message),
                    Err(error) => ToolExecutionResult::tool_error(error.to_string()),
                }
            }
            ModelListAction::Search { query, provider } => {
                let snapshot = self.settings.snapshot();
                let result = async {
                    let choice = match provider.as_deref().or(snapshot.default_provider.as_deref())
                    {
                        Some(name) => ProviderChoice::default_for_provider_name(name)?,
                        None => ProviderChoice::from_env_or_settings(&snapshot),
                    };
                    let query = query.trim().to_lowercase();
                    anyhow::ensure!(!query.is_empty(), "search query is required");
                    let catalog = tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        discover_provider_models(&choice, &snapshot, &self.settings),
                    )
                    .await
                    .map_err(|_| anyhow::anyhow!("model catalog search timed out after 10s"))?
                    .map_err(|err| {
                        super::model_discovery::catalog_error(choice.provider_name(), &err)
                    })?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "{} does not expose a model catalog; run `yolop config models list`",
                            choice.provider_name()
                        )
                    })?;
                    Ok::<_, anyhow::Error>(search_results(choice.provider_name(), &query, catalog))
                }
                .await;
                match result {
                    Ok(value) => ToolExecutionResult::Success(value),
                    Err(error) => {
                        ToolExecutionResult::tool_error(format!("search model catalog: {error:#}"))
                    }
                }
            }
            ModelListAction::Test { model } => {
                let start = std::time::Instant::now();
                let result = async {
                    let choice = resolve_reference(model, &self.settings.snapshot(), None, None)?;
                    ping_model(&choice, self.settings.clone()).await?;
                    Ok::<_, anyhow::Error>(json!({
                        "tested": format!("{}/{}", choice.provider_name(), choice.model_id()),
                        "latency_ms": start.elapsed().as_millis() as u64,
                    }))
                }
                .await;
                match result {
                    Ok(value) => ToolExecutionResult::Success(value),
                    Err(error) => ToolExecutionResult::tool_error(format!(
                        "failed {} ({} ms): {}",
                        terminal_text(model),
                        start.elapsed().as_millis(),
                        crate::runtime::session::turn_failure_message(&format!("{error:#}"))
                    )),
                }
            }
            ModelListAction::Reset => {
                if let Err(error) = self.write(Vec::new()) {
                    return ToolExecutionResult::tool_error(error);
                }
                ToolExecutionResult::Success(json!({
                    "reset": true,
                    "models": self.list_value(true)["models"],
                }))
            }
        }
    }
}

#[async_trait]
impl Capability for ModelListCapability {
    fn id(&self) -> &str {
        MODEL_LIST_CAPABILITY_ID
    }
    fn name(&self) -> &str {
        "Model List"
    }
    fn description(&self) -> &str {
        "The ordered, cross-provider list of models this session offers and switches between."
    }
    fn status(&self) -> CapabilityStatus {
        CapabilityStatus::Available
    }
    fn category(&self) -> Option<&str> {
        Some("Examples")
    }
}

#[async_trait]
impl ControlCapability for ModelListCapability {
    fn control_route(&self) -> ControlRoute {
        MODEL_LIST_CONTROL_ROUTE
    }
    async fn execute_control(&self, action: &Value) -> ToolExecutionResult {
        match serde_json::from_value::<ModelListAction>(action.clone()) {
            Ok(action) => self.execute_action(&action).await,
            Err(error) => {
                ToolExecutionResult::tool_error(format!("invalid model list action: {error}"))
            }
        }
    }
    fn render_control(&self, action: &Value, response: &ControlResponse) -> String {
        serde_json::from_value::<ModelListAction>(action.clone())
            .map(|action| render_response(&action, response))
            .unwrap_or_else(|_| response.render_default())
    }
}

fn search_results(
    provider: &str,
    query: &str,
    catalog: Vec<crate::capabilities::model_discovery::DiscoveredProviderModel>,
) -> Value {
    let mut matches = Vec::new();
    let mut total = 0;
    let mut bytes = 0;
    for model in catalog {
        if !model.model_id.to_lowercase().contains(query)
            && !model
                .display_name
                .as_ref()
                .is_some_and(|name| name.to_lowercase().contains(query))
        {
            continue;
        }
        total += 1;
        if matches.len() == MAX_SEARCH_RESULTS {
            continue;
        }
        let row = json!({
            "provider": provider,
            "model": model.model_id,
            "name": model.display_name.map(|name| terminal_text(&name)),
            "context_length": model.context_length,
        });
        let size = row.to_string().len();
        if bytes + size > MAX_SEARCH_RESULT_BYTES {
            continue;
        }
        bytes += size;
        matches.push(row);
    }
    json!({ "total": total, "matches": matches })
}

fn render_response(action: &ModelListAction, response: &ControlResponse) -> String {
    if !response.ok {
        return terminal_text(&response.render_default());
    }
    let value = response.value.as_ref().unwrap_or(&Value::Null);
    if let ModelListAction::List { json: true, .. } = action {
        return response.render_default();
    }
    if let ModelListAction::Search { .. } = action {
        let Some(matches) = value["matches"].as_array() else {
            return response.render_default();
        };
        if matches.is_empty() {
            return "No matching models in the provider catalog.".to_string();
        }
        let mut lines =
            vec!["PROVIDER MODEL\tNAME\tCONTEXT TOKENS (unknown if unreported)".to_string()];
        for model in matches {
            lines.push(format!(
                "{} {}\t{}\t{}",
                terminal_text(model["provider"].as_str().unwrap_or("?")),
                terminal_text(model["model"].as_str().unwrap_or("?")),
                terminal_text(model["name"].as_str().unwrap_or("")),
                model["context_length"]
                    .as_u64()
                    .map_or_else(|| "unknown".to_string(), |n| n.to_string()),
            ));
        }
        let total = value["total"].as_u64().unwrap_or(matches.len() as u64);
        if total > matches.len() as u64 {
            lines.push(format!(
                "Showing {} of {total} matches; narrow the query.",
                matches.len()
            ));
        }
        return lines.join("\n");
    }
    if let ModelListAction::Test { .. } = action {
        return format!(
            "ok {} ({} ms)",
            value["tested"].as_str().unwrap_or("model"),
            value["latency_ms"].as_u64().unwrap_or_default()
        );
    }
    let Some(models) = value.get("models").and_then(Value::as_array) else {
        return response.render_default();
    };
    let mut lines = Vec::new();
    match action {
        ModelListAction::List { .. }
        | ModelListAction::Search { .. }
        | ModelListAction::Test { .. } => {}
        ModelListAction::Add { .. } => lines.push(format!(
            "added {}",
            value["added"].as_str().unwrap_or("model")
        )),
        ModelListAction::Rm { .. } => lines.push(format!(
            "removed {}",
            value["removed"].as_str().unwrap_or("model")
        )),
        ModelListAction::Move { .. } => lines.push(format!(
            "moved {} to {}",
            value["moved"].as_str().unwrap_or("model"),
            value["position"].as_u64().unwrap_or_default()
        )),
        ModelListAction::Use { .. } => {
            return format!("using {}", value["using"].as_str().unwrap_or("model"));
        }
        ModelListAction::Reset => lines.push("restored the default model list".to_string()),
    }
    if models.is_empty() {
        lines.push(
            "No models listed. Add one with `yolop config models add <provider> <model>`."
                .to_string(),
        );
        return lines.join("\n");
    }
    for entry in models {
        let marker = if entry["current"].as_bool().unwrap_or(false) {
            "*"
        } else {
            " "
        };
        let note = if entry["connected"].as_bool().unwrap_or(true) {
            match entry.get("effort").and_then(|effort| effort.as_str()) {
                // The pinned effort is the default applied on selection, not
                // part of the model name.
                Some(effort) => format!("  (effort {effort})"),
                None => String::new(),
            }
        } else {
            match entry.get("effort").and_then(|effort| effort.as_str()) {
                Some(effort) => format!("  (effort {effort}; no credential)"),
                None => "  (no credential)".to_string(),
            }
        };
        lines.push(format!(
            "{marker} {:>2}. {}{note}",
            entry["position"].as_u64().unwrap_or_default(),
            entry["display"].as_str().unwrap_or("?"),
        ));
    }
    if let ModelListAction::List { .. } = action
        && !value["configured"].as_bool().unwrap_or(false)
    {
        lines.push(
            "(built-in default list; `yolop config models add|rm|move` makes it yours)".to_string(),
        );
    }
    lines.join("\n")
}

fn terminal_text(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// Resolve the same explicit target for one-shot tests and CLI model selection.
/// Known provider prefixes are qualified refs; gateway ids beginning with a
/// provider name therefore need the gateway prefix too.
pub(crate) fn resolve_reference(
    reference: &str,
    settings: &crate::config::Settings,
    base: Option<&ProviderChoice>,
    effort_override: Option<&str>,
) -> anyhow::Result<ProviderChoice> {
    anyhow::ensure!(
        !reference.chars().any(char::is_control),
        "model id must not contain control characters"
    );
    let reference = reference.trim();
    let models = settings.model_list();
    let whole_reference = models
        .iter()
        .any(|entry| entry.label.as_deref() == Some(reference));
    let (name, spec_effort) = if whole_reference {
        // Labels are display text and may contain spaces; resolve them before
        // interpreting the optional provider-relative effort argument.
        (reference, None)
    } else {
        let mut parts = reference.split_whitespace();
        let name = parts.next().unwrap_or_default();
        let effort = parts.next();
        anyhow::ensure!(
            !name.is_empty() && parts.next().is_none(),
            "expected a model id or `provider/model`, optionally followed by a reasoning effort"
        );
        (name, effort)
    };
    let listed = models.iter().any(|entry| {
        entry.model == name
            || entry.label.as_deref() == Some(name)
            || entry.key() == name
            || format!("{}/{}", entry.provider, entry.model) == name
    });
    let (choice, model, pinned_effort) = if listed {
        let index = match ModelListCapability::find(&models, name) {
            Ok(index) => index,
            Err(error) => {
                // An existing `--provider p -m id` remains provider-relative
                // when the same id is on the menu for several providers.
                let qualified = base
                    .filter(|_| {
                        !models
                            .iter()
                            .any(|entry| entry.label.as_deref() == Some(name))
                    })
                    .and_then(|base| {
                        models.iter().position(|entry| {
                            entry.model == name && entry.provider == base.provider_name()
                        })
                    });
                qualified.ok_or_else(|| anyhow::Error::msg(error))?
            }
        };
        let entry = &models[index];
        (
            ProviderChoice::default_for_provider_name(&entry.provider)?,
            entry.model.as_str(),
            entry.effort.as_deref(),
        )
    } else if let Some((provider, model)) = name.split_once('/').or_else(|| name.split_once(':'))
        && SUPPORTED_PROVIDERS.contains(&provider)
    {
        (
            ProviderChoice::default_for_provider_name(provider)?,
            model,
            None,
        )
    } else if let Some(base) = base {
        (base.clone(), name, None)
    } else {
        anyhow::bail!(
            "name a listed model or qualify the target as `provider/model`; run `yolop config models list`"
        );
    };
    let effort = effort_override.or(spec_effort).or(pinned_effort);
    let spec = effort.map_or_else(|| model.to_string(), |effort| format!("{model} {effort}"));
    choice.resolve_model_spec(&spec)
}

/// The list as the pickers and ACP should offer it: configured order, entries
/// whose provider has no credential dropped, and the currently selected model
/// kept even when its provider looks unusable (dropping the model in use would
/// make the picker disagree with the status bar).
pub(crate) fn offered_models(
    settings: &crate::config::Settings,
    current: Option<&str>,
) -> Vec<ModelEntry> {
    offer(settings.model_list(), current, |provider| {
        provider_is_usable(settings, provider)
    })
}

/// The credential filter itself, over an injected usability predicate so it is
/// testable without the ambient provider environment deciding the outcome.
fn offer(
    models: Vec<ModelEntry>,
    current: Option<&str>,
    usable: impl Fn(&str) -> bool,
) -> Vec<ModelEntry> {
    let offered: Vec<ModelEntry> = models
        .into_iter()
        .filter(|entry| usable(&entry.provider) || current == Some(entry.key().as_str()))
        .collect();
    // A user whose only credential is for a provider nobody listed would
    // otherwise face an empty picker; fall back to the default menu's entries
    // they can actually reach before giving up.
    if offered.is_empty() {
        return default_models()
            .into_iter()
            .filter(|entry| usable(&entry.provider))
            .collect();
    }
    offered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_reference_resolution_preserves_namespaces_and_rejects_ambiguity() {
        let settings = crate::config::Settings::default();
        let base = ProviderChoice::default_for_provider_name("openrouter").unwrap();
        for reference in [
            "openrouter/nvidia/model:free",
            "openrouter/nvidia/model:high",
            "openrouter/openai/gpt-6.2-sol",
            "openrouter/openai/gpt-6.2-astra",
            "openrouter/openai/gpt-6.1-sol",
            "vendor/model:free",
        ] {
            let choice = resolve_reference(reference, &settings, Some(&base), None).unwrap();
            assert_eq!(choice.provider_name(), "openrouter");
            assert_eq!(
                choice.model_id(),
                reference.strip_prefix("openrouter/").unwrap_or(reference)
            );
        }
        for reference in ["ollama/model:high", "ollama:model:high"] {
            let choice = resolve_reference(reference, &settings, Some(&base), None).unwrap();
            assert_eq!(choice.provider_name(), "ollama");
            assert_eq!(choice.model_id(), "model:high");
        }
        let choice =
            resolve_reference("codex/gpt-6.1-sol", &settings, Some(&base), Some("high")).unwrap();
        assert_eq!(choice.provider_name(), "codex");
        assert_eq!(choice.model_id(), "gpt-6.1-sol");
        assert_eq!(choice.reasoning_effort(), Some("high"));
        assert!(resolve_reference("openrouter/", &settings, Some(&base), None).is_err());
        assert!(resolve_reference("vendor/model\n", &settings, Some(&base), None).is_err());
        let settings = crate::config::Settings {
            models: vec![
                ModelEntry::new("openai", "shared"),
                ModelEntry::new("codex", "shared"),
            ],
            ..Default::default()
        };
        assert!(
            resolve_reference("shared", &settings, Some(&base), None)
                .unwrap_err()
                .to_string()
                .contains("qualify")
        );
    }

    #[test]
    fn explicit_reference_resolves_labels_with_spaces_and_keeps_effort() {
        let mut entry = ModelEntry::new("custom", "vendor/reasoner");
        entry.label = Some("Review work".into());
        entry.effort = Some("high".into());
        let settings = crate::config::Settings {
            models: vec![entry.clone()],
            ..Default::default()
        };
        let choice = resolve_reference("Review work", &settings, None, None).unwrap();
        assert_eq!(choice.model_id(), "vendor/reasoner");
        assert_eq!(choice.reasoning_effort(), Some("high"));
        assert_eq!(
            resolve_reference("Review work", &settings, None, Some("low"))
                .unwrap()
                .reasoning_effort(),
            Some("low")
        );
        let settings = crate::config::Settings {
            models: vec![entry.clone(), entry],
            ..Default::default()
        };
        assert!(resolve_reference("Review work", &settings, None, None).is_err());
    }

    #[test]
    fn search_renderer_does_not_emit_provider_terminal_controls() {
        let action = ModelListAction::Search {
            query: "model".into(),
            provider: None,
        };
        let response = ControlResponse::from_tool_result(ToolExecutionResult::Success(json!({
            "matches": [{"provider":"custom", "model":"model", "name":"name\u{1b}[31m\n", "context_length":1024}]
        })));
        let rendered = render_response(&action, &response);
        assert!(!rendered.contains('\u{1b}'));
        assert!(rendered.contains("custom model"));
        assert!(rendered.contains("1024"));
        assert_eq!(rendered.lines().count(), 2);
        let failure = ControlResponse::from_tool_result(ToolExecutionResult::tool_error(
            "provider error \u{1b}[31m",
        ));
        let rendered = render_response(&action, &failure);
        assert!(!rendered.contains('\u{1b}'));
        assert!(rendered.contains("provider error"));
    }

    fn capability() -> (tempfile::TempDir, ModelListCapability) {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings = Arc::new(SettingsStore::open(dir.path().join("settings.toml")));
        (dir, ModelListCapability::new(settings, None))
    }

    fn saved(capability: &ModelListCapability) -> Vec<ModelEntry> {
        capability.settings.snapshot().model_list()
    }

    async fn run(capability: &ModelListCapability, action: ModelListAction) -> Value {
        match capability.execute_action(&action).await {
            ToolExecutionResult::Success(value) => value,
            other => panic!("expected success, got {other:?}"),
        }
    }

    async fn error(capability: &ModelListCapability, action: ModelListAction) -> String {
        match capability.execute_action(&action).await {
            ToolExecutionResult::ToolError(error) => error,
            other => panic!("expected a tool error, got {other:?}"),
        }
    }

    fn add(provider: &str, model: &str, position: Option<usize>) -> ModelListAction {
        ModelListAction::Add {
            provider: provider.to_string(),
            model: model.to_string(),
            effort: None,
            label: None,
            position,
        }
    }

    #[tokio::test]
    async fn editing_an_unconfigured_list_materializes_the_defaults_first() {
        let (_dir, capability) = capability();
        assert!(
            capability.settings.snapshot().models.is_empty(),
            "nothing configured yet"
        );

        run(&capability, add("openrouter", "some/model", None)).await;

        let models = saved(&capability);
        assert_eq!(
            models.first(),
            Some(&ModelEntry::new("openai", "gpt-6.2-sol")),
            "the default list is kept, not replaced by the first edit: {models:?}"
        );
        assert_eq!(
            models.last(),
            Some(&ModelEntry::new("openrouter", "some/model"))
        );
    }

    #[tokio::test]
    async fn add_inserts_at_a_position_and_updates_in_place_rather_than_duplicating() {
        let (_dir, capability) = capability();
        run(&capability, add("openrouter", "some/model", Some(1))).await;
        assert_eq!(
            saved(&capability)[0],
            ModelEntry::new("openrouter", "some/model")
        );

        let before = saved(&capability).len();
        run(
            &capability,
            ModelListAction::Add {
                provider: "openrouter".to_string(),
                model: "some/model".to_string(),
                effort: Some("high".to_string()),
                label: None,
                position: None,
            },
        )
        .await;
        let models = saved(&capability);
        assert_eq!(models.len(), before, "re-adding must not duplicate a row");
        assert_eq!(
            models[0].effort.as_deref(),
            Some("high"),
            "it updates in place"
        );
    }

    #[tokio::test]
    async fn rm_and_move_reorder_the_list_and_reset_restores_the_defaults() {
        let (_dir, capability) = capability();
        run(&capability, add("openrouter", "some/model", None)).await;

        run(
            &capability,
            ModelListAction::Move {
                model: "openrouter/some/model".to_string(),
                position: 1,
            },
        )
        .await;
        assert_eq!(saved(&capability)[0].provider, "openrouter");

        run(
            &capability,
            ModelListAction::Rm {
                model: "openrouter/some/model".to_string(),
            },
        )
        .await;
        assert!(
            !saved(&capability)
                .iter()
                .any(|entry| entry.provider == "openrouter")
        );

        run(&capability, add("openrouter", "some/model", None)).await;
        run(&capability, ModelListAction::Reset).await;
        assert!(
            capability.settings.snapshot().models.is_empty(),
            "reset clears the stored list so the defaults apply again"
        );
        assert_eq!(saved(&capability), default_models());
    }

    #[tokio::test]
    async fn a_move_past_the_end_is_refused_with_the_valid_range() {
        let (_dir, capability) = capability();
        let message = error(
            &capability,
            ModelListAction::Move {
                model: "openai/gpt-6.2-sol".to_string(),
                position: 99,
            },
        )
        .await;
        assert!(message.contains("between 1 and"), "{message}");
    }

    /// The core promise of pairing provider with model: one selection moves
    /// both. Drives the real `SetupController` an attached session holds, so
    /// this covers the runtime `models use` control route.
    #[tokio::test]
    async fn using_a_listed_model_switches_provider_and_model_on_the_live_session() {
        use crate::capabilities::host::test_support::test_controller_with_settings;
        use crate::runtime::ProviderChoice;

        let (controller, provider, settings, _dir) =
            test_controller_with_settings(ProviderChoice::OpenAi {
                model: "gpt-5.5".to_string(),
                reasoning_effort: None,
            });
        let mut selected = ModelEntry::new("anthropic", "claude-opus-4-8");
        selected.label = Some("review".to_string());
        selected.effort = Some("high".to_string());
        settings
            .set_models(vec![ModelEntry::new("openai", "gpt-5.5"), selected])
            .expect("write the model list");
        let capability = ModelListCapability::new(settings, Some(controller));

        let result = capability
            .execute_action(&ModelListAction::Use {
                model: "review:low".to_string(),
            })
            .await;
        assert!(result.is_success(), "{result:?}");

        let live = provider.read().expect("provider lock");
        assert_eq!(live.provider_name(), "anthropic", "the provider switched");
        assert_eq!(live.model_id(), "claude-opus-4-8", "and so did the model");
        assert_eq!(
            live.reasoning_effort(),
            Some("low"),
            "an explicit CLI effort overrides the entry's pinned effort"
        );
    }

    #[tokio::test]
    async fn using_a_model_that_is_not_listed_is_refused_before_touching_the_session() {
        use crate::capabilities::host::test_support::test_controller_with_settings;
        use crate::runtime::ProviderChoice;

        let (controller, provider, settings, _dir) =
            test_controller_with_settings(ProviderChoice::OpenAi {
                model: "gpt-5.5".to_string(),
                reasoning_effort: None,
            });
        settings
            .set_models(vec![ModelEntry::new("openai", "gpt-5.5")])
            .expect("write the model list");
        let capability = ModelListCapability::new(settings, Some(controller));

        let result = capability
            .execute_action(&ModelListAction::Use {
                model: "claude-opus-4-8".to_string(),
            })
            .await;
        assert!(result.is_error(), "{result:?}");
        assert_eq!(
            provider.read().expect("provider lock").model_id(),
            "gpt-5.5",
            "a refused switch leaves the session on its model"
        );
    }

    #[tokio::test]
    async fn switching_models_without_a_session_says_so_instead_of_failing_silently() {
        let (_dir, capability) = capability();
        let message = error(
            &capability,
            ModelListAction::Use {
                model: "openai/gpt-6.2-sol".to_string(),
            },
        )
        .await;
        assert!(message.contains("running Yolop session"), "{message}");
    }

    #[tokio::test]
    async fn the_listing_shows_entries_that_still_need_sign_in() {
        let (_dir, capability) = capability();
        let value = run(
            &capability,
            ModelListAction::List {
                json: false,
                connected: false,
            },
        )
        .await;
        let listed = value["models"].as_array().expect("models");
        assert_eq!(
            listed.len(),
            default_models().len(),
            "the editing view hides nothing: {listed:?}"
        );
        assert_eq!(value["configured"], false);
    }

    fn list() -> Vec<ModelEntry> {
        vec![
            ModelEntry::new("openai", "gpt-5.6-sol"),
            ModelEntry::new("anthropic", "claude-opus-4-8"),
            ModelEntry::new("openrouter", "anthropic/claude-opus-4-8"),
        ]
    }

    #[test]
    fn a_reference_resolves_by_qualified_name_or_unique_model_id() {
        let models = list();
        assert_eq!(
            ModelListCapability::find(&models, "openai/gpt-5.6-sol"),
            Ok(0)
        );
        assert_eq!(
            ModelListCapability::find(&models, "anthropic:claude-opus-4-8"),
            Ok(1)
        );
        assert_eq!(ModelListCapability::find(&models, "gpt-5.6-sol"), Ok(0));
    }

    #[test]
    fn a_reference_resolves_by_unique_display_label() {
        let mut entry = ModelEntry::new("openai", "gpt-5.6-terra");
        entry.label = Some("management-current-high".to_string());

        assert_eq!(
            ModelListCapability::find(&[entry], "management-current-high"),
            Ok(0)
        );
    }

    #[test]
    fn the_same_model_on_two_providers_must_be_qualified() {
        // `claude-opus-4-8` is reachable directly and through OpenRouter; the
        // list exists to distinguish those, so a bare id must not guess.
        let models = vec![
            ModelEntry::new("anthropic", "claude-opus-4-8"),
            ModelEntry::new("openrouter", "claude-opus-4-8"),
        ];
        let error = ModelListCapability::find(&models, "claude-opus-4-8").expect_err("ambiguous");
        assert!(error.contains("anthropic and openrouter"), "{error}");
        assert_eq!(
            ModelListCapability::find(&models, "openrouter/claude-opus-4-8"),
            Ok(1)
        );
    }

    #[test]
    fn an_unknown_reference_says_how_to_add_it() {
        let error = ModelListCapability::find(&list(), "gpt-4").expect_err("unknown");
        assert!(error.contains("yolop config models add"), "{error}");
    }

    #[test]
    fn offered_models_drop_providers_without_credentials() {
        let offered = offer(list(), None, |provider| provider == "anthropic");
        assert_eq!(
            offered,
            vec![ModelEntry::new("anthropic", "claude-opus-4-8")],
            "only the credentialed provider's entry is offered"
        );
    }

    #[test]
    fn offered_models_keep_the_model_in_use() {
        let offered = offer(list(), Some("openai:gpt-5.6-sol"), |provider| {
            provider == "anthropic"
        });
        assert!(
            offered.contains(&ModelEntry::new("openai", "gpt-5.6-sol")),
            "the active model stays on the menu: {offered:?}"
        );
    }

    #[test]
    fn offered_models_fall_back_when_the_list_reaches_nothing() {
        let offered = offer(
            vec![ModelEntry::new("openrouter", "some/model")],
            None,
            |provider| provider == "codex",
        );
        assert!(
            offered.iter().all(|entry| entry.provider == "codex"),
            "an unreachable list falls back to reachable defaults: {offered:?}"
        );
        assert!(!offered.is_empty(), "picker must never be empty");
    }
}
