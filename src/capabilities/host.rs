// Host/example capabilities for yolop: local environment context, bash, and
// TUI-facing slash commands that mutate this process's provider selection.

use crate::config::service::ConfigService;
use crate::config::{ApprovalMode, SettingsStore};
use crate::exec::tools::{BashTool, Workspace};
use crate::runtime::{Provider, ProviderChoice, SETUP_PROVIDERS, resolve_for_settings};
use async_trait::async_trait;
use chrono::Local;
use everruns_core::command::{
    CommandArg, CommandDescriptor, CommandExecutionContext, CommandResult, CommandSource,
    ExecuteCommandRequest,
};
use everruns_core::host::RuntimeProviderStore;
use everruns_core::{Capability, CapabilityStatus, SystemPromptContext};
use everruns_core::{Tool, ToolExecutionResult};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, RwLock};

// ---------- environment context ----------

pub(crate) const ENVIRONMENT_CONTEXT_CAPABILITY_ID: &str = "code_environment_context";

/// Mutable per-turn context rendered by the final prompt capability.
///
/// Contributors update named entries before this capability runs. Keeping
/// dynamic data in one trailing prompt segment avoids invalidating the stable
/// capability prefix in provider prompt caches.
#[derive(Clone, Default)]
pub(crate) struct EnvironmentContextRegistry {
    entries: Arc<RwLock<BTreeMap<String, String>>>,
}

impl EnvironmentContextRegistry {
    pub(crate) fn set(&self, key: impl Into<String>, value: impl Into<String>) {
        self.entries
            .write()
            .expect("environment context registry poisoned")
            .insert(key.into(), value.into());
    }

    pub(crate) fn snapshot(&self) -> BTreeMap<String, String> {
        self.entries
            .read()
            .expect("environment context registry poisoned")
            .clone()
    }
}

/// Registry key carrying the connecting editor identity in ACP sessions.
/// Set from protocol detection, never from fixed capability fields.
pub(crate) const EDITOR_CONTEXT_KEY: &str = "editor";
/// Value emitted for [`EDITOR_CONTEXT_KEY`] when the editor is unknown.
pub(crate) const EDITOR_CONTEXT_UNKNOWN: &str = "unknown";
/// Process env override for the editor identity, used only when the ACP
/// handshake carries no identity. Format is `name[:version]`.
pub(crate) const ACP_CLIENT_ENV_OVERRIDE: &str = "YOLOP_ACP_CLIENT";

/// Fixed capability field names. CLI `--env-context` keys colliding with
/// these are rejected so rendering can never emit a duplicate tag.
const RESERVED_ENV_CONTEXT_KEYS: &[&str] = &[
    "cwd",
    "client_ui",
    "ui_capabilities",
    "repo_root",
    "git_worktree",
    "shell",
    "current_date",
    "timezone",
    "git_repo",
    "git_user",
    "git_email",
    "git_current_branch",
];

/// Check a registry key renders as a first-class `<key>value</key>` tag.
/// Keys double as XML element names, so they must be valid element names
/// and must not collide with fixed capability fields.
pub(crate) fn is_valid_env_context_key(key: &str) -> bool {
    if key.is_empty() || key.len() > 64 || RESERVED_ENV_CONTEXT_KEYS.contains(&key) {
        return false;
    }
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Parse one `--env-context KEY=VALUE` argument. Values land in the system
/// prompt in cleartext, so callers must surface that in `--help` text.
pub(crate) fn parse_env_context_pair(arg: &str) -> Result<(String, String), String> {
    let (key, value) = arg
        .split_once('=')
        .ok_or_else(|| format!("invalid --env-context {arg:?}: expected KEY=VALUE"))?;
    if !is_valid_env_context_key(key) {
        return Err(format!(
            "invalid --env-context key {key:?}: use 1-64 chars of [A-Za-z0-9_.-] starting with a letter or '_', avoiding reserved capability fields"
        ));
    }
    if value.is_empty() {
        return Err(format!(
            "invalid --env-context {arg:?}: value must not be empty"
        ));
    }
    Ok((key.to_owned(), value.to_owned()))
}

/// Merge parsed `--env-context` pairs in order; on duplicate keys the last
/// occurrence wins. Returns the first parse error encountered.
pub(crate) fn merge_env_context_pairs(raw: &[String]) -> Result<Vec<(String, String)>, String> {
    let mut merged: Vec<(String, String)> = Vec::new();
    for arg in raw {
        let (key, value) = parse_env_context_pair(arg)?;
        if let Some(existing) = merged.iter_mut().find(|(k, _)| *k == key) {
            existing.1 = value;
        } else {
            merged.push((key, value));
        }
    }
    Ok(merged)
}

/// Case-insensitive match for the Paseo ACP client name.
pub(crate) fn is_paseo_client_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("paseo")
}

/// Format an editor context value as `{lowercased_name}[/{version}]`.
pub(crate) fn format_editor_context_value(raw_name: &str, version: Option<&str>) -> String {
    let name = raw_name.trim().to_lowercase();
    if name.is_empty() {
        return EDITOR_CONTEXT_UNKNOWN.to_owned();
    }
    match version.map(str::trim).filter(|v| !v.is_empty()) {
        Some(version) => format!("{name}/{version}"),
        None => name,
    }
}

/// Editor identity detected for one ACP connection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EditorClientIdentity {
    /// Lowercased client name, or `"unknown"` when undetected.
    pub raw_name: String,
    pub version: Option<String>,
    pub is_paseo: bool,
}

impl EditorClientIdentity {
    pub(crate) fn unknown() -> Self {
        Self {
            raw_name: EDITOR_CONTEXT_UNKNOWN.to_owned(),
            version: None,
            is_paseo: false,
        }
    }

    pub(crate) fn new(raw_name: &str, version: Option<&str>) -> Self {
        let name = raw_name.trim().to_lowercase();
        if name.is_empty() {
            return Self::unknown();
        }
        Self {
            is_paseo: is_paseo_client_name(&name),
            raw_name: name,
            version: version
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned),
        }
    }

    /// Parse a `YOLOP_ACP_CLIENT` override of the form `name[:version]`.
    pub(crate) fn from_override(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let (name, version) = match raw.split_once(':') {
            Some((name, version)) => (name, Some(version)),
            None => (raw, None),
        };
        let identity = Self::new(name, version);
        if identity.raw_name == EDITOR_CONTEXT_UNKNOWN {
            None
        } else {
            Some(identity)
        }
    }

    pub(crate) fn context_value(&self) -> String {
        if self.raw_name == EDITOR_CONTEXT_UNKNOWN {
            return EDITOR_CONTEXT_UNKNOWN.to_owned();
        }
        format_editor_context_value(&self.raw_name, self.version.as_deref())
    }
}

pub(crate) struct CodingCliEnvironmentCapability {
    repo_root: PathBuf,
    active_root: Arc<RwLock<PathBuf>>,
    client_ui: ClientUiContext,
    registry: EnvironmentContextRegistry,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ClientUiContext {
    Acp,
    Print,
    Tui,
    None,
}

impl ClientUiContext {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Acp => "ACP",
            Self::Print => "print",
            Self::Tui => "TUI",
            Self::None => "none",
        }
    }

    /// What the host is known to render, so the model can decide how much
    /// formatting an answer is worth.
    ///
    /// A listed capability is a claim yolop can stand behind; an absent one
    /// means "not known to render", which is why the list is additive rather
    /// than a per-capability true/false. This matters for
    /// ACP: the editor renders agent messages as markdown, but nothing in the
    /// protocol says whether it draws Mermaid, so `supports_markdown` is listed
    /// and `supports_markdown_mermaid` is not.
    ///
    /// The TUI supports both. Full-screen and the inline mirror share one
    /// markdown renderer.
    /// `--print` writes raw text to stdout and headless runs have no viewer at
    /// all, so neither claims anything.
    fn ui_capabilities(&self) -> &'static [&'static str] {
        match self {
            Self::Tui => &["supports_markdown", "supports_markdown_mermaid"],
            Self::Acp => &["supports_markdown"],
            Self::Print | Self::None => &[],
        }
    }
}

impl CodingCliEnvironmentCapability {
    pub(crate) fn new(
        repo_root: PathBuf,
        active_root: Arc<RwLock<PathBuf>>,
        client_ui: ClientUiContext,
        registry: EnvironmentContextRegistry,
    ) -> Self {
        Self {
            repo_root,
            active_root,
            client_ui,
            registry,
        }
    }

    fn collect(&self) -> EnvironmentContext {
        let active_path = self
            .active_root
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|_| self.repo_root.clone());
        EnvironmentContext {
            cwd: active_path.display().to_string(),
            client_ui: self.client_ui.clone(),
            shell: shell_name(),
            current_date: Local::now().format("%Y-%m-%d").to_string(),
            timezone: local_timezone(),
            git_repo: git_output(&self.repo_root, &["config", "--get", "remote.origin.url"])
                .map(|remote| redact_git_remote_secret(&remote))
                .or_else(|| {
                    git_output(&self.repo_root, &["rev-parse", "--show-toplevel"])
                        .map(|_| self.repo_root.display().to_string())
                }),
            git_user: git_output(&self.repo_root, &["config", "--get", "user.name"]),
            git_email: git_output(&self.repo_root, &["config", "--get", "user.email"]),
            repo_root: self.repo_root.display().to_string(),
            git_current_branch: git_current_branch(&active_path),
            worktree_path: if active_path != self.repo_root {
                Some(active_path.display().to_string())
            } else {
                None
            },
            contributions: self.registry.snapshot(),
        }
    }
}

#[async_trait]
impl Capability for CodingCliEnvironmentCapability {
    fn id(&self) -> &str {
        ENVIRONMENT_CONTEXT_CAPABILITY_ID
    }
    fn name(&self) -> &str {
        "Coding CLI Environment Context"
    }
    fn description(&self) -> &str {
        "Adds current workspace, shell, date, timezone, Git, and UI rendering context to the prompt."
    }
    fn status(&self) -> CapabilityStatus {
        CapabilityStatus::Available
    }
    fn category(&self) -> Option<&str> {
        Some("Examples")
    }
    async fn system_prompt_contribution(
        &self,
        _ctx: &SystemPromptContext,
        _config: &serde_json::Value,
    ) -> Option<String> {
        Some(render_environment_context(&self.collect()))
    }
    fn system_prompt_preview(&self) -> Option<String> {
        Some(
            "\
<environment_context>
  <cwd>/path/to/workspace</cwd>
  <client_ui>TUI|print|ACP|none</client_ui>
  <ui_capabilities>supports_markdown, supports_markdown_mermaid</ui_capabilities>
  <shell>zsh</shell>
  <current_date>YYYY-MM-DD</current_date>
  <timezone>Region/City</timezone>
  <git_repo>git remote or workspace root</git_repo>
  <git_user>Git user name</git_user>
  <git_email>Git user email</git_email>
  <git_current_branch>branch or short commit</git_current_branch>
</environment_context>"
                .to_string(),
        )
    }
}

#[derive(Debug)]
struct EnvironmentContext {
    cwd: String,
    client_ui: ClientUiContext,
    shell: String,
    current_date: String,
    timezone: String,
    git_repo: Option<String>,
    git_user: Option<String>,
    git_email: Option<String>,
    repo_root: String,
    git_current_branch: Option<String>,
    worktree_path: Option<String>,
    contributions: BTreeMap<String, String>,
}

fn render_environment_context(context: &EnvironmentContext) -> String {
    let mut out = String::new();
    out.push_str("<environment_context>\n");
    push_xml_field(&mut out, "cwd", &context.cwd);
    push_xml_field(&mut out, "client_ui", context.client_ui.as_str());
    // Empty stays "none" rather than an empty element: a host that renders
    // nothing is a fact worth stating, and an absent field would read as one
    // yolop failed to compute.
    let ui_capabilities = context.client_ui.ui_capabilities();
    push_xml_field(
        &mut out,
        "ui_capabilities",
        &if ui_capabilities.is_empty() {
            "none".to_string()
        } else {
            ui_capabilities.join(", ")
        },
    );
    push_xml_field(&mut out, "repo_root", &context.repo_root);
    if let Some(path) = &context.worktree_path {
        out.push_str("  <git_worktree>\n");
        push_xml_field(&mut out, "path", path);
        if let Some(branch) = &context.git_current_branch {
            push_xml_field(&mut out, "branch", branch);
        }
        out.push_str("  </git_worktree>\n");
    }
    push_xml_field(&mut out, "shell", &context.shell);
    push_xml_field(&mut out, "current_date", &context.current_date);
    push_xml_field(&mut out, "timezone", &context.timezone);
    if let Some(value) = &context.git_repo {
        push_xml_field(&mut out, "git_repo", value);
    }
    if let Some(value) = &context.git_user {
        push_xml_field(&mut out, "git_user", value);
    }
    if let Some(value) = &context.git_email {
        push_xml_field(&mut out, "git_email", value);
    }
    if context.worktree_path.is_none()
        && let Some(value) = &context.git_current_branch
    {
        push_xml_field(&mut out, "git_current_branch", value);
    }
    // Registry keys double as tag names, so only valid element names render.
    // CLI parsing rejects the rest; skipping here keeps a poisoned registry
    // from producing malformed prompt XML.
    for (key, value) in &context.contributions {
        if is_valid_env_context_key(key) {
            push_xml_field(&mut out, key, value);
        }
    }
    out.push_str("</environment_context>");
    out
}

fn push_xml_field(out: &mut String, name: &str, value: &str) {
    out.push_str("  <");
    out.push_str(name);
    out.push('>');
    out.push_str(&xml_escape(value));
    out.push_str("</");
    out.push_str(name);
    out.push_str(">\n");
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn redact_git_remote_secret(remote: &str) -> String {
    // Only strip userinfo from http(s) remotes — scp-style (`git@host:path`)
    // and `ssh://user@host/path` rely on the user component for routing, not
    // credentialing. PATs and basic-auth passwords typically appear in
    // `https://token@host/...` or `https://user:pass@host/...`.
    let scheme_end = remote.find("://");
    let Some(scheme_end) = scheme_end else {
        return remote.to_string();
    };
    let scheme = &remote[..scheme_end];
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return remote.to_string();
    }
    let authority_start = scheme_end + 3;
    let authority = &remote[authority_start..];
    let authority_end_offset = authority.find(['/', '?', '#']).unwrap_or(authority.len());
    let authority_end = authority_start + authority_end_offset;
    let userinfo = &remote[authority_start..authority_end];
    if let Some(at_offset) = userinfo.find('@') {
        let host_port = &userinfo[at_offset + 1..];
        return format!("{}{}", &remote[..authority_start], host_port) + &remote[authority_end..];
    }
    remote.to_string()
}

fn shell_name() -> String {
    std::env::var("SHELL")
        .ok()
        .and_then(|shell| {
            Path::new(&shell)
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
        })
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| "sh".to_string())
}

fn local_timezone() -> String {
    if let Ok(tz) = std::env::var("TZ")
        && !tz.trim().is_empty()
    {
        return tz.trim().to_string();
    }
    if let Ok(target) = std::fs::read_link("/etc/localtime") {
        let target = target.to_string_lossy();
        if let Some((_, timezone)) = target.split_once("/zoneinfo/") {
            return timezone.to_string();
        }
    }
    "local".to_string()
}

fn git_current_branch(workspace_root: &Path) -> Option<String> {
    git_output(workspace_root, &["branch", "--show-current"])
        .filter(|branch| !branch.is_empty())
        .or_else(|| git_output(workspace_root, &["rev-parse", "--short", "HEAD"]))
}

fn git_output(workspace_root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace_root)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

// ---------- bash ----------

pub(crate) const CODING_BASH_CAPABILITY_ID: &str = "bash";

pub(crate) struct CodingBashCapability {
    pub(crate) workspace: Workspace,
    pub(crate) expose_command: bool,
    pub(crate) control: Option<std::sync::Weak<dyn crate::control::ControlService>>,
}

#[async_trait]
impl Capability for CodingBashCapability {
    fn id(&self) -> &str {
        CODING_BASH_CAPABILITY_ID
    }
    fn name(&self) -> &str {
        "Coding CLI Bash"
    }
    fn description(&self) -> &str {
        "Shell command execution rooted at the host workspace."
    }
    fn status(&self) -> CapabilityStatus {
        CapabilityStatus::Available
    }
    fn category(&self) -> Option<&str> {
        Some("Examples")
    }
    fn system_prompt_addition(&self) -> Option<&str> {
        // Harness prompt already documents the `bash` tool. Returning None
        // keeps the capability's contribution out of the system prompt so we
        // don't repeat ourselves.
        None
    }
    fn after_tool_hooks(
        &self,
        _config: &serde_json::Value,
    ) -> Vec<Arc<dyn everruns_core::tool_hooks::AfterToolHook>> {
        vec![Arc::new(ShellOutcomeHook)]
    }
    fn tools(&self) -> Vec<Box<dyn Tool>> {
        vec![Box::new(
            BashTool::new(self.workspace.clone())
                .with_control(self.control.as_ref().and_then(std::sync::Weak::upgrade)),
        )]
    }
    fn commands(&self) -> Vec<CommandDescriptor> {
        if !self.expose_command {
            return Vec::new();
        }
        vec![CommandDescriptor {
            name: "shell".to_string(),
            description: "run a shell command".to_string(),
            source: CommandSource::System,
            args: vec![CommandArg {
                name: "command".to_string(),
                description: "shell command".to_string(),
                required: true,
                suggestions: Vec::new(),
            }],
        }]
    }
    async fn execute_command(
        &self,
        request: &ExecuteCommandRequest,
        _ctx: &CommandExecutionContext,
    ) -> everruns_contracts::error::Result<CommandResult> {
        if request.name != "shell" {
            return Err(everruns_contracts::error::AgentLoopError::config(format!(
                "{} cannot execute /{}",
                self.id(),
                request.name
            )));
        }
        let command = request
            .arguments
            .as_deref()
            .map(str::trim)
            .filter(|command| !command.is_empty())
            .ok_or_else(|| {
                everruns_contracts::error::AgentLoopError::config("/shell requires: command")
            })?;
        let result = BashTool::new(self.workspace.clone())
            .with_control(self.control.as_ref().and_then(std::sync::Weak::upgrade))
            .execute(json!({ "command": command, "output": "normal" }))
            .await;
        Ok(shell_command_result(result))
    }
}

struct ShellOutcomeHook;

#[async_trait]
impl everruns_core::tool_hooks::AfterToolHook for ShellOutcomeHook {
    async fn after_exec(
        &self,
        call: &everruns_contracts::ToolCall,
        _definition: &everruns_contracts::ToolDefinition,
        result: &mut everruns_contracts::ToolResult,
        _context: &everruns_core::ToolContext,
    ) {
        if call.name != "bash" || result.error.is_some() {
            return;
        }
        let Some(value) = result.result.as_ref() else {
            return;
        };
        if value["success"].as_bool() != Some(false) {
            return;
        }
        // The tool ran, but the command failed. Retain its structured payload
        // and raw output while making failure visible to events and providers.
        let mut diagnostic = value.clone();
        let stdout = value.get("stdout").and_then(serde_json::Value::as_str);
        let stderr = value.get("stderr").and_then(serde_json::Value::as_str);
        let payload = everruns_core::exec_tool_result::ExecToolResultPayload::new(
            stdout.unwrap_or_default(),
            stderr.unwrap_or_default(),
            value["exit_code"].as_i64().unwrap_or(-1) as i32,
            "concise",
        );
        // A persisted JSON envelope has preview/artifact references rather
        // than stream fields. Preserve it without inventing empty streams.
        if stdout.is_some() {
            diagnostic["stdout"] = json!(payload.stdout);
        }
        if stderr.is_some() {
            diagnostic["stderr"] = json!(payload.stderr);
        }
        result.error = Some(format!(
            "Shell command failed. Diagnostic result: {diagnostic}"
        ));
    }
}

fn shell_command_result(result: ToolExecutionResult) -> CommandResult {
    match result {
        ToolExecutionResult::Success(value)
        | ToolExecutionResult::SuccessWithImages { result: value, .. } => {
            let success = value["success"].as_bool().unwrap_or(true);
            CommandResult {
                success,
                message: format_shell_output(&value),
                error_code: None,
                error_fields: None,
            }
        }
        ToolExecutionResult::ToolError(message) => CommandResult {
            success: false,
            message,
            error_code: None,
            error_fields: None,
        },
        ToolExecutionResult::PolicyOutcome(result) => match result.error {
            Some(message) => CommandResult {
                success: false,
                message,
                error_code: None,
                error_fields: None,
            },
            None => {
                let value = result.result.unwrap_or_default();
                CommandResult {
                    success: value["success"].as_bool().unwrap_or(true),
                    message: format_shell_output(&value),
                    error_code: None,
                    error_fields: None,
                }
            }
        },
        ToolExecutionResult::InternalError(_) => CommandResult {
            success: false,
            message: "shell command failed internally".to_string(),
            error_code: None,
            error_fields: None,
        },
        ToolExecutionResult::ConnectionRequired { provider, .. } => CommandResult {
            success: false,
            message: format!("shell command requires connection: {provider}"),
            error_code: None,
            error_fields: None,
        },
    }
}

fn format_shell_output(value: &serde_json::Value) -> String {
    let mut parts = Vec::new();
    if let Some(stdout) = value["stdout"]
        .as_str()
        .map(str::trim_end)
        .filter(|text| !text.is_empty())
    {
        parts.push(stdout.to_string());
    }
    if let Some(stderr) = value["stderr"]
        .as_str()
        .map(str::trim_end)
        .filter(|text| !text.is_empty())
    {
        parts.push(stderr.to_string());
    }
    if parts.is_empty() {
        let exit_code = value["exit_code"].as_i64().unwrap_or(0);
        format!("exit {exit_code}")
    } else {
        parts.join("\n")
    }
}

// ---------- /setup ----------
//
// The wizard and provider shortcuts share the same setup controller.

pub(crate) const MODELS_CAPABILITY_ID: &str = "models";

// Token and base-URL capability lives on `Provider` (`accepts_token`,
// `accepts_base_url`); the setup gates below derive from it so adding a
// provider cannot drift a hand-written list again.
pub(crate) struct ModelsCapability {
    pub(crate) provider: Arc<RwLock<ProviderChoice>>,
    pub(crate) provider_store: Arc<dyn RuntimeProviderStore>,
    /// Reads current configuration through the shared config service…
    pub(crate) config: Arc<dyn ConfigService>,
    /// …and writes provider/token/model choices through the concrete store.
    pub(crate) settings: Arc<SettingsStore>,
    /// Model choice awaiting proof that the next model turn succeeds.
    pub(crate) pending_model_choice: Arc<RwLock<Option<ProviderChoice>>>,
}

impl ModelsCapability {
    /// The shared, cloneable handle the `/setup` command and the `yolop model ...` /
    /// `yolop setup ...` commands both drive. Everything that mutates the live
    /// provider/model lives on [`SetupController`] so the slash command and the
    /// CLI route through one implementation — there is no second config path.
    fn controller(&self) -> SetupController {
        SetupController {
            provider: self.provider.clone(),
            provider_store: self.provider_store.clone(),
            config: self.config.clone(),
            settings: self.settings.clone(),
            pending_model_choice: self.pending_model_choice.clone(),
        }
    }
}

/// Build the shared controller from the same handles `ModelsCapability` holds,
/// for a sibling capability that must mutate the live provider/model through
/// the one implementation rather than a second copy of it.
pub(crate) fn setup_controller(
    provider: Arc<RwLock<ProviderChoice>>,
    provider_store: Arc<dyn RuntimeProviderStore>,
    settings: Arc<SettingsStore>,
    pending_model_choice: Arc<RwLock<Option<ProviderChoice>>>,
) -> SetupController {
    SetupController {
        provider,
        provider_store,
        config: settings.clone(),
        settings,
        pending_model_choice,
    }
}

/// Live provider/model/effort controller. Holds the same handles as
/// [`ModelsCapability`] and owns every mutation (`change_provider`,
/// `change_model`, `change_effort`, tokens, urls, attribution, approval). The
/// slash command (`execute_command`) and the `yolop setup ...` commands both
/// call these methods, so a CLI invocation and a typed `/setup`
/// apply identically and take effect on the live session.
#[derive(Clone)]
pub(crate) struct SetupController {
    provider: Arc<RwLock<ProviderChoice>>,
    provider_store: Arc<dyn RuntimeProviderStore>,
    config: Arc<dyn ConfigService>,
    settings: Arc<SettingsStore>,
    pending_model_choice: Arc<RwLock<Option<ProviderChoice>>>,
}

#[async_trait]
impl Capability for ModelsCapability {
    fn id(&self) -> &str {
        MODELS_CAPABILITY_ID
    }
    fn name(&self) -> &str {
        "Models"
    }
    fn description(&self) -> &str {
        "Discover and control models, providers, reasoning, and provider credentials."
    }
    fn status(&self) -> CapabilityStatus {
        CapabilityStatus::Available
    }
    fn category(&self) -> Option<&str> {
        Some("Examples")
    }
    fn system_prompt_addition(&self) -> Option<&str> {
        Some(MODELS_PROMPT)
    }
    fn commands(&self) -> Vec<CommandDescriptor> {
        let mut commands = vec![CommandDescriptor {
            name: "setup".into(),
            description: "Configure providers or open /setup web.".into(),
            source: CommandSource::System,
            args: vec![setup_command_arg()],
        }];
        for (name, description) in [
            ("provider", "Choose a provider or inspect connection status"),
            ("logout", "Forget a provider's saved login"),
        ] {
            commands.push(CommandDescriptor {
                name: name.into(),
                description: description.into(),
                source: CommandSource::System,
                args: vec![CommandArg {
                    name: "provider".into(),
                    description: "Provider name".into(),
                    required: false,
                    suggestions: SETUP_PROVIDERS.iter().map(|p| p.to_string()).collect(),
                }],
            });
        }
        commands
    }

    fn tools(&self) -> Vec<Box<dyn Tool>> {
        // Model and session configuration is CLI-driven (`yolop model ...`,
        // `yolop setup ...`); no model-invoked mutation tools.
        Vec::new()
    }

    async fn execute_command(
        &self,
        request: &ExecuteCommandRequest,
        _ctx: &CommandExecutionContext,
    ) -> everruns_contracts::error::Result<CommandResult> {
        let controller = self.controller();
        let raw = request.arguments.as_deref().unwrap_or("").trim();
        let alias;
        let raw = match request.name.as_str() {
            "provider" if raw.is_empty() => "providers",
            "provider" | "logout" => {
                alias = format!("{} {raw}", request.name);
                alias.trim()
            }
            "setup" => raw,
            _ => return Ok(failed_result("Use /setup to manage sign-in.".into())),
        };
        if raw.is_empty() || raw == "status" {
            return Ok(controller.status_result());
        }

        let mut parts = raw.splitn(2, char::is_whitespace);
        let action = parts.next().unwrap_or_default();
        let rest = parts.next().unwrap_or_default().trim();
        match action {
            "providers" | "logout" | "menu" => Ok(controller.manage(action,rest).await),
            "provider" => controller.change_provider_and_persist(rest).await,
            "model" => controller.change_model_and_persist(rest).await,
            "effort" => controller.change_effort(rest).await,
            "token" => controller.change_token(rest),
            "url" => controller.change_base_url(rest),
            "attribution" => controller.change_attribution(rest),
            "approval" => controller.change_approval(rest),
            _ => Ok(failed_result(
                "usage: /setup [web | login | logout | status], provider <name> [model], token <provider> <value|clear>, url <provider> <base-url|clear>, model <id> [reasoning-effort], effort <reasoning-effort>, attribution <on|off>, approval <protective|normal|off>".to_string(),
            )),
        }
    }
}

/// Always-on guidance so the agent knows it can reconfigure the live session
/// itself, in prose, without the user typing a slash command or touching an
/// overlay. Mirrors the conversational-control contract (knowledge/specs/conversational-control.md).
// Discovery, not how-to: without this the model does not know it may retune the
// live session at all. When to escalate effort, and not thrashing the model
// mid-task, are judgement calls left to the model.
/// Raw text on purpose: the host wraps `system_prompt_addition` in `<capability>`
/// tags once, so tags here would render twice.
pub(crate) const MODELS_PROMPT: &str = "Configure models through `yolop model ...` and \n    `yolop setup ...` or `/model`, `/setup`, `/effort`. Changes apply next turn. Never \n    guess IDs: run `yolop model` or `yolop setup status` first. Switch with \n    `yolop model use <target>` (label, id, or provider/model with optional `:effort`); \n    authenticate or reset through `yolop setup login|reauthenticate <provider>`.";

fn setup_command_arg() -> CommandArg {
    let mut suggestions = vec![
        "web".into(),
        "login".into(),
        "logout".into(),
        "status".to_string(),
        "model".to_string(),
        "attribution on".to_string(),
        "attribution off".to_string(),
        "approval protective".to_string(),
        "approval normal".to_string(),
        "approval off".to_string(),
    ];
    suggestions.extend(
        Provider::token_provider_names()
            .into_iter()
            .flat_map(|provider| {
                [
                    format!("token {provider} "),
                    format!("token {provider} clear"),
                ]
            }),
    );
    suggestions.extend(
        Provider::base_url_provider_names()
            .into_iter()
            .flat_map(|provider| [format!("url {provider} "), format!("url {provider} clear")]),
    );
    suggestions.extend(
        SETUP_PROVIDERS
            .iter()
            .map(|provider| format!("provider {provider}")),
    );
    suggestions.extend(
        SETUP_PROVIDERS
            .iter()
            .flat_map(|provider| ProviderChoice::model_suggestions_for_provider(provider))
            .copied()
            .map(|model| format!("model {model}")),
    );

    CommandArg {
        name: "action".to_string(),
        description: "web | login | logout | status | provider <name> [model] | token <provider> <value|clear> | url <provider> <base-url|clear> | model <id> | effort <level> | attribution <on|off> | approval <protective|normal|off>".to_string(),
        required: false,
        suggestions,
    }
}

impl SetupController {
    async fn manage(&self, action: &str, rest: &str) -> CommandResult {
        let current = self.current_choice();
        let result = match action {
            "logout" => {
                let provider = if rest.is_empty() {
                    current.provider_name()
                } else {
                    rest
                };
                let result =
                    super::setup_cli::SetupCliCapability::logout(&self.settings, provider).await;
                if result.is_ok() {
                    let mut pending = self
                        .pending_model_choice
                        .write()
                        .expect("pending model lock poisoned");
                    if pending
                        .as_ref()
                        .is_some_and(|choice| choice.provider_name().eq_ignore_ascii_case(provider))
                    {
                        *pending = None;
                    }
                }
                result
            }
            "menu" => {
                super::model_list::ModelListCapability::new(
                    self.settings.clone(),
                    Some(self.clone()),
                )
                .manage(rest, &current)
                .await
            }
            _ => {
                let settings = self.settings.snapshot();
                let mut rows = vec![format!(
                    "Current: {}. /provider <name> · /login <name> · /logout <name> · /setup web",
                    if matches!(current, ProviderChoice::Sim) {
                        "none"
                    } else {
                        current.provider_name()
                    }
                )];
                for name in SETUP_PROVIDERS {
                    let state = if *name == "local" {
                        "inference suspended"
                    } else if super::model_discovery::provider_is_usable(&settings, name) {
                        "configured"
                    } else {
                        "needs setup"
                    };
                    rows.push(format!("{name}: {state}"));
                }
                Ok(rows.join("\n"))
            }
        };
        match result {
            Ok(message) => CommandResult {
                success: true,
                message,
                error_code: None,
                error_fields: None,
            },
            Err(message) => failed_result(message),
        }
    }

    /// The live provider/model selection, for surfaces that mark the current
    /// entry (the model list, the status bar).
    pub(crate) fn current_choice(&self) -> ProviderChoice {
        self.provider
            .read()
            .expect("provider lock poisoned")
            .clone()
    }

    pub(crate) fn status_result(&self) -> CommandResult {
        let current = self
            .provider
            .read()
            .expect("provider lock poisoned")
            .clone();
        let snapshot = self.config.snapshot();
        let saved = snapshot
            .default_provider
            .clone()
            .unwrap_or_else(|| "<unset>".to_string());
        let stored: Vec<&str> = snapshot.tokens.keys().map(String::as_str).collect();
        let stored_label = if stored.is_empty() {
            if snapshot.has_codex_auth() {
                "codex_auth".to_string()
            } else {
                "none".to_string()
            }
        } else {
            let mut stored = stored;
            if snapshot.has_codex_auth() {
                stored.push("codex_auth");
            }
            stored.join(", ")
        };
        CommandResult {
            success: true,
            message: format!(
                "setup: provider={} model={} saved={saved} attribution={} approval={} stored tokens={stored_label} env keys present={}",
                if matches!(current, ProviderChoice::Sim) {
                    "none"
                } else {
                    current.provider_name()
                },
                if matches!(current, ProviderChoice::Sim) {
                    "none".to_string()
                } else {
                    current.label()
                },
                on_off(snapshot.attribution_enabled()),
                snapshot.approval_mode(),
                env_credential_present()
            ),
            error_code: None,
            error_fields: None,
        }
    }

    /// `provider <name> [model [effort]]`. The optional model spec switches
    /// provider and model atomically — the wizard needs this for the custom
    /// provider, whose `/setup model` form would otherwise have no provider
    /// context to resolve against on first-time setup.
    /// Switch the running session without changing the persisted default.
    pub(crate) async fn change_provider(
        &self,
        raw: &str,
    ) -> everruns_contracts::error::Result<CommandResult> {
        self.change_provider_with_persistence(raw, false).await
    }

    async fn change_provider_and_persist(
        &self,
        raw: &str,
    ) -> everruns_contracts::error::Result<CommandResult> {
        self.change_provider_with_persistence(raw, true).await
    }

    async fn change_provider_with_persistence(
        &self,
        raw: &str,
        persist: bool,
    ) -> everruns_contracts::error::Result<CommandResult> {
        let mut parts = raw.splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or_default();
        let model_spec = parts.next().unwrap_or_default().trim();
        if name.is_empty() {
            return Ok(failed_result(format!(
                "setup provider failed: choose one of {}",
                SETUP_PROVIDERS.join(", ")
            )));
        }

        // One snapshot reused across both reads in this command: consistent and
        // avoids cloning the full Settings (token strings included) twice.
        let snapshot = self.config.snapshot();
        let resolved = match resolve_for_settings(name, &snapshot) {
            Ok(resolved) => resolved,
            Err(err) => return Ok(failed_result(format!("setup provider failed: {err}"))),
        };
        let mut notes = resolved.notes;
        let next = if model_spec.is_empty() {
            resolved.choice
        } else {
            match resolved.choice.resolve_model_spec(model_spec) {
                Ok(n) => n,
                Err(err) => return Ok(failed_result(format!("setup provider failed: {err}"))),
            }
        };
        let next = if model_spec.is_empty() {
            if let Err(err) = crate::ensure_provider_is_built_in(&next) {
                return Ok(failed_result(err.to_string()));
            }
            match super::model_discovery::reconcile_provider_with_catalog(
                next,
                &snapshot,
                &self.settings,
                false,
            )
            .await
            {
                Ok((choice, extra)) => {
                    notes.extend(extra);
                    choice
                }
                Err(err) => return Ok(failed_result(err.to_string())),
            }
        } else {
            match super::model_discovery::validate_selection(&next, &snapshot, &self.settings).await
            {
                Ok(true) => notes.push("catalog verified".into()),
                Ok(false) => {
                    notes.push("catalog unsupported; /model test sends a paid request".into())
                }
                Err(err) => return Ok(failed_result(format!("setup provider failed: {err}"))),
            }
            next
        };
        if next.model_id().trim().is_empty() {
            return Ok(failed_result(format!(
                "setup provider failed: no model configured for {name}; pick one with /setup"
            )));
        }
        let mw = match next.model_with_provider(&snapshot) {
            Ok(m) => m,
            Err(err) => return Ok(failed_result(format!("setup provider failed: {err}"))),
        };
        if let Err(err) = self
            .provider_store
            .set_default_model_spec(mw.model_spec())
            .await
        {
            return Ok(failed_result(format!("setup provider failed: {err}")));
        }
        let provider_name = next.provider_name().to_string();
        let label = next.label();
        let persist_note = if persist {
            let saved = if model_spec.is_empty() {
                self.settings
                    .set_default_provider(Some(provider_name.clone()))
            } else {
                self.settings
                    .set_configured_model(provider_name.clone(), next.model_spec())
            };
            if let Err(err) = saved {
                return Ok(failed_result(format!("settings not saved: {err}")));
            }
            format!("saved to {}", self.settings.path().display())
        } else {
            "current session only".to_string()
        };
        *self
            .pending_model_choice
            .write()
            .expect("pending model lock poisoned") = None;
        *self.provider.write().expect("provider lock poisoned") = next;
        Ok(CommandResult {
            success: true,
            message: format!(
                "setup provider changed: {label} ({persist_note}){}",
                if notes.is_empty() {
                    String::new()
                } else {
                    format!("; {}", notes.join("; "))
                }
            ),
            error_code: None,
            error_fields: None,
        })
    }

    async fn change_model_and_persist(
        &self,
        raw: &str,
    ) -> everruns_contracts::error::Result<CommandResult> {
        self.change_model_with_persistence(raw, true).await
    }

    async fn change_model_with_persistence(
        &self,
        raw: &str,
        persist: bool,
    ) -> everruns_contracts::error::Result<CommandResult> {
        if raw.is_empty() {
            let current = self
                .provider
                .read()
                .expect("provider lock poisoned")
                .clone();
            let label = current.label();
            return Ok(CommandResult {
                success: true,
                message: format!(
                    "setup model: {label}; {}",
                    self.model_suggestions_message(&current).await
                ),
                error_code: None,
                error_fields: None,
            });
        }

        let current = self
            .provider
            .read()
            .expect("provider lock poisoned")
            .clone();
        let next = match current.resolve_model_spec(raw) {
            Ok(n) => n,
            Err(err) => {
                return Ok(failed_result(format!("setup model failed: {err}")));
            }
        };
        if let Err(err) = super::model_discovery::validate_selection(
            &next,
            &self.config.snapshot(),
            &self.settings,
        )
        .await
        {
            return Ok(failed_result(format!("setup model failed: {err}")));
        }
        let mw = match next.model_with_provider(&self.config.snapshot()) {
            Ok(m) => m,
            Err(err) => {
                return Ok(failed_result(format!("setup model failed: {err}")));
            }
        };
        if persist
            && let Err(err) = self
                .provider_store
                .set_default_model_spec(mw.model_spec())
                .await
        {
            return Ok(failed_result(format!("setup model failed: {err}")));
        }
        let label = next.label();
        *self.provider.write().expect("provider lock poisoned") = next.clone();
        if persist {
            *self
                .pending_model_choice
                .write()
                .expect("pending model lock poisoned") = Some(next);
        }
        Ok(CommandResult {
            success: true,
            message: if persist {
                format!(
                    "setup model changed: {label}; applies to this session until a turn succeeds"
                )
            } else {
                format!("model changed: {label} (live session only)")
            },
            error_code: None,
            error_fields: None,
        })
    }

    /// Persist a model switch: the provider preference and the
    /// provider-relative `model [effort]` spec, so both survive a restart
    /// (the model picker promises "future sessions"). A failed save is kept
    /// pending so a later successful turn can retry it.
    pub(crate) fn persist_pending_model_choice(
        settings: &SettingsStore,
        pending_model_choice: &RwLock<Option<ProviderChoice>>,
    ) -> String {
        let mut pending = pending_model_choice
            .write()
            .expect("pending model lock poisoned");
        let Some(next) = pending.as_ref() else {
            return String::new();
        };
        let warning = Self::persist_model_choice(settings, next);
        if warning.is_empty() {
            pending.take();
        }
        warning
    }

    fn persist_model_choice(settings: &SettingsStore, next: &ProviderChoice) -> String {
        let provider_name = next.provider_name().to_string();
        let result = settings.set_configured_model(provider_name, next.model_spec());
        match result {
            Ok(()) => String::new(),
            Err(err) => format!(" (warning: settings not saved: {err})"),
        }
    }

    /// Live model suggestions for the current provider, queried from its
    /// models API; falls back to the curated static list when the provider
    /// does not support listing (or the query fails/times out).
    async fn model_suggestions_message(&self, current: &ProviderChoice) -> String {
        const MODEL_SUGGESTION_LIMIT: usize = 20;
        const DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

        let discovered = tokio::time::timeout(
            DISCOVERY_TIMEOUT,
            super::model_discovery::discover_provider_models(
                current,
                &self.config.snapshot(),
                &self.settings,
            ),
        )
        .await;
        if let Ok(Ok(Some(models))) = discovered
            && !models.is_empty()
        {
            let provider = current.provider_name();
            let ranked = super::model_ranking::rank_discovered_models(
                provider,
                models,
                Some(current.model_id()),
            );
            let shown: Vec<&str> = ranked
                .models
                .iter()
                .take(MODEL_SUGGESTION_LIMIT)
                .map(|model| model.model_id.as_str())
                .collect();
            let suffix = if ranked.models.len() > MODEL_SUGGESTION_LIMIT {
                format!(
                    " … and {} more",
                    ranked.models.len() - MODEL_SUGGESTION_LIMIT
                )
            } else {
                String::new()
            };
            return format!("models from {provider} API: {}{suffix}", shown.join(", "));
        }
        format!(
            "suggestions: {}",
            ProviderChoice::model_suggestions_for_provider(current.provider_name()).join(", ")
        )
    }

    async fn change_effort(&self, raw: &str) -> everruns_contracts::error::Result<CommandResult> {
        let current = self
            .provider
            .read()
            .expect("provider lock poisoned")
            .clone();
        if raw.is_empty() {
            return Ok(CommandResult {
                success: true,
                message: format!(
                    "setup effort: {}; suggestions: {}",
                    current.label(),
                    current
                        .reasoning_effort_options()
                        .iter()
                        .map(|effort| effort.value.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                error_code: None,
                error_fields: None,
            });
        }

        let next = match current.resolve_reasoning_effort(raw) {
            Ok(next) => next,
            Err(err) => return Ok(failed_result(format!("setup effort failed: {err}"))),
        };
        let label = next.label();
        let persist_note = Self::persist_model_choice(&self.settings, &next);
        *self.provider.write().expect("provider lock poisoned") = next;
        Ok(CommandResult {
            success: true,
            message: format!("setup effort changed: {label}{persist_note}"),
            error_code: None,
            error_fields: None,
        })
    }

    fn change_token(&self, raw: &str) -> everruns_contracts::error::Result<CommandResult> {
        if raw.is_empty() {
            let snapshot = self.config.snapshot();
            let status: Vec<String> = Provider::token_provider_names()
                .into_iter()
                .map(|p| {
                    let marker = if snapshot.has_token(p) { "stored" } else { "-" };
                    format!("{p}: {marker}")
                })
                .collect();
            return Ok(CommandResult {
                success: true,
                message: format!(
                    "setup tokens ({}): {}",
                    self.settings.path().display(),
                    status.join(", ")
                ),
                error_code: None,
                error_fields: None,
            });
        }

        let mut parts = raw.splitn(2, char::is_whitespace);
        let provider = parts.next().unwrap_or_default().to_ascii_lowercase();
        let rest = parts.next().unwrap_or_default().trim();
        if !Provider::accepts_token_name(&provider) {
            return Ok(failed_result(format!(
                "setup token failed: unknown provider `{provider}`; expected one of {}",
                Provider::token_provider_names().join(", ")
            )));
        }
        if rest.is_empty() {
            return Ok(failed_result(
                "setup token failed: expected <provider> <value|clear>".to_string(),
            ));
        }

        if rest.eq_ignore_ascii_case("clear") {
            return Ok(match self.settings.clear_token(&provider) {
                Ok(true) => CommandResult {
                    success: true,
                    message: format!("setup token cleared for {provider}"),
                    error_code: None,
                    error_fields: None,
                },
                Ok(false) => CommandResult {
                    success: true,
                    message: format!("setup token: no token was stored for {provider}"),
                    error_code: None,
                    error_fields: None,
                },
                Err(err) => failed_result(format!("setup token clear failed: {err}")),
            });
        }

        match self.settings.set_token(provider.clone(), rest.to_string()) {
            Ok(()) => Ok(CommandResult {
                success: true,
                message: format!(
                    "setup token stored for {provider} (in {})",
                    self.settings.path().display()
                ),
                error_code: None,
                error_fields: None,
            }),
            Err(err) => Ok(failed_result(format!("setup token save failed: {err}"))),
        }
    }

    fn change_base_url(&self, raw: &str) -> everruns_contracts::error::Result<CommandResult> {
        let mut parts = raw.splitn(2, char::is_whitespace);
        let provider = parts.next().unwrap_or_default().to_ascii_lowercase();
        let rest = parts.next().unwrap_or_default().trim();
        if !Provider::accepts_base_url_name(&provider) {
            return Ok(failed_result(format!(
                "setup url failed: unknown provider `{provider}`; expected one of {}",
                Provider::base_url_provider_names().join(", ")
            )));
        }
        if rest.is_empty() {
            let snapshot = self.config.snapshot();
            let current = snapshot
                .base_url_for(&provider)
                .unwrap_or("<unset>")
                .to_string();
            return Ok(CommandResult {
                success: true,
                message: format!("setup url for {provider}: {current}"),
                error_code: None,
                error_fields: None,
            });
        }
        if rest.eq_ignore_ascii_case("clear") {
            return Ok(match self.settings.clear_base_url(&provider) {
                Ok(true) => CommandResult {
                    success: true,
                    message: format!("setup url cleared for {provider}"),
                    error_code: None,
                    error_fields: None,
                },
                Ok(false) => CommandResult {
                    success: true,
                    message: format!("setup url: no base URL was stored for {provider}"),
                    error_code: None,
                    error_fields: None,
                },
                Err(err) => failed_result(format!("setup url clear failed: {err}")),
            });
        }
        if !rest.starts_with("http://") && !rest.starts_with("https://") {
            return Ok(failed_result(
                "setup url failed: base URL must start with http:// or https://".to_string(),
            ));
        }
        match self
            .settings
            .set_base_url(provider.clone(), rest.to_string())
        {
            Ok(()) => Ok(CommandResult {
                success: true,
                message: format!(
                    "setup url stored for {provider} (in {})",
                    self.settings.path().display()
                ),
                error_code: None,
                error_fields: None,
            }),
            Err(err) => Ok(failed_result(format!("setup url save failed: {err}"))),
        }
    }

    fn change_attribution(&self, raw: &str) -> everruns_contracts::error::Result<CommandResult> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("status") {
            let enabled = self.config.attribution_enabled();
            return Ok(CommandResult {
                success: true,
                message: format!(
                    "setup attribution: {} ({})",
                    on_off(enabled),
                    self.settings.path().display()
                ),
                error_code: None,
                error_fields: None,
            });
        }

        let enabled = match parse_on_off(trimmed) {
            Some(enabled) => enabled,
            None => {
                return Ok(failed_result(
                    "setup attribution failed: expected on/off".to_string(),
                ));
            }
        };
        match self.settings.set_attribution(enabled) {
            Ok(()) => Ok(CommandResult {
                success: true,
                message: format!("setup attribution: {}", on_off(enabled)),
                error_code: None,
                error_fields: None,
            }),
            Err(err) => Ok(failed_result(format!(
                "setup attribution save failed: {err}"
            ))),
        }
    }

    fn change_approval(&self, raw: &str) -> everruns_contracts::error::Result<CommandResult> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("status") {
            return Ok(CommandResult {
                success: true,
                message: format!(
                    "setup approval: {} (protective | normal | off) ({})",
                    self.config.approval_mode(),
                    self.settings.path().display()
                ),
                error_code: None,
                error_fields: None,
            });
        }

        let mode = match ApprovalMode::parse(trimmed) {
            Some(mode) => mode,
            None => {
                return Ok(failed_result(
                    "setup approval failed: expected protective, normal, or off".to_string(),
                ));
            }
        };
        match self.settings.set_approval_mode(mode) {
            Ok(()) => Ok(CommandResult {
                success: true,
                message: format!("setup approval: {mode}"),
                error_code: None,
                error_fields: None,
            }),
            Err(err) => Ok(failed_result(format!("setup approval save failed: {err}"))),
        }
    }
}

fn parse_on_off(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Some(true),
        "off" | "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

fn on_off(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}

fn failed_result(message: String) -> CommandResult {
    CommandResult {
        success: false,
        message,
        error_code: None,
        error_fields: None,
    }
}

impl ModelsCapability {
    /// True when no provider preference is saved and no API token is set —
    /// either via env var or in the settings file. Used by the TUI at
    /// startup to auto-open the wizard on a fresh install.
    pub(crate) fn needs_onboarding(settings: &crate::config::Settings) -> bool {
        if settings.default_provider.is_some() {
            return false;
        }
        if env_credential_present() {
            return false;
        }
        settings.tokens.is_empty() && !settings.has_codex_auth()
    }
}

fn env_credential_present() -> bool {
    const VARS: &[&str] = &[
        "OPENAI_API_KEY",
        "CODEX_ACCESS_TOKEN",
        "ANTHROPIC_API_KEY",
        "OPENROUTER_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "OLLAMA_BASE_URL",
        "OLLAMA_API_KEY",
        // CUSTOM_API_KEY is deliberately absent: the custom endpoint is
        // unusable without a base URL, so a stray key alone must not
        // suppress first-run onboarding.
        "CUSTOM_BASE_URL",
    ];
    VARS.iter()
        .any(|var| std::env::var(var).map(|v| !v.is_empty()).unwrap_or(false))
}

/// Controller scaffolding shared by the tests in this module and by
/// `capabilities::model_list`, which drives the same live session through
/// `yolop model use`.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Minimal provider store for controller tests: `change_*` only ever calls
    /// `set_default_model`, which we accept; the reads are never exercised here.
    pub(crate) struct StubProviderStore;

    #[async_trait::async_trait]
    impl everruns_core::ProviderStore for StubProviderStore {
        async fn get_model_spec(
            &self,
            _model_id: everruns_contracts::typed_id::ModelId,
        ) -> everruns_contracts::error::Result<Option<everruns_contracts::model_spec::ModelSpec>>
        {
            Ok(None)
        }
        async fn get_default_model_spec(
            &self,
        ) -> everruns_contracts::error::Result<Option<everruns_contracts::model_spec::ModelSpec>>
        {
            Ok(None)
        }
        async fn get_provider_config(
            &self,
            _provider: &everruns_contracts::runtime_provider::ProviderKey,
        ) -> everruns_contracts::error::Result<
            Option<everruns_contracts::driver_registry::ProviderConfig>,
        > {
            // This stub owns no credentials.
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl RuntimeProviderStore for StubProviderStore {
        async fn set_default_model_spec(
            &self,
            _model: everruns_contracts::model_spec::ModelSpec,
        ) -> everruns_contracts::error::Result<()> {
            Ok(())
        }
    }

    /// A controller wired to a temp settings file and the stub store, plus the
    /// shared provider handle so the test can observe live changes. The returned
    /// `TempDir` must be kept alive for the settings path to stay valid.
    pub(crate) fn test_controller(
        provider: ProviderChoice,
    ) -> (
        SetupController,
        Arc<RwLock<ProviderChoice>>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings = Arc::new(SettingsStore::open(dir.path().join("settings.toml")));
        settings.mock_catalog("openai", &["gpt-5.4", "gpt-5.5", "gpt-6.2-sol"]);
        settings.mock_catalog("anthropic", &["claude-opus-4-8"]);
        // Seed credentials in the settings file so model resolution never depends
        // on ambient env vars (other tests in this binary clear API keys). This
        // keeps the controller tests deterministic without holding the env lock.
        settings
            .set_token("openai".to_string(), "sk-test".to_string())
            .expect("seed openai token");
        settings
            .set_token("anthropic".to_string(), "sk-test".to_string())
            .expect("seed anthropic token");
        let provider = Arc::new(RwLock::new(provider));
        let controller = SetupController {
            provider: provider.clone(),
            provider_store: Arc::new(StubProviderStore),
            config: settings.clone(),
            settings,
            pending_model_choice: Arc::new(RwLock::new(None)),
        };
        (controller, provider, dir)
    }

    /// As [`test_controller`], plus the settings handle, for a caller that must
    /// write settings the controller then reads (the model list).
    pub(crate) fn test_controller_with_settings(
        provider: ProviderChoice,
    ) -> (
        SetupController,
        Arc<RwLock<ProviderChoice>>,
        Arc<SettingsStore>,
        tempfile::TempDir,
    ) {
        let (controller, provider, dir) = test_controller(provider);
        let settings = controller.settings.clone();
        (controller, provider, settings, dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shell_failure_diagnostic_preserves_structured_stream_references() {
        use everruns_core::tool_hooks::AfterToolHook;
        let directory = tempfile::tempdir().unwrap();
        let tool = BashTool::new(Workspace::from_path(directory.path().to_path_buf()));
        let call = everruns_contracts::ToolCall {
            id: "reference-result".into(),
            name: "bash".into(),
            arguments: json!({"command":"false"}),
        };
        let value = json!({"success":false,"exit_code":1,
            "stdout":{"preview":"retained stdout","full_output":"/outputs/command.stdout"},
            "stderr":{"preview":"retained stderr","full_output":"/outputs/command.stderr"}});
        let mut result =
            ToolExecutionResult::success(value.clone()).into_tool_result(&call.id, &call.name);
        ShellOutcomeHook
            .after_exec(
                &call,
                &tool.to_definition(),
                &mut result,
                &everruns_core::ToolContext::new(Default::default()),
            )
            .await;
        let diagnostic: serde_json::Value = serde_json::from_str(
            result
                .error
                .as_ref()
                .unwrap()
                .split_once("Diagnostic result: ")
                .unwrap()
                .1,
        )
        .unwrap();
        assert_eq!(diagnostic["stdout"], value["stdout"]);
        assert_eq!(diagnostic["stderr"], value["stderr"]);
        assert_eq!(result.result, Some(value));
    }

    use test_support::test_controller;

    #[test]
    fn setup_preserves_explicit_model_identity_and_repairs_only_implicit_defaults() {
        let _guard = crate::testing::test_env::lock();
        let keys = ["CUSTOM_BASE_URL", "CUSTOM_API_KEY", "EVERRUNS_CLI_MODEL"];
        let saved: Vec<_> = keys
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();
        for key in keys {
            unsafe {
                std::env::remove_var(key);
            }
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                for explicit in [true, false] {
                    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
                    let base = format!("http://{}/v1", server.server_addr());
                    let request = std::thread::spawn(move || {
                        let request = server
                            .recv_timeout(std::time::Duration::from_secs(10))
                            .unwrap()
                            .unwrap();
                        assert_eq!(request.url(), "/v1/models");
                        request
                            .respond(tiny_http::Response::from_string(
                                r#"{"data":[{"id":"available-model"}]}"#,
                            ))
                            .unwrap();
                    });
                    let (controller, provider, _dir) = test_controller(ProviderChoice::Sim);
                    controller
                        .settings
                        .set_base_url("custom".into(), base)
                        .unwrap();
                    controller
                        .settings
                        .set_model("custom".into(), "missing-model".into())
                        .unwrap();
                    let result = controller
                        .change_provider(if explicit {
                            "custom missing-model"
                        } else {
                            "custom"
                        })
                        .await
                        .unwrap();
                    if explicit {
                        assert!(!result.success, "{}", result.message);
                        assert!(
                            result.message.contains("not available"),
                            "{}",
                            result.message
                        );
                        assert_eq!(provider.read().unwrap().provider_name(), "llmsim");
                    } else {
                        assert!(result.success, "{}", result.message);
                        assert_eq!(provider.read().unwrap().model_id(), "available-model");
                    }
                    assert_eq!(
                        controller.settings.snapshot().model_for("custom"),
                        Some("missing-model")
                    );
                    request.join().unwrap();
                }
            });
        for (key, value) in saved {
            unsafe {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    // ---------- live-config persistence (via SetupController; tools removed) ----------

    #[tokio::test]
    async fn rejected_catalog_selection_preserves_live_and_saved_model() {
        let (controller, provider, _dir) = test_controller(ProviderChoice::Sim);
        let result = controller
            .change_provider_and_persist("openai missing")
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(provider.read().unwrap().provider_name(), "llmsim");
        assert!(controller.settings.snapshot().default_provider.is_none());
    }

    #[tokio::test]
    async fn model_choice_is_persisted_only_after_a_successful_turn() {
        let (controller, _provider, _dir) = test_controller(ProviderChoice::OpenAi {
            model: "gpt-5.5".to_string(),
            reasoning_effort: None,
        });

        controller
            .change_model_and_persist("gpt-5.4")
            .await
            .expect("change model");
        let before = controller.settings.snapshot();
        assert_eq!(before.default_models.get("openai"), None);
        assert_eq!(before.default_provider, None);

        let warning = SetupController::persist_pending_model_choice(
            &controller.settings,
            &controller.pending_model_choice,
        );
        assert!(warning.is_empty(), "unexpected warning: {warning}");
        let after = controller.settings.snapshot();
        assert_eq!(
            after.default_models.get("openai").map(String::as_str),
            Some("gpt-5.4 none")
        );
        assert_eq!(after.default_provider.as_deref(), Some("openai"));
    }

    #[test]
    fn models_capability_is_cli_driven() {
        let (controller, _provider, _dir) = test_controller(ProviderChoice::Sim);
        let capability = ModelsCapability {
            provider: controller.provider.clone(),
            provider_store: controller.provider_store.clone(),
            config: controller.config.clone(),
            settings: controller.settings.clone(),
            pending_model_choice: controller.pending_model_choice.clone(),
        };
        // Model and session configuration goes through `yolop model ...` and
        // `yolop setup ...`; no model-invoked mutation tools remain.
        assert!(capability.tools().is_empty());
        let prompt = capability.system_prompt_addition().expect("setup prompt");
        // system_prompt_addition is raw text: the host wraps it once. Tags here
        // would render twice (see agent_commands, client_commands).
        assert!(!prompt.contains("<capability"));
        assert!(!prompt.contains("</capability>"));
        assert!(prompt.contains("yolop model"));
        assert!(prompt.contains("yolop setup"));
    }

    #[test]
    fn needs_onboarding_true_for_empty_settings() {
        // Serialize against every other env-mutating test in this
        // binary; cf. `crate::testing::test_env`.
        let _guard = crate::testing::test_env::lock();
        unsafe {
            std::env::remove_var("OPENAI_API_KEY");
            std::env::remove_var("ANTHROPIC_API_KEY");
            std::env::remove_var("OPENROUTER_API_KEY");
            std::env::remove_var("GEMINI_API_KEY");
            std::env::remove_var("GOOGLE_API_KEY");
            std::env::remove_var("OLLAMA_BASE_URL");
            std::env::remove_var("OLLAMA_API_KEY");
            std::env::remove_var("CUSTOM_BASE_URL");
            std::env::remove_var("CUSTOM_API_KEY");
        }
        let settings = crate::config::Settings::default();
        assert!(ModelsCapability::needs_onboarding(&settings));
    }

    #[test]
    fn needs_onboarding_ignores_custom_api_key_without_base_url() {
        // A stray CUSTOM_API_KEY is not a usable credential: without a base
        // URL the custom provider cannot run, so onboarding must still open.
        let _guard = crate::testing::test_env::lock();
        unsafe {
            std::env::remove_var("OPENAI_API_KEY");
            std::env::remove_var("ANTHROPIC_API_KEY");
            std::env::remove_var("OPENROUTER_API_KEY");
            std::env::remove_var("GEMINI_API_KEY");
            std::env::remove_var("GOOGLE_API_KEY");
            std::env::remove_var("OLLAMA_BASE_URL");
            std::env::remove_var("OLLAMA_API_KEY");
            std::env::remove_var("CUSTOM_BASE_URL");
            std::env::set_var("CUSTOM_API_KEY", "sk-orphan");
        }
        let settings = crate::config::Settings::default();
        assert!(ModelsCapability::needs_onboarding(&settings));

        unsafe {
            std::env::set_var("CUSTOM_BASE_URL", "http://localhost:8000/v1");
        }
        assert!(!ModelsCapability::needs_onboarding(&settings));
        unsafe {
            std::env::remove_var("CUSTOM_BASE_URL");
            std::env::remove_var("CUSTOM_API_KEY");
        }
    }

    #[test]
    fn needs_onboarding_false_when_provider_is_saved() {
        let settings = crate::config::Settings {
            default_provider: Some("anthropic".to_string()),
            ..Default::default()
        };
        assert!(!ModelsCapability::needs_onboarding(&settings));
    }

    #[test]
    fn needs_onboarding_false_when_token_is_saved() {
        let mut tokens = std::collections::BTreeMap::new();
        tokens.insert("openai".to_string(), "sk-test".to_string());
        let settings = crate::config::Settings {
            default_provider: None,
            tokens,
            ..Default::default()
        };
        assert!(!ModelsCapability::needs_onboarding(&settings));
    }

    #[test]
    fn shell_output_format_ignores_whitespace_only_streams() {
        let value = serde_json::json!({
            "stdout": "\n",
            "stderr": "   \n",
            "exit_code": 0,
        });

        assert_eq!(format_shell_output(&value), "exit 0");
    }

    #[test]
    fn environment_context_renders_requested_fields() {
        let rendered = render_environment_context(&EnvironmentContext {
            cwd: "/repo".to_string(),
            client_ui: ClientUiContext::Tui,
            shell: "zsh".to_string(),
            current_date: "2026-05-20".to_string(),
            timezone: "America/Chicago".to_string(),
            git_repo: Some("https://github.com/everruns/everruns.git".to_string()),
            git_user: Some("Chal & Yi".to_string()),
            git_email: Some("chalyi@example.com".to_string()),
            repo_root: "/repo".to_string(),
            git_current_branch: Some("feature<context>".to_string()),
            worktree_path: None,
            contributions: BTreeMap::from([
                ("team".to_string(), "payments".to_string()),
                ("thread".to_string(), "review".to_string()),
                ("unsafe<name>".to_string(), "value & more".to_string()),
            ]),
        });

        assert!(rendered.starts_with("<environment_context>\n"));
        assert!(rendered.contains("  <cwd>/repo</cwd>\n"));
        assert!(rendered.contains("  <client_ui>TUI</client_ui>\n"));
        assert!(rendered.contains(
            "  <ui_capabilities>supports_markdown, supports_markdown_mermaid</ui_capabilities>\n"
        ));
        assert!(rendered.contains("  <shell>zsh</shell>\n"));
        assert!(rendered.contains("  <current_date>2026-05-20</current_date>\n"));
        assert!(rendered.contains("  <timezone>America/Chicago</timezone>\n"));
        assert!(
            rendered.contains("  <git_repo>https://github.com/everruns/everruns.git</git_repo>\n")
        );
        assert!(rendered.contains("  <git_user>Chal &amp; Yi</git_user>\n"));
        assert!(rendered.contains("  <git_email>chalyi@example.com</git_email>\n"));
        assert!(
            rendered
                .contains("  <git_current_branch>feature&lt;context&gt;</git_current_branch>\n")
        );
        assert!(rendered.contains("  <team>payments</team>\n"));
        assert!(rendered.contains("  <thread>review</thread>\n"));
        // Invalid element names cannot render as first-class tags, so the
        // registry entry is skipped instead of producing malformed XML.
        assert!(!rendered.contains("unsafe"));
        assert!(!rendered.contains("value & more"));
        assert!(rendered.ends_with("</environment_context>"));
    }

    #[test]
    fn env_context_key_validation() {
        for key in ["team", "repo_tier", "editor", "_private", "a-b.c_d9"] {
            assert!(is_valid_env_context_key(key), "{key}");
        }
        for key in [
            "",
            "9lives",
            "has space",
            "unsafe<name>",
            "a/b",
            "cwd",
            "shell",
            "client_ui",
            "repo_root",
            "git_worktree",
            "current_date",
            "timezone",
            "git_repo",
            "git_user",
            "git_email",
            "git_current_branch",
            "ui_capabilities",
        ] {
            assert!(!is_valid_env_context_key(key), "{key}");
        }
        assert!(!is_valid_env_context_key(&"k".repeat(65)));
    }

    #[test]
    fn env_context_pair_parsing() {
        assert_eq!(
            parse_env_context_pair("team=payments"),
            Ok(("team".to_string(), "payments".to_string()))
        );
        assert_eq!(
            parse_env_context_pair("k=a=b"),
            Ok(("k".to_string(), "a=b".to_string()))
        );
        for arg in [
            "no-equals",
            "=value",
            "9bad=value",
            "has space=value",
            "cwd=value",
            "shell=zsh",
            "team=",
        ] {
            assert!(parse_env_context_pair(arg).is_err(), "{arg}");
        }
        // The editor key parses: protocol detection wins over it in ACP
        // sessions, CLI wins everywhere else.
        assert_eq!(
            parse_env_context_pair("editor=paseo/dev"),
            Ok(("editor".to_string(), "paseo/dev".to_string()))
        );
    }

    #[test]
    fn env_context_pair_merging() {
        assert_eq!(merge_env_context_pairs(&[]), Ok(vec![]));
        assert_eq!(
            merge_env_context_pairs(&[
                "team=payments".to_string(),
                "team=platform".to_string(),
                "tier=prod".to_string(),
            ]),
            Ok(vec![
                ("team".to_string(), "platform".to_string()),
                ("tier".to_string(), "prod".to_string()),
            ])
        );
        assert!(merge_env_context_pairs(&["bogus".to_string()]).is_err());
        assert!(merge_env_context_pairs(&["cwd=/x".to_string()]).is_err());
    }

    #[test]
    fn editor_identity_detection() {
        assert!(is_paseo_client_name("Paseo"));
        assert!(is_paseo_client_name("paseo"));
        assert!(is_paseo_client_name("PASEO"));
        assert!(!is_paseo_client_name("zed"));
        assert!(!is_paseo_client_name(""));

        assert_eq!(
            format_editor_context_value("Paseo", Some("dev")),
            "paseo/dev"
        );
        assert_eq!(format_editor_context_value("Paseo", None), "paseo");
        assert_eq!(format_editor_context_value("Paseo", Some("  ")), "paseo");
        assert_eq!(
            format_editor_context_value("", None),
            EDITOR_CONTEXT_UNKNOWN
        );

        let paseo = EditorClientIdentity::new("Paseo", Some("dev"));
        assert!(paseo.is_paseo);
        assert_eq!(paseo.context_value(), "paseo/dev");

        let zed = EditorClientIdentity::new("Zed", Some("1.0"));
        assert!(!zed.is_paseo);
        assert_eq!(zed.context_value(), "zed/1.0");

        let unknown = EditorClientIdentity::unknown();
        assert!(!unknown.is_paseo);
        assert_eq!(unknown.context_value(), EDITOR_CONTEXT_UNKNOWN);
        assert_eq!(
            EditorClientIdentity::new("", None),
            EditorClientIdentity::unknown()
        );

        assert_eq!(
            EditorClientIdentity::from_override("paseo:1.2.3"),
            Some(EditorClientIdentity::new("paseo", Some("1.2.3")))
        );
        assert_eq!(
            EditorClientIdentity::from_override("zed"),
            Some(EditorClientIdentity::new("zed", None))
        );
        assert_eq!(EditorClientIdentity::from_override(""), None);
        assert_eq!(EditorClientIdentity::from_override("   "), None);
    }

    /// The transcript renderer is what decides what gets drawn, so the list
    /// follows the host: yolop paints the TUI itself, an ACP editor renders the
    /// markdown its own way, and `--print` emits raw text.
    ///
    /// Mermaid over ACP is the case the additive list exists for — unlisted,
    /// because the protocol never says whether the editor draws it.
    #[test]
    fn ui_capabilities_follow_the_client_ui() {
        assert_eq!(
            ClientUiContext::Tui.ui_capabilities(),
            ["supports_markdown", "supports_markdown_mermaid"]
        );
        assert_eq!(
            ClientUiContext::Acp.ui_capabilities(),
            ["supports_markdown"]
        );
        assert!(ClientUiContext::Print.ui_capabilities().is_empty());
        assert!(ClientUiContext::None.ui_capabilities().is_empty());
    }

    /// End to end through the capability the runtime registers, so the field
    /// is proven to reach the assembled prompt rather than only the renderer.
    #[tokio::test]
    async fn environment_capability_contributes_ui_capabilities() {
        let dir = std::env::temp_dir();
        let capability = CodingCliEnvironmentCapability::new(
            dir.clone(),
            Arc::new(RwLock::new(dir)),
            ClientUiContext::Tui,
            EnvironmentContextRegistry::default(),
        );
        let ctx = everruns_core::capabilities::SystemPromptContext::without_file_store(
            everruns_contracts::typed_id::SessionId::new(),
        );

        let contribution = capability
            .system_prompt_contribution(&ctx, &serde_json::Value::Null)
            .await
            .expect("environment context always contributes");

        assert!(
            contribution.contains(
                "<ui_capabilities>supports_markdown, supports_markdown_mermaid</ui_capabilities>"
            ),
            "{contribution}"
        );
    }

    /// A host that renders nothing says so, rather than dropping the field and
    /// leaving the model to guess whether it was simply not computed.
    #[test]
    fn environment_context_reports_no_ui_capabilities_for_print() {
        let rendered = render_environment_context(&EnvironmentContext {
            cwd: "/repo".to_string(),
            client_ui: ClientUiContext::Print,
            shell: "zsh".to_string(),
            current_date: "2026-05-20".to_string(),
            timezone: "America/Chicago".to_string(),
            git_repo: None,
            git_user: None,
            git_email: None,
            repo_root: "/repo".to_string(),
            git_current_branch: None,
            worktree_path: None,
            contributions: BTreeMap::new(),
        });

        assert!(rendered.contains("  <client_ui>print</client_ui>\n"));
        assert!(rendered.contains("  <ui_capabilities>none</ui_capabilities>\n"));
    }

    #[test]
    fn redact_git_remote_secret_removes_http_userinfo() {
        let remote = "https://user:ghp_SUPERSECRET@github.com/org/private.git";
        assert_eq!(
            redact_git_remote_secret(remote),
            "https://github.com/org/private.git"
        );
    }

    #[test]
    fn redact_git_remote_secret_leaves_non_url_remote_unchanged() {
        let remote = "git@github.com:everruns/everruns.git";
        assert_eq!(redact_git_remote_secret(remote), remote);
    }

    #[test]
    fn redact_git_remote_secret_preserves_ssh_url_username() {
        let remote = "ssh://git@github.com/everruns/everruns.git";
        assert_eq!(redact_git_remote_secret(remote), remote);
    }

    #[test]
    fn redact_git_remote_secret_removes_http_token_only_userinfo() {
        let remote = "https://ghp_TOKEN@github.com/org/private.git";
        assert_eq!(
            redact_git_remote_secret(remote),
            "https://github.com/org/private.git"
        );
    }

    #[test]
    fn redact_git_remote_secret_leaves_https_without_userinfo_unchanged() {
        let remote = "https://github.com/everruns/everruns.git";
        assert_eq!(redact_git_remote_secret(remote), remote);
    }

    #[test]
    fn setup_token_save_clear_status_covers_meta() {
        let (controller, _provider, _dir) = test_controller(ProviderChoice::Sim);
        // Save drives the real setup entry point; meta is the regression case
        // that the old hand-written token list rejected.
        let saved = controller
            .change_token("meta sk-meta-test")
            .expect("change token");
        assert!(saved.success, "meta token save failed: {}", saved.message);
        assert!(saved.message.contains("setup token stored for meta"));
        assert!(controller.settings.snapshot().has_token("meta"));

        let status = controller.change_token("").expect("token status");
        assert!(status.success);
        assert!(
            status.message.contains("meta: stored"),
            "status: {}",
            status.message
        );

        let cleared = controller.change_token("meta clear").expect("clear token");
        assert!(cleared.success, "meta clear failed: {}", cleared.message);
        assert!(!controller.settings.snapshot().has_token("meta"));

        let url = controller
            .change_base_url("meta https://example.invalid")
            .expect("base url gate");
        assert!(!url.success);
        assert!(url.message.contains("unknown provider `meta`"));
    }
}
