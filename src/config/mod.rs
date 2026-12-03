// Persistent yolop settings — preferred provider, optional per-provider
// API tokens, per-provider model picks, custom endpoint base URLs, and
// small behavior toggles.
//
// Stored at `<config_dir>/yolop/settings.toml` (`~/.config/yolop/settings.toml`
// on Linux). The `/setup` capability writes through `SettingsStore` so user
// choices survive across runs.
//
// Tokens are written with 0o600 on Unix (owner-only) and are still less
// secure than a real secret manager — they sit in plain text on disk. The
// `/setup` command can remove a stored entry. Env vars
// (OPENAI_API_KEY, ANTHROPIC_API_KEY, …) continue to take precedence so a
// per-run override is always possible.

pub mod capability_settings;
pub mod hook_trust;
pub mod hooks;
pub mod mcp;
pub mod model_list;
pub(crate) mod oauth_store;
pub mod paths;
pub mod profile;
pub mod schema;
pub mod service;

use crate::config::capability_settings::{
    CapabilityOverride, capabilities_to_toml, parse_capabilities_table,
};
use crate::config::mcp::McpSettings;
use crate::config::model_list::{ModelEntry, models_to_toml, parse_models_list};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::SystemTime;
use toml::Table;
use toml::Value;

// Shared credential shapes; Yolop owns their on-disk settings representation.
pub use everruns_drivers::chatgpt::{ChatGptRegistration, CodexAuth, OpenSourceGrant};

/// When yolop provisions an isolated git worktree for code changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorktreesMode {
    /// Create a worktree when the user prompt looks like implementation work.
    #[default]
    Auto,
    /// Always use a worktree in git repositories.
    Always,
    /// Never create worktrees; operate in the resolved cwd.
    Off,
}

impl WorktreesMode {
    pub fn as_str(self) -> &'static str {
        match self {
            WorktreesMode::Auto => "auto",
            WorktreesMode::Always => "always",
            WorktreesMode::Off => "off",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "default" => Some(Self::Auto),
            "always" | "on" => Some(Self::Always),
            "off" | "none" | "disabled" => Some(Self::Off),
            _ => None,
        }
    }
}

impl std::fmt::Display for WorktreesMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Filesystem and network containment used for arbitrary shell commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxMode {
    /// Host reads plus private-temp writes; workspace writes and network denied.
    ReadOnly,
    /// Host reads plus workspace/private-temp writes; network denied.
    WorkspaceWrite,
    /// Explicitly run commands directly on the host. Dangerous.
    #[default]
    DangerFullAccess,
}

impl SandboxMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::DangerFullAccess => "danger-full-access",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read-only" | "readonly" => Some(Self::ReadOnly),
            "workspace-write" | "workspace" | "native" | "on" | "default" => {
                Some(Self::WorkspaceWrite)
            }
            "danger-full-access" | "full-access" | "off" | "none" | "disabled" | "unsafe-host" => {
                Some(Self::DangerFullAccess)
            }
            _ => None,
        }
    }
}

impl std::str::FromStr for SandboxMode {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw).ok_or_else(|| {
            format!(
                "unknown sandbox mode `{raw}`; expected read-only, workspace-write, or danger-full-access"
            )
        })
    }
}

/// When a shell command must stop for explicit user approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApprovalPolicy {
    /// Ask before commands outside Yolop's conservative read-only allowlist.
    Untrusted,
    /// Try inside the sandbox, then ask before retrying a sandbox denial with full access.
    OnFailure,
    /// Work inside the sandbox and ask only when the model requests full access.
    #[default]
    OnRequest,
    /// Never prompt or grant full-access escalation.
    Never,
}

impl ApprovalPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Untrusted => "untrusted",
            Self::OnFailure => "on-failure",
            Self::OnRequest => "on-request",
            Self::Never => "never",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "untrusted" => Some(Self::Untrusted),
            "on-failure" | "on_failure" => Some(Self::OnFailure),
            "on-request" | "on_request" | "auto" | "default" => Some(Self::OnRequest),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

impl std::fmt::Display for ApprovalPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// running critical actions. Soft approval is prompt-engineering, not a
/// hard gate: the chosen level is injected into the system prompt so the
/// model itself decides when to ask, batches safe calls, and the user
/// approves in plain text ("yes", "approved"). See `capabilities::approval`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApprovalMode {
    /// Ask before any state-changing action — the lowest threshold.
    Protective,
    /// Ask only before clearly destructive, irreversible, or outward-facing
    /// actions. The default.
    #[default]
    Normal,
    /// Never pause for approval; act autonomously.
    Off,
}

impl ApprovalMode {
    /// Canonical lowercase name, as written to settings.toml and shown in
    /// the status bar.
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalMode::Protective => "protective",
            ApprovalMode::Normal => "normal",
            ApprovalMode::Off => "off",
        }
    }

    /// Parse a user- or config-supplied level. Accepts the canonical names
    /// plus a few intuitive aliases so natural-language requests ("be more
    /// paranoid", "yolo mode") and config files both resolve.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "protective" | "strict" | "paranoid" | "high" | "careful" => Some(Self::Protective),
            "normal" | "default" | "medium" | "standard" => Some(Self::Normal),
            "off" | "none" | "yolo" | "disabled" | "low" => Some(Self::Off),
            _ => None,
        }
    }
}

impl std::fmt::Display for ApprovalMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// TOML integers are signed; zero and negative limits are invalid.
pub(super) fn positive_integer(table: &Table, key: &str) -> Option<u64> {
    table
        .get(key)?
        .as_integer()
        .filter(|value| *value > 0)
        .map(|value| value as u64)
}

#[derive(Debug, Clone)]
pub struct Settings {
    /// The default provider, used when no `--provider` flag is given. A value
    /// here takes precedence over environment-credential auto-detection, which
    /// applies only when this is unset. Persisted as the `default_provider` key
    /// (the legacy `provider` key is still read for backward compatibility).
    pub default_provider: Option<String>,
    pub tokens: BTreeMap<String, String>,
    /// The user's model list (`[[models]]` in settings.toml): the ordered,
    /// cross-provider menu `/model`, the status bar, and ACP offer. Empty means
    /// never configured, and `model_list::default_models` stands in.
    pub models: Vec<ModelEntry>,
    /// Last model spec chosen per provider (`[default_models]`), in the
    /// provider-relative `model [effort]` form `/setup model` accepts. Lets a
    /// model pick survive restarts and provider switches. This is remembered
    /// state, not a menu; the menu is `models` above.
    pub default_models: BTreeMap<String, String>,
    /// Endpoint base URLs keyed by provider. Today only `custom` (the
    /// generic OpenAI-compatible provider) writes here.
    pub base_urls: BTreeMap<String, String>,
    /// ChatGPT/Codex OAuth credentials. Kept separate from `[tokens]` because
    /// subscription auth needs refresh/account metadata, not just a bearer key.
    pub codex_auth: Option<CodexAuth>,
    pub attribution: bool,
    /// Soft-approval paranoia level, injected into the system prompt each
    /// turn. Central, cross-session, surfaced in the status bar.
    pub approval_mode: ApprovalMode,
    /// Hard shell escalation policy, independent from soft approval.
    pub approval_policy: ApprovalPolicy,
    /// Whether the TUI auto-starts a turn when a background task finishes while
    /// idle (proactive wake). On by default; disable for a quieter session.
    pub proactive_wake: bool,
    /// Maximum automatic continuation turns after the original turn.
    pub continuation_max_turns: u64,
    /// Provider-reported token budget across automatic continuations.
    pub continuation_max_tokens: u64,
    /// Elapsed time budget from the first automatic continuation, in seconds.
    pub continuation_max_seconds: u64,
    /// Whether `--acp` offers the loopback provider setup page: an extra ACP
    /// authentication method, and a link posted when a session opens with no
    /// provider connected. Off by default; the page binds a local HTTP
    /// listener, so it is opt-in per user rather than always live.
    pub acp_setup_page: bool,
    /// Git worktree isolation for code changes (`auto`, `always`, `off`).
    pub worktrees: WorktreesMode,
    /// Sandbox boundary for arbitrary shell commands.
    pub sandbox: SandboxMode,
    /// Interactive-TUI color theme: `yolop` (yolop's own palette) or a bundled
    /// tuika preset name. `None` means the default (yolop's palette). The
    /// `--theme` flag overrides this for a single run.
    pub theme: Option<String>,
    /// OAuth client ID for new ChatGPT (Codex) sign-ins. `None` means the
    /// borrowed Codex CLI client; `YOLOP_CHATGPT_CLIENT_ID` overrides this.
    /// See `crate::auth::codex::configured_client_id`.
    pub chatgpt_client_id: Option<String>,
    /// Which route a new ChatGPT sign-in takes: `open-source` (default) or
    /// `codex`. `YOLOP_CHATGPT_SIGN_IN` overrides this. See
    /// `crate::auth::siwc::configured_sign_in`.
    pub chatgpt_sign_in: Option<String>,
    /// This host's stable `ext_agent_host_id` for the open-source route,
    /// generated once on first use and never user-edited.
    pub chatgpt_host_id: Option<String>,
    /// The dynamically registered client for the open-source route.
    pub chatgpt_registration: Option<ChatGptRegistration>,
    /// OpenAI service tier for every turn (`flex`, `priority`, `fast`,
    /// `ultrafast`). `None` is the standard tier; `YOLOP_SPEED` overrides it.
    /// See `crate::runtime::speed`.
    pub speed: Option<String>,
    /// Global MCP servers (`[mcp.servers.<name>]` in settings.toml). Repo
    /// `.mcp.json` HTTP entries override these by name; stdio entries are ignored.
    pub mcp: McpSettings,
    /// Ordered harness capability overrides (`[[capabilities]]` in settings.toml).
    pub capabilities: Vec<CapabilityOverride>,
    /// Extra system-prompt text contributed by the active profile. Profile-only:
    /// never parsed from, nor written to, `settings.toml`; standing instructions
    /// for every session belong in memory or `AGENTS.md`, not global settings.
    pub instructions: Option<String>,
    /// Extra skills directory contributed by the active profile. Profile-only,
    /// for the same reason.
    pub skills_dir: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_provider: None,
            tokens: BTreeMap::new(),
            models: Vec::new(),
            default_models: BTreeMap::new(),
            base_urls: BTreeMap::new(),
            codex_auth: None,
            attribution: true,
            approval_mode: ApprovalMode::Normal,
            approval_policy: ApprovalPolicy::OnRequest,
            proactive_wake: true,
            continuation_max_turns: 5,
            continuation_max_tokens: 256_000,
            continuation_max_seconds: 600,
            acp_setup_page: false,
            worktrees: WorktreesMode::Auto,
            sandbox: SandboxMode::DangerFullAccess,
            theme: None,
            chatgpt_client_id: None,
            chatgpt_sign_in: None,
            chatgpt_host_id: None,
            chatgpt_registration: None,
            speed: None,
            mcp: McpSettings::default(),
            capabilities: Vec::new(),
            instructions: None,
            skills_dir: None,
        }
    }
}

impl Settings {
    pub fn from_table(table: &Table) -> Self {
        // Read the current `default_provider` key, falling back to the legacy
        // `provider` key so pre-rename settings files keep working.
        let default_provider = table
            .get("default_provider")
            .or_else(|| table.get("provider"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let attribution = table
            .get("attribution")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let approval_mode = table
            .get("approval_mode")
            .and_then(Value::as_str)
            .and_then(ApprovalMode::parse)
            .unwrap_or_default();
        let approval_policy = table
            .get("approval_policy")
            .and_then(Value::as_str)
            .and_then(ApprovalPolicy::parse)
            .unwrap_or_default();
        let proactive_wake = table
            .get("proactive_wake")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let acp_setup_page = table
            .get("acp_setup_page")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let worktrees = table
            .get("worktrees")
            .and_then(Value::as_str)
            .and_then(WorktreesMode::parse)
            .unwrap_or_default();
        let sandbox = table
            .get("sandbox_mode")
            .or_else(|| table.get("sandbox"))
            .and_then(Value::as_str)
            .and_then(SandboxMode::parse)
            .unwrap_or_default();
        let theme = table
            .get("theme")
            .and_then(Value::as_str)
            .map(str::to_string);
        let chatgpt_client_id = table
            .get("chatgpt_client_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let non_empty = |key: &str| {
            table
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let chatgpt_sign_in = non_empty("chatgpt_sign_in");
        let chatgpt_host_id = non_empty("chatgpt_host_id");
        let chatgpt_registration = table
            .get("chatgpt_registration")
            .and_then(Value::as_table)
            .and_then(parse_chatgpt_registration);
        let speed = table
            .get("speed")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let string_map = |key: &str| {
            let mut map = BTreeMap::new();
            if let Some(t) = table.get(key).and_then(Value::as_table) {
                for (k, v) in t {
                    if let Some(s) = v.as_str() {
                        map.insert(k.clone(), s.to_string());
                    }
                }
            }
            map
        };
        let codex_auth = table
            .get("codex_auth")
            .and_then(Value::as_table)
            .and_then(parse_codex_auth);
        Self {
            default_provider,
            tokens: string_map("tokens"),
            models: parse_models_list(table),
            // `models` written as a table is the pre-list layout: a per-provider
            // default map. Read it as `default_models` so an existing settings
            // file keeps its remembered picks after the key split.
            default_models: match table.get("models") {
                Some(Value::Table(_)) => string_map("models"),
                _ => string_map("default_models"),
            },
            base_urls: string_map("base_urls"),
            codex_auth,
            attribution,
            approval_mode,
            approval_policy,
            proactive_wake,
            continuation_max_turns: positive_integer(table, "continuation_max_turns")
                .unwrap_or(Self::default().continuation_max_turns),
            continuation_max_tokens: positive_integer(table, "continuation_max_tokens")
                .unwrap_or(Self::default().continuation_max_tokens),
            continuation_max_seconds: positive_integer(table, "continuation_max_seconds")
                .unwrap_or(Self::default().continuation_max_seconds),
            acp_setup_page,
            worktrees,
            sandbox,
            theme,
            chatgpt_client_id,
            chatgpt_sign_in,
            chatgpt_host_id,
            chatgpt_registration,
            speed,
            mcp: parse_mcp_settings(table),
            capabilities: parse_capabilities_table(table),
            instructions: None,
            skills_dir: None,
        }
    }

    pub fn to_table(&self) -> Table {
        let mut table = Table::new();
        if let Some(p) = &self.default_provider {
            table.insert("default_provider".to_string(), Value::String(p.clone()));
        }
        if !self.attribution {
            table.insert("attribution".to_string(), Value::Boolean(false));
        }
        // Only persist when disabled so settings.toml stays sparse.
        if !self.proactive_wake {
            table.insert("proactive_wake".to_string(), Value::Boolean(false));
        }
        if self.continuation_max_turns != Self::default().continuation_max_turns {
            table.insert(
                "continuation_max_turns".to_string(),
                Value::Integer(self.continuation_max_turns as i64),
            );
        }
        if self.continuation_max_tokens != Self::default().continuation_max_tokens {
            table.insert(
                "continuation_max_tokens".to_string(),
                Value::Integer(self.continuation_max_tokens as i64),
            );
        }
        if self.continuation_max_seconds != Self::default().continuation_max_seconds {
            table.insert(
                "continuation_max_seconds".to_string(),
                Value::Integer(self.continuation_max_seconds as i64),
            );
        }
        // Off by default, so only an opt-in is worth writing.
        if self.acp_setup_page {
            table.insert("acp_setup_page".to_string(), Value::Boolean(true));
        }
        // Only persist a non-default level so settings.toml stays sparse.
        if self.approval_mode != ApprovalMode::Normal {
            table.insert(
                "approval_mode".to_string(),
                Value::String(self.approval_mode.as_str().to_string()),
            );
        }
        if self.approval_policy != ApprovalPolicy::OnRequest {
            table.insert(
                "approval_policy".to_string(),
                Value::String(self.approval_policy.as_str().to_string()),
            );
        }
        if self.worktrees != WorktreesMode::Auto {
            table.insert(
                "worktrees".to_string(),
                Value::String(self.worktrees.as_str().to_string()),
            );
        }
        if self.sandbox != SandboxMode::DangerFullAccess {
            table.insert(
                "sandbox_mode".to_string(),
                Value::String(self.sandbox.as_str().to_string()),
            );
        }
        // Only persist a real selection; `yolop`/unset both mean the default.
        if let Some(theme) = self
            .theme
            .as_deref()
            .filter(|t| !t.eq_ignore_ascii_case("yolop"))
        {
            table.insert("theme".to_string(), Value::String(theme.to_string()));
        }

        if let Some(client_id) = self.chatgpt_client_id.as_deref() {
            table.insert(
                "chatgpt_client_id".to_string(),
                Value::String(client_id.to_string()),
            );
        }
        if let Some(sign_in) = self.chatgpt_sign_in.as_deref() {
            table.insert(
                "chatgpt_sign_in".to_string(),
                Value::String(sign_in.to_string()),
            );
        }
        if let Some(host_id) = self.chatgpt_host_id.as_deref() {
            table.insert(
                "chatgpt_host_id".to_string(),
                Value::String(host_id.to_string()),
            );
        }
        if let Some(registration) = &self.chatgpt_registration {
            table.insert(
                "chatgpt_registration".to_string(),
                Value::Table(chatgpt_registration_to_table(registration)),
            );
        }
        if let Some(speed) = self.speed.as_deref() {
            table.insert("speed".to_string(), Value::String(speed.to_string()));
        }
        let mut insert_map = |key: &str, map: &BTreeMap<String, String>| {
            if !map.is_empty() {
                let mut t = Table::new();
                for (k, v) in map {
                    t.insert(k.clone(), Value::String(v.clone()));
                }
                table.insert(key.to_string(), Value::Table(t));
            }
        };
        insert_map("tokens", &self.tokens);
        insert_map("default_models", &self.default_models);
        insert_map("base_urls", &self.base_urls);
        if let Some(auth) = &self.codex_auth {
            table.insert(
                "codex_auth".to_string(),
                Value::Table(codex_auth_to_table(auth)),
            );
        }
        if !self.mcp.servers.is_empty() {
            table.insert(
                "mcp".to_string(),
                Value::Table(mcp_settings_to_table(&self.mcp)),
            );
        }
        if !self.models.is_empty() {
            table.insert(
                "models".to_string(),
                Value::Array(models_to_toml(&self.models)),
            );
        }
        let caps = capabilities_to_toml(&self.capabilities);
        if let Value::Array(items) = caps
            && !items.is_empty()
        {
            table.insert("capabilities".to_string(), Value::Array(items));
        }
        table
    }

    pub fn token_for(&self, provider: &str) -> Option<&str> {
        self.tokens.get(provider).map(String::as_str)
    }

    pub fn has_token(&self, provider: &str) -> bool {
        self.tokens.contains_key(provider)
    }

    /// The model list as configured, falling back to the built-in default
    /// menu when the user has never set one. Credential filtering is *not*
    /// applied here; that needs provider-usability knowledge and belongs to
    /// `capabilities::model_list`.
    pub fn model_list(&self) -> Vec<ModelEntry> {
        if self.models.is_empty() {
            model_list::default_models()
        } else {
            self.models.clone()
        }
    }

    pub fn model_for(&self, provider: &str) -> Option<&str> {
        self.default_models.get(provider).map(String::as_str)
    }

    pub fn base_url_for(&self, provider: &str) -> Option<&str> {
        self.base_urls.get(provider).map(String::as_str)
    }

    pub fn codex_auth(&self) -> Option<&CodexAuth> {
        self.codex_auth.as_ref()
    }

    pub fn has_codex_auth(&self) -> bool {
        self.codex_auth
            .as_ref()
            .is_some_and(|auth| !auth.access_token.is_empty())
    }

    pub fn attribution_enabled(&self) -> bool {
        self.attribution
    }

    pub fn approval_mode(&self) -> ApprovalMode {
        self.approval_mode
    }

    pub fn approval_policy(&self) -> ApprovalPolicy {
        self.approval_policy
    }

    pub fn proactive_wake_enabled(&self) -> bool {
        self.proactive_wake
    }

    pub fn acp_setup_page_enabled(&self) -> bool {
        self.acp_setup_page
    }

    pub fn worktrees_mode(&self) -> WorktreesMode {
        self.worktrees
    }

    pub fn sandbox_mode(&self) -> SandboxMode {
        self.sandbox
    }

    /// The persisted TUI theme name, if the user selected a non-default one.
    /// `None` (and `yolop`) both mean yolop's own palette.
    pub fn theme(&self) -> Option<&str> {
        self.theme
            .as_deref()
            .filter(|t| !t.eq_ignore_ascii_case("yolop"))
    }

    pub fn chatgpt_client_id(&self) -> Option<&str> {
        self.chatgpt_client_id.as_deref()
    }

    pub fn speed(&self) -> Option<&str> {
        self.speed.as_deref()
    }

    pub fn chatgpt_sign_in(&self) -> Option<&str> {
        self.chatgpt_sign_in.as_deref()
    }

    pub fn chatgpt_registration(&self) -> Option<&ChatGptRegistration> {
        self.chatgpt_registration.as_ref()
    }

    pub fn capability_overrides_for(&self, id: &str) -> Vec<(usize, &CapabilityOverride)> {
        self.capabilities
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.capability_ref == id)
            .collect()
    }
}

fn parse_mcp_settings(table: &Table) -> McpSettings {
    table
        .get("mcp")
        .and_then(|value| value.clone().try_into::<McpSettings>().ok())
        .unwrap_or_default()
}

fn mcp_settings_to_table(settings: &McpSettings) -> Table {
    toml::Value::try_from(settings)
        .ok()
        .and_then(|value| value.as_table().cloned())
        .unwrap_or_default()
}
fn parse_codex_auth(table: &Table) -> Option<CodexAuth> {
    let access_token = table
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())?
        .to_string();
    Some(CodexAuth {
        access_token,
        refresh_token: table
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        expires_at: table.get("expires_at").and_then(Value::as_integer),
        account_id: table
            .get("account_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        email: table
            .get("email")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        client_id: table
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        open_source: (table.get("flow").and_then(Value::as_str) == Some(OPEN_SOURCE_FLOW)).then(
            || {
                let text = |key: &str| {
                    table
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                };
                OpenSourceGrant {
                    id_token: text("id_token"),
                    scopes: text("scope")
                        .map(|scope| scope.split_whitespace().map(str::to_string).collect())
                        .unwrap_or_default(),
                    subject: text("subject"),
                }
            },
        ),
    })
}

/// `flow` value marking a `[codex_auth]` record from the open-source route.
const OPEN_SOURCE_FLOW: &str = "open-source";

fn parse_chatgpt_registration(table: &Table) -> Option<ChatGptRegistration> {
    let text = |key: &str| {
        table
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    Some(ChatGptRegistration {
        client_id: text("client_id")?,
        subject: text("subject")?,
        email: text("email"),
    })
}

fn chatgpt_registration_to_table(registration: &ChatGptRegistration) -> Table {
    let mut table = Table::new();
    table.insert(
        "client_id".to_string(),
        Value::String(registration.client_id.clone()),
    );
    table.insert(
        "subject".to_string(),
        Value::String(registration.subject.clone()),
    );
    if let Some(email) = &registration.email {
        table.insert("email".to_string(), Value::String(email.clone()));
    }
    table
}

fn codex_auth_to_table(auth: &CodexAuth) -> Table {
    let mut table = Table::new();
    table.insert(
        "access_token".to_string(),
        Value::String(auth.access_token.clone()),
    );
    if let Some(refresh_token) = &auth.refresh_token {
        table.insert(
            "refresh_token".to_string(),
            Value::String(refresh_token.clone()),
        );
    }
    if let Some(expires_at) = auth.expires_at {
        table.insert("expires_at".to_string(), Value::Integer(expires_at));
    }
    if let Some(account_id) = &auth.account_id {
        table.insert("account_id".to_string(), Value::String(account_id.clone()));
    }
    if let Some(email) = &auth.email {
        table.insert("email".to_string(), Value::String(email.clone()));
    }
    if let Some(client_id) = &auth.client_id {
        table.insert("client_id".to_string(), Value::String(client_id.clone()));
    }
    if let Some(grant) = &auth.open_source {
        table.insert(
            "flow".to_string(),
            Value::String(OPEN_SOURCE_FLOW.to_string()),
        );
        if let Some(id_token) = &grant.id_token {
            table.insert("id_token".to_string(), Value::String(id_token.clone()));
        }
        if !grant.scopes.is_empty() {
            table.insert("scope".to_string(), Value::String(grant.scopes.join(" ")));
        }
        if let Some(subject) = &grant.subject {
            table.insert("subject".to_string(), Value::String(subject.clone()));
        }
    }
    table
}

pub fn default_settings_path() -> Option<PathBuf> {
    paths::config_dir().map(|p| p.join("settings.toml"))
}

pub fn load_from(path: &Path) -> Settings {
    try_load_from(path).unwrap_or_default()
}

fn try_load_from(path: &Path) -> Result<Settings> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Settings::default());
        }
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let table: Table =
        toml::from_str(&text).with_context(|| format!("parse settings {}", path.display()))?;
    Ok(Settings::from_table(&table))
}

/// Write the settings file atomically: stage into a sibling temp file,
/// `fsync`, then `rename` over the target. POSIX `rename` is atomic, so
/// concurrent readers and crashes see either the old contents or the
/// fully written new contents — never a truncated TOML. The temp file is
/// created with mode 0o600 on Unix, so the resulting file is owner-only
/// regardless of any prior file's permissions.
fn save_to(path: &Path, settings: &Settings) -> Result<()> {
    save_table_to(path, &settings.to_table())
}

fn save_profile_to(path: &Path, overlay: &profile::SettingsOverlay) -> Result<()> {
    save_table_to(path, &overlay.to_table())
}

pub(crate) fn save_table_to(path: &Path, table: &Table) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&parent)
        .with_context(|| format!("create settings dir {}", parent.display()))?;
    let toml_text = toml::to_string(table).context("serialize settings")?;

    let file_name = path
        .file_name()
        .with_context(|| format!("settings path has no file name: {}", path.display()))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(file_name);
    tmp_name.push(format!(".tmp.{}", std::process::id()));
    let tmp_path = parent.join(tmp_name);

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let write_result = (|| -> Result<()> {
        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("open temp settings {}", tmp_path.display()))?;
        file.write_all(toml_text.as_bytes())
            .with_context(|| format!("write temp settings {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("sync temp settings {}", tmp_path.display()))?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    std::fs::rename(&tmp_path, path)
        .with_context(|| format!("rename {} -> {}", tmp_path.display(), path.display()))?;
    Ok(())
}

/// Thread-safe handle shared across capabilities. Global settings and an
/// optional sparse profile stay separate in memory; snapshots merge them for
/// reads, while mutations flush only their owning layer via atomic rename.
pub struct SettingsStore {
    path: PathBuf,
    inner: Mutex<SettingsState>,
}

/// mtime plus length of a settings file the last time this store read it.
/// Every public read and every read-modify-write goes through the store lock,
/// which refreshes on fingerprint mismatch, so hand edits, another yolop
/// process, or the codex CLI show up on next access instead of at restart.
/// A rewrite that keeps both mtime and length identical can slip past; that
/// is the documented staleness bound, and the codex token path re-reads
/// explicitly on every call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    mtime: SystemTime,
    len: u64,
}

fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let metadata = std::fs::metadata(path).ok()?;
    let mtime = metadata.modified().ok()?;
    Some(FileFingerprint {
        mtime,
        len: metadata.len(),
    })
}

/// Read a settings file and the fingerprint that describes what was read.
/// The fingerprint is taken first: an editor or `fs::write` truncates before
/// writing, so a read can see a partial file. Fingerprinting after the read
/// would pair that partial content with the finished file's fingerprint and
/// the store would never reload it. Taken first, a write that lands during
/// the read leaves a stale fingerprint, which only costs one extra reload.
fn load_fingerprinted<T>(
    path: &Path,
    load: impl FnOnce(&Path) -> Result<T>,
) -> Result<(T, Option<FileFingerprint>)> {
    let fingerprint = file_fingerprint(path);
    Ok((load(path)?, fingerprint))
}

struct SettingsState {
    base: Settings,
    base_fingerprint: Option<FileFingerprint>,
    profile: Option<profile::ActiveProfile>,
    profile_fingerprint: Option<FileFingerprint>,
}

impl SettingsState {
    fn effective(&self) -> Settings {
        let mut settings = self.base.clone();
        if let Some(profile) = &self.profile {
            profile.overlay.apply_to(&mut settings);
        }
        settings
    }
}

impl SettingsStore {
    pub fn open(path: PathBuf) -> Self {
        let base_fingerprint = file_fingerprint(&path);
        let settings = load_from(&path);
        Self {
            path,
            inner: Mutex::new(SettingsState {
                base: settings,
                base_fingerprint,
                profile: None,
                profile_fingerprint: None,
            }),
        }
    }

    pub fn open_with_profile(path: PathBuf, profile_name: &str) -> Result<Self> {
        let base_fingerprint = file_fingerprint(&path);
        let settings = load_from(&path);
        let (active_profile, profile_fingerprint) = load_fingerprinted(
            &profile::ActiveProfile::path_for(&path, profile_name)?.1,
            |_| profile::ActiveProfile::load(&path, profile_name),
        )?;
        Ok(Self {
            path,
            inner: Mutex::new(SettingsState {
                base: settings,
                base_fingerprint,
                profile: Some(active_profile),
                profile_fingerprint,
            }),
        })
    }

    pub fn snapshot(&self) -> Settings {
        self.lock_fresh().effective()
    }

    /// Re-read whichever settings files changed on disk since we last looked.
    /// Must be called with the lock held, before every read and every
    /// read-modify-write, so writers never clobber an external change they
    /// did not see.
    fn refresh_locked(&self, state: &mut SettingsState) -> Result<()> {
        self.refresh_locked_with(state, try_load_from)
    }

    /// `refresh_locked` with the base-file reader injectable, so tests can
    /// land a concurrent write between the read and the bookkeeping.
    fn refresh_locked_with(
        &self,
        state: &mut SettingsState,
        load_base: impl FnOnce(&Path) -> Result<Settings>,
    ) -> Result<()> {
        if file_fingerprint(&self.path) != state.base_fingerprint {
            let (base, fingerprint) = load_fingerprinted(&self.path, load_base)?;
            state.base = base;
            state.base_fingerprint = fingerprint;
        }
        let Some(active) = state.profile.as_mut() else {
            state.profile_fingerprint = None;
            return Ok(());
        };
        // Clone out of the guard so the reload below cannot race the lock.
        let overlay_path = active.path.clone();
        let profile_name = active.name.clone();
        if file_fingerprint(&overlay_path) == state.profile_fingerprint {
            return Ok(());
        }
        match load_fingerprinted(&overlay_path, |_| {
            profile::ActiveProfile::load(&self.path, profile_name.as_str())
        }) {
            Ok((reloaded, new_fingerprint)) => {
                *active = reloaded;
                state.profile_fingerprint = new_fingerprint;
            }
            Err(_) => {
                // Keep the last good overlay when the file is unparseable;
                // record the fingerprint so we retry only after it changes
                // again. A deleted profile file freezes the overlay until
                // restart, it never silently falls back to base settings.
                state.profile_fingerprint = file_fingerprint(&overlay_path);
            }
        }
        Ok(())
    }

    /// Lock the state and refresh it from disk for a read. A failed refresh
    /// leaves the last known-good state available.
    fn lock_fresh(&self) -> MutexGuard<'_, SettingsState> {
        let mut guard = self.inner.lock().expect("settings lock poisoned");
        let _ = self.refresh_locked(&mut guard);
        guard
    }

    /// Mutations must not write from stale state when an external edit cannot
    /// be loaded. Keep the last good state for reads, but surface the reload
    /// failure to the caller before it can become a destructive rewrite.
    fn lock_fresh_for_update(&self) -> Result<oauth_store::UpdateGuard<'_>> {
        let file = oauth_store::write_lock(&self.path)?;
        let mut guard = self.inner.lock().expect("settings lock poisoned");
        self.refresh_locked(&mut guard)?;
        Ok(oauth_store::UpdateGuard {
            state: guard,
            _file: file,
        })
    }

    /// Persist the base layer and record the new fingerprint so our own
    /// write does not look like an external change on next access.
    fn save_base_locked(&self, state: &mut SettingsState) -> Result<()> {
        save_to(&self.path, &state.base)?;
        state.base_fingerprint = file_fingerprint(&self.path);
        Ok(())
    }

    /// Persist the profile overlay the same way. The overlay is cloned out
    /// of the state so the atomic write cannot race the lock.
    fn save_overlay_locked(&self, state: &mut SettingsState) -> Result<()> {
        let Some(active) = state.profile.as_ref() else {
            anyhow::bail!("no active profile selected");
        };
        let overlay_path = active.path.clone();
        let overlay = active.overlay.clone();
        save_profile_to(&overlay_path, &overlay)?;
        state.profile_fingerprint = file_fingerprint(&overlay_path);
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn active_profile_name(&self) -> Option<String> {
        self.lock_fresh()
            .profile
            .as_ref()
            .map(|profile| profile.name.as_str().to_string())
    }

    pub fn active_profile_path(&self) -> Option<PathBuf> {
        self.lock_fresh()
            .profile
            .as_ref()
            .map(|profile| profile.path.clone())
    }

    pub fn active_config_path(&self) -> PathBuf {
        self.active_profile_path()
            .unwrap_or_else(|| self.path.clone())
    }

    pub fn source_for(&self, target: &schema::KeyTarget) -> String {
        let guard = self.lock_fresh();
        let Some(active) = &guard.profile else {
            return "global".to_string();
        };
        let overlay = &active.overlay;
        let overridden = match target {
            schema::KeyTarget::DefaultProvider => overlay.default_provider.is_some(),
            schema::KeyTarget::ApprovalMode => overlay.approval_mode.is_some(),
            schema::KeyTarget::ApprovalPolicy => overlay.approval_policy.is_some(),
            schema::KeyTarget::ContinuationMaxTurns => overlay.continuation_max_turns.is_some(),
            schema::KeyTarget::ContinuationMaxTokens => overlay.continuation_max_tokens.is_some(),
            schema::KeyTarget::ContinuationMaxSeconds => overlay.continuation_max_seconds.is_some(),
            schema::KeyTarget::Worktrees => overlay.worktrees.is_some(),
            schema::KeyTarget::Sandbox => overlay.sandbox.is_some(),
            schema::KeyTarget::Model(provider) => overlay.default_models.contains_key(provider),
            schema::KeyTarget::Models => !overlay.models.is_empty(),
            schema::KeyTarget::BaseUrl(provider) => overlay.base_urls.contains_key(provider),
            schema::KeyTarget::Capabilities => !overlay.capabilities.is_empty(),
            schema::KeyTarget::Mcp => !overlay.mcp.servers.is_empty(),
            _ => false,
        };
        if overridden {
            format!("profile:{}", active.name.as_str())
        } else {
            "global".to_string()
        }
    }

    pub fn profile_warnings(&self) -> Vec<String> {
        self.lock_fresh()
            .profile
            .as_ref()
            .map(|profile| profile.warnings.clone())
            .unwrap_or_default()
    }

    fn update_profileable(
        &self,
        update_base: impl FnOnce(&mut Settings),
        update_profile: impl FnOnce(&mut profile::SettingsOverlay),
    ) -> Result<()> {
        let mut guard = self.lock_fresh_for_update()?;
        if let Some(active) = &mut guard.profile {
            update_profile(&mut active.overlay);
            self.save_overlay_locked(&mut guard)
        } else {
            update_base(&mut guard.base);
            self.save_base_locked(&mut guard)
        }
    }

    pub fn set_default_provider(&self, provider: Option<String>) -> Result<()> {
        let base_provider = provider.clone();
        self.update_profileable(
            |settings| settings.default_provider = base_provider,
            |profile| profile.default_provider = provider.map(Some),
        )
    }

    /// Set the configured provider and its default model in one persistent write.
    pub fn set_configured_model(&self, provider: String, model: String) -> Result<()> {
        let base_provider = provider.clone();
        let base_model = model.clone();
        self.update_profileable(
            |settings| {
                settings.default_provider = Some(base_provider.clone());
                settings.default_models.insert(base_provider, base_model);
            },
            |profile| {
                profile.default_provider = Some(Some(provider.clone()));
                profile.default_models.insert(provider, Some(model));
            },
        )
    }

    /// Clear the configured provider and its provider-specific default model.
    pub fn clear_configured_model(&self) -> Result<bool> {
        let mut guard = self.lock_fresh_for_update()?;
        let base_provider = guard.base.default_provider.clone();
        if let Some(active) = &mut guard.profile {
            let provider = active
                .overlay
                .default_provider
                .as_ref()
                .and_then(Clone::clone)
                .or(base_provider);
            let existed = provider.is_some();
            active.overlay.default_provider = Some(None);
            if let Some(provider) = provider {
                active.overlay.default_models.insert(provider, None);
            }
            self.save_overlay_locked(&mut guard)?;
            Ok(existed)
        } else {
            let provider = guard.base.default_provider.take();
            let existed = provider.is_some();
            if let Some(provider) = provider {
                guard.base.default_models.remove(&provider);
            }
            self.save_base_locked(&mut guard)?;
            Ok(existed)
        }
    }

    pub fn set_attribution(&self, enabled: bool) -> Result<()> {
        let mut guard = self.lock_fresh_for_update()?;
        guard.base.attribution = enabled;
        self.save_base_locked(&mut guard)
    }

    pub fn set_theme(&self, theme: Option<String>) -> Result<()> {
        let mut guard = self.lock_fresh_for_update()?;
        guard.base.theme = theme;
        self.save_base_locked(&mut guard)
    }

    pub fn set_chatgpt_client_id(&self, client_id: Option<String>) -> Result<()> {
        let mut guard = self.lock_fresh_for_update()?;
        guard.base.chatgpt_client_id = client_id;
        self.save_base_locked(&mut guard)
    }

    pub fn set_chatgpt_sign_in(&self, sign_in: Option<String>) -> Result<()> {
        let mut guard = self.lock_fresh_for_update()?;
        guard.base.chatgpt_sign_in = sign_in;
        self.save_base_locked(&mut guard)
    }

    /// This host's `ext_agent_host_id`, generated by `generate` and persisted
    /// the first time it is asked for. Later calls return the saved value.
    pub fn ensure_chatgpt_host_id(&self, generate: impl FnOnce() -> String) -> Result<String> {
        let mut guard = self.lock_fresh_for_update()?;
        if let Some(host_id) = guard.base.chatgpt_host_id.clone() {
            return Ok(host_id);
        }
        let host_id = generate();
        guard.base.chatgpt_host_id = Some(host_id.clone());
        self.save_base_locked(&mut guard)?;
        Ok(host_id)
    }

    #[cfg(test)]
    pub fn set_chatgpt_registration(
        &self,
        registration: Option<ChatGptRegistration>,
    ) -> Result<()> {
        let mut guard = self.lock_fresh_for_update()?;
        guard.base.chatgpt_registration = registration;
        self.save_base_locked(&mut guard)
    }

    pub fn set_speed(&self, speed: Option<String>) -> Result<()> {
        let mut guard = self.lock_fresh_for_update()?;
        guard.base.speed = speed;
        self.save_base_locked(&mut guard)
    }

    pub fn set_proactive_wake(&self, enabled: bool) -> Result<()> {
        let mut guard = self.lock_fresh_for_update()?;
        guard.base.proactive_wake = enabled;
        self.save_base_locked(&mut guard)
    }

    pub fn set_continuation_max_turns(&self, value: Option<u64>) -> Result<()> {
        if value.is_some_and(|value| value == 0 || value > i64::MAX as u64) {
            anyhow::bail!(
                "continuation_max_turns expects a positive integer up to {}",
                i64::MAX
            );
        }
        self.update_profileable(
            |settings| {
                settings.continuation_max_turns =
                    value.unwrap_or(Settings::default().continuation_max_turns)
            },
            |profile| profile.continuation_max_turns = value,
        )
    }

    pub fn set_continuation_max_tokens(&self, value: Option<u64>) -> Result<()> {
        if value.is_some_and(|value| value == 0 || value > i64::MAX as u64) {
            anyhow::bail!(
                "continuation_max_tokens expects a positive integer up to {}",
                i64::MAX
            );
        }
        self.update_profileable(
            |settings| {
                settings.continuation_max_tokens =
                    value.unwrap_or(Settings::default().continuation_max_tokens)
            },
            |profile| profile.continuation_max_tokens = value,
        )
    }

    pub fn set_continuation_max_seconds(&self, value: Option<u64>) -> Result<()> {
        if value.is_some_and(|value| value == 0 || value > i64::MAX as u64) {
            anyhow::bail!(
                "continuation_max_seconds expects a positive integer up to {}",
                i64::MAX
            );
        }
        self.update_profileable(
            |settings| {
                settings.continuation_max_seconds =
                    value.unwrap_or(Settings::default().continuation_max_seconds)
            },
            |profile| profile.continuation_max_seconds = value,
        )
    }

    pub fn set_acp_setup_page(&self, enabled: bool) -> Result<()> {
        let mut guard = self.lock_fresh_for_update()?;
        guard.base.acp_setup_page = enabled;
        self.save_base_locked(&mut guard)
    }

    pub fn set_approval_mode(&self, mode: ApprovalMode) -> Result<()> {
        self.update_profileable(
            |settings| settings.approval_mode = mode,
            |profile| profile.approval_mode = Some(mode),
        )
    }

    pub fn clear_approval_mode(&self) -> Result<()> {
        self.update_profileable(
            |settings| settings.approval_mode = ApprovalMode::Normal,
            |profile| profile.approval_mode = None,
        )
    }

    pub fn set_approval_policy(&self, policy: ApprovalPolicy) -> Result<()> {
        self.update_profileable(
            |settings| settings.approval_policy = policy,
            |profile| profile.approval_policy = Some(policy),
        )
    }

    pub fn clear_approval_policy(&self) -> Result<()> {
        self.update_profileable(
            |settings| settings.approval_policy = ApprovalPolicy::OnRequest,
            |profile| profile.approval_policy = None,
        )
    }

    pub fn set_worktrees_mode(&self, mode: WorktreesMode) -> Result<()> {
        self.update_profileable(
            |settings| settings.worktrees = mode,
            |profile| profile.worktrees = Some(mode),
        )
    }

    pub fn clear_worktrees_mode(&self) -> Result<()> {
        self.update_profileable(
            |settings| settings.worktrees = WorktreesMode::Auto,
            |profile| profile.worktrees = None,
        )
    }

    pub fn set_sandbox_mode(&self, mode: SandboxMode) -> Result<()> {
        self.update_profileable(
            |settings| settings.sandbox = mode,
            |profile| profile.sandbox = Some(mode),
        )
    }

    pub fn clear_sandbox_mode(&self) -> Result<()> {
        self.update_profileable(
            |settings| settings.sandbox = SandboxMode::DangerFullAccess,
            |profile| profile.sandbox = None,
        )
    }

    pub fn set_token(&self, provider: String, token: String) -> Result<()> {
        let mut guard = self.lock_fresh_for_update()?;
        guard.base.tokens.insert(provider, token);
        self.save_base_locked(&mut guard)
    }

    /// Returns whether a token was actually present before removal.
    pub fn clear_token(&self, provider: &str) -> Result<bool> {
        let mut guard = self.lock_fresh_for_update()?;
        let existed = guard.base.tokens.remove(provider).is_some();
        self.save_base_locked(&mut guard)?;
        Ok(existed)
    }

    pub fn set_model(&self, provider: String, spec: String) -> Result<()> {
        let base_provider = provider.clone();
        let base_spec = spec.clone();
        self.update_profileable(
            |settings| {
                settings.default_models.insert(base_provider, base_spec);
            },
            |profile| {
                profile.default_models.insert(provider, Some(spec));
            },
        )
    }

    /// Returns whether a per-provider model was actually present before removal.
    pub fn clear_model(&self, provider: &str) -> Result<bool> {
        let mut guard = self.lock_fresh_for_update()?;
        let existed = if let Some(active) = &mut guard.profile {
            let existed = active.overlay.default_models.remove(provider).is_some();
            self.save_overlay_locked(&mut guard)?;
            existed
        } else {
            let existed = guard.base.default_models.remove(provider).is_some();
            self.save_base_locked(&mut guard)?;
            existed
        };
        Ok(existed)
    }

    /// Replace the model list. Every `yolop config models` edit reads the resolved
    /// list, changes it, and writes the whole thing back, so ordering is
    /// explicit and there is one write path. Under an active profile this
    /// writes the profile's own `[[models]]`, which replaces the global menu.
    pub fn set_models(&self, models: Vec<ModelEntry>) -> Result<()> {
        let base_models = models.clone();
        self.update_profileable(
            |settings| settings.models = base_models,
            |profile| profile.models = models,
        )
    }

    pub fn set_base_url(&self, provider: String, url: String) -> Result<()> {
        let base_provider = provider.clone();
        let base_url = url.clone();
        self.update_profileable(
            |settings| {
                settings.base_urls.insert(base_provider, base_url);
            },
            |profile| {
                profile.base_urls.insert(provider, Some(url));
            },
        )
    }

    /// Returns whether a base URL was actually present before removal.
    pub fn clear_base_url(&self, provider: &str) -> Result<bool> {
        let mut guard = self.lock_fresh_for_update()?;
        let existed = if let Some(active) = &mut guard.profile {
            let existed = active.overlay.base_urls.remove(provider).is_some();
            self.save_overlay_locked(&mut guard)?;
            existed
        } else {
            let existed = guard.base.base_urls.remove(provider).is_some();
            self.save_base_locked(&mut guard)?;
            existed
        };
        Ok(existed)
    }

    pub fn set_codex_auth(&self, auth: CodexAuth) -> Result<()> {
        let _lease = oauth_store::rotation_lock(&self.path)?;
        self.set_codex_auth_under_lease(auth)
    }
    pub(crate) fn set_codex_auth_under_lease(&self, auth: CodexAuth) -> Result<()> {
        let mut guard = self.lock_fresh_for_update()?;
        if let Some(grant) = &auth.open_source {
            anyhow::ensure!(
                guard
                    .base
                    .chatgpt_registration
                    .as_ref()
                    .is_some_and(|registration| auth.client_id.as_deref()
                        == Some(registration.client_id.as_str())
                        && grant.subject.as_deref() == Some(registration.subject.as_str())),
                "ChatGPT login no longer matches the saved registration. Try again."
            );
        }
        guard.base.codex_auth = Some(auth);
        self.save_base_locked(&mut guard)
    }

    /// Avoid overwriting a login or logout made while a network refresh was in flight.
    pub fn compare_and_set_codex_auth(
        &self,
        previous: &CodexAuth,
        auth: CodexAuth,
    ) -> Result<bool> {
        let mut guard = self.lock_fresh_for_update()?;
        if try_load_from(&self.path)?.codex_auth.as_ref() != Some(previous) {
            return Ok(false);
        }
        guard.base.codex_auth = Some(auth);
        self.save_base_locked(&mut guard)?;
        Ok(true)
    }

    /// Re-read `[codex_auth]` from disk and adopt it into the in-memory cache.
    ///
    /// Used by the Codex driver before/after refresh so a concurrent yolop
    /// process that already rotated the refresh token is not overwritten by
    /// stale in-memory credentials (OpenAI returns `refresh_token_reused`).
    /// Re-read only the codex token from disk, adopting rotations made by the
    /// codex CLI or another yolop process. Unlike the mtime-based refresh,
    /// this reads the file on every call so a rotation can never hide inside
    /// the filesystem timestamp granularity.
    pub fn refresh_codex_auth_from_disk_checked(&self) -> Result<Option<CodexAuth>> {
        let mut guard = self.inner.lock().expect("settings lock poisoned");
        let settings = try_load_from(&self.path)?;
        let from_disk = settings.codex_auth;
        guard.base_fingerprint = file_fingerprint(&self.path);
        guard.base.codex_auth = from_disk.clone();
        Ok(from_disk)
    }

    /// Returns whether a Codex login was actually present before removal.
    pub fn clear_codex_auth(&self) -> Result<bool> {
        let _lease = oauth_store::rotation_lock(&self.path)?;
        self.clear_codex_auth_under_lease()
    }
    pub(crate) fn clear_codex_auth_under_lease(&self) -> Result<bool> {
        let mut guard = self.lock_fresh_for_update()?;
        let existed = guard.base.codex_auth.take().is_some();
        self.save_base_locked(&mut guard)?;
        Ok(existed)
    }

    pub fn replace_mcp(&self, mcp: McpSettings) -> Result<()> {
        let mut guard = self.lock_fresh_for_update()?;
        guard.base.mcp = mcp;
        self.save_base_locked(&mut guard)
    }

    /// Append a harness capability override to the ordered list of the active
    /// layer: the profile when one is selected, global settings otherwise.
    /// Returns the entry's index within that layer.
    pub fn append_capability_override(&self, entry: CapabilityOverride) -> Result<usize> {
        let mut guard = self.lock_fresh_for_update()?;
        if let Some(active) = &mut guard.profile {
            active.overlay.capabilities.push(entry);
            let index = active.overlay.capabilities.len() - 1;
            self.save_overlay_locked(&mut guard)?;
            return Ok(index);
        }
        guard.base.capabilities.push(entry);
        let index = guard.base.capabilities.len() - 1;
        self.save_base_locked(&mut guard)?;
        Ok(index)
    }

    /// Drop every `[[capabilities]]` override stored in the active layer. With
    /// a profile selected this clears the profile's list and reveals the global
    /// one; it never edits global settings behind the profile's back.
    pub fn clear_capability_overrides(&self) -> Result<()> {
        let mut guard = self.lock_fresh_for_update()?;
        if let Some(active) = &mut guard.profile {
            active.overlay.capabilities.clear();
            return self.save_overlay_locked(&mut guard);
        }
        guard.base.capabilities.clear();
        self.save_base_locked(&mut guard)
    }

    /// Enable or disable a capability by `ref`, idempotently. Enabling
    /// appends a plain `[[capabilities]] ref = "<id>"` unless one is already
    /// present; disabling drops every override with that `ref` (both the
    /// enabling entry and any config/remove entries). Returns whether the
    /// stored set changed. This is the write side of `/extensions
    /// enable|disable` — a targeted alternative to hand-editing the ordered
    /// override list.
    pub fn set_capability_enabled(&self, capability_ref: &str, enabled: bool) -> Result<bool> {
        let mut guard = self.lock_fresh_for_update()?;
        if guard.profile.is_some() {
            return self.set_capability_enabled_in_profile(&mut guard, capability_ref, enabled);
        }
        let already: Vec<usize> = guard
            .base
            .capabilities
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.capability_ref == capability_ref)
            .map(|(index, _)| index)
            .collect();
        let changed = if enabled {
            if already
                .iter()
                .any(|&i| !guard.base.capabilities[i].is_remove())
            {
                false
            } else {
                guard
                    .base
                    .capabilities
                    .push(CapabilityOverride::enable(capability_ref));
                true
            }
        } else if already.is_empty() {
            false
        } else {
            guard
                .base
                .capabilities
                .retain(|entry| entry.capability_ref != capability_ref);
            true
        };
        if changed {
            self.save_base_locked(&mut guard)?;
        }
        Ok(changed)
    }

    /// Set one key in a capability's inline config (creating an enabling
    /// override if none exists yet). Used by extension setup to persist a
    /// non-secret answer. Secrets never come here — they live in the credential
    /// store.
    pub fn set_capability_config(
        &self,
        capability_ref: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<()> {
        let mut guard = self.lock_fresh_for_update()?;
        if let Some(active) = &mut guard.profile {
            let overrides = &mut active.overlay.capabilities;
            let index = overrides
                .iter()
                .rposition(|entry| entry.capability_ref == capability_ref && !entry.is_remove());
            let entry = match index {
                Some(i) => &mut overrides[i],
                None => {
                    overrides.push(CapabilityOverride::enable(capability_ref));
                    overrides.last_mut().expect("just pushed")
                }
            };
            set_config_key(entry, key, value);
            return self.save_overlay_locked(&mut guard);
        }
        // The active (last non-remove) override for this ref, or a fresh one.
        let index = guard
            .base
            .capabilities
            .iter()
            .rposition(|entry| entry.capability_ref == capability_ref && !entry.is_remove());
        let entry = match index {
            Some(i) => &mut guard.base.capabilities[i],
            None => {
                guard
                    .base
                    .capabilities
                    .push(CapabilityOverride::enable(capability_ref));
                guard.base.capabilities.last_mut().expect("just pushed")
            }
        };
        set_config_key(entry, key, value);
        self.save_base_locked(&mut guard)
    }

    /// Profile-layer counterpart of [`Self::set_capability_enabled`]. Enabling
    /// adds an entry to the profile; disabling drops the profile's entries and,
    /// unless the capability was enabled by this profile alone, records an
    /// explicit `enabled = false` so the global entry (or the harness default)
    /// is masked for this profile only.
    fn set_capability_enabled_in_profile(
        &self,
        guard: &mut SettingsState,
        capability_ref: &str,
        enabled: bool,
    ) -> Result<bool> {
        let global_enables = guard
            .base
            .capabilities
            .iter()
            .any(|entry| entry.capability_ref == capability_ref && !entry.is_remove());
        let active = guard.profile.as_mut().expect("profile layer");
        let global_enables =
            global_enables && active.overlay.capabilities_mode != profile::ListMode::Replace;
        let overrides = &mut active.overlay.capabilities;
        let profile_enables = overrides
            .iter()
            .any(|entry| entry.capability_ref == capability_ref && !entry.is_remove());
        let profile_removes = overrides
            .iter()
            .any(|entry| entry.capability_ref == capability_ref && entry.is_remove());
        let changed = if enabled {
            if profile_enables && !profile_removes {
                false
            } else {
                overrides.retain(|entry| entry.capability_ref != capability_ref);
                overrides.push(CapabilityOverride::enable(capability_ref));
                true
            }
        } else {
            let had_entries = profile_enables || profile_removes;
            overrides.retain(|entry| entry.capability_ref != capability_ref);
            // Dropping a profile-local enable is enough only when nothing
            // outside the profile turns the capability on.
            let mask_needed = global_enables || !profile_enables;
            if mask_needed && !profile_removes {
                overrides.push(CapabilityOverride::remove(capability_ref));
                true
            } else {
                had_entries
            }
        };
        if changed {
            self.save_overlay_locked(guard)?;
        }
        Ok(changed)
    }
}

fn set_config_key(entry: &mut CapabilityOverride, key: &str, value: serde_json::Value) {
    if !entry.config.is_object() {
        entry.config = serde_json::Value::Object(serde_json::Map::new());
    }
    if let serde_json::Value::Object(map) = &mut entry.config {
        map.insert(key.to_string(), value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use everruns_core::McpServerAuthMode;

    fn store_with_profile(dir: &Path, name: &str, body: &str) -> SettingsStore {
        let profiles = dir.join("profiles");
        std::fs::create_dir_all(&profiles).expect("profiles dir");
        std::fs::write(profiles.join(format!("{name}.toml")), body).expect("profile");
        SettingsStore::open_with_profile(dir.join("settings.toml"), name).expect("open")
    }

    #[test]
    fn continuation_limits_round_trip_and_clear_profile_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.toml");
        let global = SettingsStore::open(path.clone());
        assert_eq!(global.snapshot().continuation_max_turns, 5);
        global.set_continuation_max_turns(Some(8)).unwrap();
        global.set_continuation_max_tokens(Some(100_000)).unwrap();
        global.set_continuation_max_seconds(Some(1200)).unwrap();
        let reloaded = SettingsStore::open(path.clone()).snapshot();
        assert_eq!(reloaded.continuation_max_turns, 8);
        assert_eq!(reloaded.continuation_max_tokens, 100_000);
        assert_eq!(reloaded.continuation_max_seconds, 1200);
        let profile = store_with_profile(tmp.path(), "long", "");
        profile.set_continuation_max_turns(Some(10)).unwrap();
        profile.set_continuation_max_tokens(Some(200_000)).unwrap();
        profile.set_continuation_max_seconds(Some(2400)).unwrap();
        let reloaded = SettingsStore::open_with_profile(path.clone(), "long")
            .unwrap()
            .snapshot();
        assert_eq!(reloaded.continuation_max_turns, 10);
        assert_eq!(reloaded.continuation_max_tokens, 200_000);
        assert_eq!(reloaded.continuation_max_seconds, 2400);
        for key in [
            "continuation_max_turns",
            "continuation_max_tokens",
            "continuation_max_seconds",
        ] {
            assert_eq!(
                profile.source_for(&schema::parse_key(key).unwrap()),
                "profile:long"
            );
        }
        assert_eq!(
            SettingsStore::open(path).snapshot().continuation_max_turns,
            8
        );
        profile.set_continuation_max_turns(None).unwrap();
        profile.set_continuation_max_tokens(None).unwrap();
        profile.set_continuation_max_seconds(None).unwrap();
        assert_eq!(profile.snapshot().continuation_max_turns, 8);
        assert_eq!(profile.snapshot().continuation_max_tokens, 100_000);
        assert_eq!(profile.snapshot().continuation_max_seconds, 1200);
        assert_eq!(
            profile.source_for(&schema::KeyTarget::ContinuationMaxTurns),
            "global"
        );
        global.set_continuation_max_turns(None).unwrap();
        global.set_continuation_max_tokens(None).unwrap();
        global.set_continuation_max_seconds(None).unwrap();
        assert!(
            !global
                .snapshot()
                .to_table()
                .contains_key("continuation_max_turns")
        );
    }

    #[test]
    fn invalid_continuation_limits_default_globally_and_fail_profiles() {
        for key in [
            "continuation_max_turns",
            "continuation_max_tokens",
            "continuation_max_seconds",
        ] {
            for value in ["0", "-1", "1.5", "'5'", "true"] {
                let table: Table = toml::from_str(&format!("{key} = {value}")).unwrap();
                let settings = Settings::from_table(&table);
                assert_eq!(settings.continuation_max_turns, 5);
                assert_eq!(settings.continuation_max_tokens, 256_000);
                assert_eq!(settings.continuation_max_seconds, 600);
                assert!(profile::SettingsOverlay::from_table(&table, Path::new(".")).is_err());
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(tmp.path().join("settings.toml"));
        for value in [0, u64::MAX] {
            assert!(store.set_continuation_max_turns(Some(value)).is_err());
            assert!(store.set_continuation_max_tokens(Some(value)).is_err());
            assert!(store.set_continuation_max_seconds(Some(value)).is_err());
        }
    }

    #[test]
    fn capability_writes_land_in_the_active_profile() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path();
        // Global enables an extension; the profile turns it off for its runs.
        let global = SettingsStore::open(dir.join("settings.toml"));
        global
            .set_capability_enabled("ext:notes", true)
            .expect("enable globally");

        let store = store_with_profile(dir, "triage", "approval_policy = 'never'\n");
        assert!(
            store
                .set_capability_enabled("ext:notes", false)
                .expect("disable")
        );
        assert!(
            store
                .set_capability_enabled("ext:triage", true)
                .expect("enable")
        );
        let effective = store.snapshot();
        let masked = effective
            .capability_overrides_for("ext:notes")
            .into_iter()
            .map(|(_, entry)| entry.is_remove())
            .collect::<Vec<_>>();
        assert_eq!(masked, [false, true], "profile masks the global entry");
        assert!(
            effective
                .capability_overrides_for("ext:triage")
                .iter()
                .any(|(_, entry)| !entry.is_remove())
        );

        // Global settings are untouched; the profile file carries both edits.
        let global_only = SettingsStore::open(dir.join("settings.toml")).snapshot();
        assert_eq!(global_only.capabilities.len(), 1);
        assert!(!global_only.capabilities[0].is_remove());
        let written = std::fs::read_to_string(dir.join("profiles").join("triage.toml"))
            .expect("read profile");
        assert!(written.contains("ext:triage"), "{written}");
        assert!(written.contains("approval_policy"), "{written}");
    }

    #[test]
    fn profile_capability_config_never_touches_global_settings() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path();
        let store = store_with_profile(dir, "triage", "");
        store
            .set_capability_config("ext:triage", "queue", serde_json::json!("inbox"))
            .expect("write config");
        assert_eq!(
            store.snapshot().capabilities[0].config["queue"],
            serde_json::json!("inbox")
        );
        assert!(
            SettingsStore::open(dir.join("settings.toml"))
                .snapshot()
                .capabilities
                .is_empty()
        );
    }

    #[test]
    fn set_capability_config_creates_override_and_persists() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        // No override yet → creates an enabling one carrying the config.
        store
            .set_capability_config("ext:obs", "mode", serde_json::json!("slow"))
            .expect("write");
        store
            .set_capability_config("ext:obs", "label", serde_json::json!("x"))
            .expect("write");
        let reloaded = SettingsStore::open(path);
        let config = reloaded
            .snapshot()
            .capability_overrides_for("ext:obs")
            .iter()
            .rev()
            .find(|(_, e)| !e.is_remove())
            .map(|(_, e)| e.config.clone())
            .expect("override");
        assert_eq!(config["mode"], "slow");
        assert_eq!(config["label"], "x");
    }

    #[test]
    fn default_provider_roundtrip_via_disk() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("nested").join("settings.toml");
        let store = SettingsStore::open(path.clone());
        assert!(store.snapshot().default_provider.is_none());
        store
            .set_default_provider(Some("anthropic".to_string()))
            .expect("save");

        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(
            on_disk.contains("default_provider = \"anthropic\""),
            "expected TOML key/value, got: {on_disk}"
        );

        let reloaded = SettingsStore::open(path);
        assert_eq!(
            reloaded.snapshot().default_provider.as_deref(),
            Some("anthropic")
        );
    }

    #[test]
    fn active_profile_writes_only_profileable_values_to_profile() {
        let tmp = tempfile::tempdir().expect("tmp");
        let settings_path = tmp.path().join("settings.toml");
        let profile_dir = tmp.path().join("profiles");
        std::fs::create_dir_all(&profile_dir).unwrap();
        let profile_path = profile_dir.join("review.toml");
        std::fs::write(
            &settings_path,
            "default_provider = 'anthropic'\napproval_policy = 'untrusted'\n[tokens]\nopenai = 'global-secret'\n",
        )
        .unwrap();
        std::fs::write(
            &profile_path,
            "default_provider = 'openai'\napproval_policy = 'never'\nfuture_setting = 'preserved'\n",
        )
        .unwrap();

        let store = SettingsStore::open_with_profile(settings_path.clone(), "review").unwrap();
        assert_eq!(store.snapshot().default_provider.as_deref(), Some("openai"));
        assert_eq!(store.snapshot().approval_policy(), ApprovalPolicy::Never);
        assert_eq!(
            store.source_for(&schema::KeyTarget::DefaultProvider),
            "profile:review"
        );

        store
            .set_model("openai".to_string(), "gpt-5.6 high".to_string())
            .unwrap();
        store.clear_approval_policy().unwrap();
        assert_eq!(
            store.snapshot().approval_policy(),
            ApprovalPolicy::Untrusted
        );

        let profile = std::fs::read_to_string(&profile_path).unwrap();
        assert!(profile.contains("openai = \"gpt-5.6 high\""));
        assert!(!profile.contains("global-secret"));
        assert!(!profile.contains("tokens"));
        assert!(!profile.contains("approval_policy"));
        assert!(profile.contains("future_setting = \"preserved\""));
        assert_eq!(
            store.source_for(&schema::KeyTarget::ApprovalPolicy),
            "global"
        );
        let base = std::fs::read_to_string(settings_path).unwrap();
        assert!(base.contains("global-secret"));
        assert!(!base.contains("gpt-5.6 high"));
    }

    #[test]
    fn theme_roundtrip_via_disk() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        assert_eq!(store.snapshot().theme(), None);

        store
            .set_theme(Some("gruvbox-dark".to_string()))
            .expect("save");
        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(
            on_disk.contains("theme = \"gruvbox-dark\""),
            "expected TOML key/value, got: {on_disk}"
        );
        assert_eq!(
            SettingsStore::open(path.clone()).snapshot().theme(),
            Some("gruvbox-dark")
        );

        // `yolop` and clearing both mean the default and stay out of the file.
        store.set_theme(Some("yolop".to_string())).expect("save");
        assert_eq!(store.snapshot().theme(), None);
        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(
            !on_disk.contains("theme ="),
            "yolop should not be persisted, got: {on_disk}"
        );
    }

    #[test]
    fn legacy_provider_key_is_still_read() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        // A settings file written before the rename uses the bare `provider` key.
        std::fs::write(&path, "provider = \"anthropic\"\n").expect("seed");
        let store = SettingsStore::open(path);
        assert_eq!(
            store.snapshot().default_provider.as_deref(),
            Some("anthropic")
        );
    }

    #[test]
    fn attribution_defaults_to_enabled() {
        let settings = Settings::from_table(&Table::new());

        assert!(settings.attribution_enabled());
        assert!(!settings.to_table().contains_key("attribution"));
    }

    #[test]
    fn proactive_wake_defaults_on_and_round_trips_when_disabled() {
        let settings = Settings::from_table(&Table::new());
        assert!(settings.proactive_wake_enabled());
        // Default stays out of the file to keep it sparse.
        assert!(!settings.to_table().contains_key("proactive_wake"));

        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store.set_proactive_wake(false).expect("save");
        assert!(!store.snapshot().proactive_wake_enabled());
        // Survives a reopen.
        assert!(
            !SettingsStore::open(path)
                .snapshot()
                .proactive_wake_enabled()
        );
    }

    #[test]
    fn acp_setup_page_defaults_off_and_round_trips_when_enabled() {
        let settings = Settings::from_table(&Table::new());
        assert!(!settings.acp_setup_page_enabled());
        // Default stays out of the file to keep it sparse.
        assert!(!settings.to_table().contains_key("acp_setup_page"));

        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store.set_acp_setup_page(true).expect("save");
        assert!(store.snapshot().acp_setup_page_enabled());
        // Survives a reopen.
        assert!(
            SettingsStore::open(path)
                .snapshot()
                .acp_setup_page_enabled()
        );
    }

    #[test]
    fn sandbox_defaults_to_full_access_and_workspace_write_round_trips() {
        let settings = Settings::from_table(&Table::new());
        assert_eq!(settings.sandbox_mode(), SandboxMode::DangerFullAccess);
        assert!(!settings.to_table().contains_key("sandbox_mode"));

        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store
            .set_sandbox_mode(SandboxMode::WorkspaceWrite)
            .expect("save");
        assert!(
            std::fs::read_to_string(&path)
                .expect("read")
                .contains("sandbox_mode = \"workspace-write\"")
        );
        assert_eq!(
            SettingsStore::open(path).snapshot().sandbox_mode(),
            SandboxMode::WorkspaceWrite
        );
    }

    #[test]
    fn sandbox_and_approval_policy_parse_codex_matrix_and_legacy_aliases() {
        assert_eq!(SandboxMode::parse("read-only"), Some(SandboxMode::ReadOnly));
        assert_eq!(
            SandboxMode::parse("native"),
            Some(SandboxMode::WorkspaceWrite)
        );
        assert_eq!(
            SandboxMode::parse("off"),
            Some(SandboxMode::DangerFullAccess)
        );
        assert_eq!(
            ApprovalPolicy::parse("on-failure"),
            Some(ApprovalPolicy::OnFailure)
        );
        assert_eq!(ApprovalPolicy::parse("never"), Some(ApprovalPolicy::Never));
    }

    #[test]
    fn approval_policy_defaults_to_on_request_and_round_trips() {
        let settings = Settings::from_table(&Table::new());
        assert_eq!(settings.approval_policy(), ApprovalPolicy::OnRequest);
        assert!(!settings.to_table().contains_key("approval_policy"));

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store
            .set_approval_policy(ApprovalPolicy::OnFailure)
            .unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("approval_policy = \"on-failure\"")
        );
        assert_eq!(
            SettingsStore::open(path).snapshot().approval_policy(),
            ApprovalPolicy::OnFailure
        );
    }

    #[test]
    fn attribution_can_be_disabled_via_disk() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store.set_attribution(false).expect("save");

        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(
            on_disk.contains("attribution = false"),
            "expected attribution setting, got: {on_disk}"
        );

        let reloaded = SettingsStore::open(path);
        assert!(!reloaded.snapshot().attribution_enabled());
    }

    #[test]
    fn approval_mode_defaults_to_normal_and_is_omitted() {
        let settings = Settings::from_table(&Table::new());
        assert_eq!(settings.approval_mode(), ApprovalMode::Normal);
        // The default level is not written, keeping settings.toml sparse.
        assert!(!settings.to_table().contains_key("approval_mode"));
    }

    #[test]
    fn approval_mode_roundtrips_via_disk() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store
            .set_approval_mode(ApprovalMode::Protective)
            .expect("save");

        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(
            on_disk.contains("approval_mode = \"protective\""),
            "expected approval level, got: {on_disk}"
        );

        let reloaded = SettingsStore::open(path);
        assert_eq!(
            reloaded.snapshot().approval_mode(),
            ApprovalMode::Protective
        );
    }

    #[test]
    fn approval_mode_parses_canonical_names_and_aliases() {
        assert_eq!(
            ApprovalMode::parse("protective"),
            Some(ApprovalMode::Protective)
        );
        assert_eq!(
            ApprovalMode::parse("Paranoid"),
            Some(ApprovalMode::Protective)
        );
        assert_eq!(ApprovalMode::parse(" normal "), Some(ApprovalMode::Normal));
        assert_eq!(ApprovalMode::parse("yolo"), Some(ApprovalMode::Off));
        assert_eq!(ApprovalMode::parse("off"), Some(ApprovalMode::Off));
        assert!(ApprovalMode::parse("sometimes").is_none());
    }

    #[test]
    fn token_roundtrip_via_disk() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store
            .set_token("openai".to_string(), "sk-test-abc".to_string())
            .expect("save");
        store
            .set_token("anthropic".to_string(), "anthropic-key".to_string())
            .expect("save");

        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(
            on_disk.contains("[tokens]") && on_disk.contains("openai = \"sk-test-abc\""),
            "expected TOML tokens table, got: {on_disk}"
        );

        let reloaded = SettingsStore::open(path);
        assert_eq!(reloaded.snapshot().token_for("openai"), Some("sk-test-abc"));
        assert_eq!(
            reloaded.snapshot().token_for("anthropic"),
            Some("anthropic-key")
        );
        assert!(reloaded.snapshot().token_for("google").is_none());
    }

    #[test]
    fn codex_auth_roundtrips_via_disk() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store
            .set_codex_auth(CodexAuth {
                access_token: "access-token".to_string(),
                refresh_token: Some("refresh-token".to_string()),
                expires_at: Some(1_771_000_000_000),
                account_id: Some("acc_123".to_string()),
                email: Some("user@example.com".to_string()),
                client_id: None,
                open_source: None,
            })
            .expect("save codex auth");

        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(on_disk.contains("[codex_auth]"), "got: {on_disk}");
        assert!(
            on_disk.contains("refresh_token = \"refresh-token\""),
            "got: {on_disk}"
        );

        let reloaded = SettingsStore::open(path);
        let snapshot = reloaded.snapshot();
        let auth = snapshot.codex_auth().expect("codex auth");
        assert_eq!(auth.access_token, "access-token");
        assert_eq!(auth.account_id.as_deref(), Some("acc_123"));
        assert!(snapshot.has_codex_auth());
    }

    #[test]
    fn chatgpt_client_id_and_issuing_client_roundtrip_via_disk() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store
            .set_chatgpt_client_id(Some("app_yolop".to_string()))
            .expect("save client id");
        store
            .set_codex_auth(CodexAuth {
                access_token: "access-token".to_string(),
                refresh_token: Some("refresh-token".to_string()),
                expires_at: None,
                account_id: None,
                email: None,
                client_id: Some("app_yolop".to_string()),
                open_source: None,
            })
            .expect("save auth");

        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(
            on_disk.contains("chatgpt_client_id = \"app_yolop\""),
            "got: {on_disk}"
        );
        let snapshot = SettingsStore::open(path.clone()).snapshot();
        assert_eq!(snapshot.chatgpt_client_id(), Some("app_yolop"));
        assert_eq!(
            snapshot.codex_auth().and_then(|a| a.client_id.as_deref()),
            Some("app_yolop")
        );

        // Clearing returns to the default and drops the key from the file.
        store.set_chatgpt_client_id(None).expect("clear");
        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(!on_disk.contains("chatgpt_client_id"), "got: {on_disk}");
    }

    #[test]
    fn open_source_login_registration_and_host_id_roundtrip_via_disk() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store
            .set_chatgpt_sign_in(Some("open-source".to_string()))
            .expect("route");
        let host = store
            .ensure_chatgpt_host_id(|| "urn:uuid:first".to_string())
            .expect("host id");
        // A host ID is generated once and then reused.
        assert_eq!(
            store
                .ensure_chatgpt_host_id(|| "urn:uuid:second".to_string())
                .unwrap(),
            host
        );
        store
            .set_chatgpt_registration(Some(ChatGptRegistration {
                client_id: "oaiapp_issued".to_string(),
                subject: "user-sub-1".to_string(),
                email: Some("user@example.com".to_string()),
            }))
            .expect("registration");
        let grant = OpenSourceGrant {
            id_token: Some("id.token".to_string()),
            scopes: vec![
                "openid".to_string(),
                "chatgpt.tokens.use.direct".to_string(),
            ],
            subject: Some("user-sub-1".to_string()),
        };
        store
            .set_codex_auth(CodexAuth {
                access_token: "access".to_string(),
                refresh_token: Some("refresh".to_string()),
                expires_at: None,
                account_id: None,
                email: None,
                client_id: Some("oaiapp_issued".to_string()),
                open_source: Some(grant.clone()),
            })
            .expect("auth");

        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(on_disk.contains("flow = \"open-source\""), "got: {on_disk}");
        let snapshot = SettingsStore::open(path.clone()).snapshot();
        assert_eq!(snapshot.chatgpt_sign_in(), Some("open-source"));
        assert_eq!(snapshot.chatgpt_host_id.as_deref(), Some("urn:uuid:first"));
        assert_eq!(
            snapshot
                .chatgpt_registration()
                .map(|r| r.client_id.as_str()),
            Some("oaiapp_issued")
        );
        assert_eq!(
            snapshot.codex_auth().and_then(|a| a.open_source.clone()),
            Some(grant)
        );

        // Signing out clears the tokens but keeps the registration and host.
        store.clear_codex_auth().expect("clear");
        let snapshot = SettingsStore::open(path).snapshot();
        assert!(snapshot.codex_auth().is_none());
        assert!(snapshot.chatgpt_registration().is_some());
        assert_eq!(snapshot.chatgpt_host_id.as_deref(), Some("urn:uuid:first"));
    }

    #[test]
    fn refresh_codex_auth_from_disk_picks_up_external_writes() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store
            .set_codex_auth(CodexAuth {
                access_token: "access-old".to_string(),
                refresh_token: Some("refresh-old".to_string()),
                expires_at: Some(1),
                account_id: None,
                email: None,
                client_id: None,
                open_source: None,
            })
            .expect("save");

        // Simulate another process rotating tokens on the same file.
        let other = SettingsStore::open(path);
        other
            .set_codex_auth(CodexAuth {
                access_token: "access-new".to_string(),
                refresh_token: Some("refresh-new".to_string()),
                expires_at: Some(9),
                account_id: Some("acc".to_string()),
                email: Some("a@b.c".to_string()),
                client_id: None,
                open_source: None,
            })
            .expect("external write");

        let adopted = store
            .refresh_codex_auth_from_disk_checked()
            .unwrap()
            .expect("disk auth");
        assert_eq!(adopted.access_token, "access-new");
        assert_eq!(adopted.refresh_token.as_deref(), Some("refresh-new"));
        assert_eq!(
            store
                .snapshot()
                .codex_auth()
                .map(|a| a.access_token.as_str()),
            Some("access-new")
        );
    }

    #[test]
    fn clearing_token_removes_only_that_entry() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store
            .set_token("openai".to_string(), "sk-1".to_string())
            .expect("save");
        store
            .set_token("anthropic".to_string(), "anth-1".to_string())
            .expect("save");

        let removed = store.clear_token("openai").expect("clear");
        assert!(removed);

        let reloaded = SettingsStore::open(path);
        assert!(reloaded.snapshot().token_for("openai").is_none());
        assert_eq!(reloaded.snapshot().token_for("anthropic"), Some("anth-1"));
    }

    #[test]
    fn clearing_absent_token_reports_false_but_succeeds() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path);
        let removed = store.clear_token("openai").expect("clear");
        assert!(!removed);
    }

    #[test]
    fn global_mcp_servers_roundtrip_via_settings_toml() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        std::fs::write(
            &path,
            r#"
[mcp.servers.linear]
type = "http"
url = "https://mcp.linear.app/sse"
auth_mode = "oauth"
oauth_provider_id = "linear"

[mcp.servers.linear.headers]
Authorization = "Bearer ${LINEAR_API_KEY}"
"#,
        )
        .expect("write");

        let store = SettingsStore::open(path.clone());
        let snapshot = store.snapshot();
        let linear = snapshot.mcp.servers.get("linear").expect("linear server");
        assert!(linear.enabled);
        assert_eq!(linear.server.url, "https://mcp.linear.app/sse");
        assert_eq!(linear.server.auth_mode, McpServerAuthMode::OAuth);
        assert_eq!(linear.server.oauth_provider_id.as_deref(), Some("linear"));
        assert_eq!(
            linear
                .server
                .headers
                .get("Authorization")
                .map(String::as_str),
            Some("Bearer ${LINEAR_API_KEY}")
        );

        save_to(&path, &snapshot).expect("save");
        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(on_disk.contains("[mcp.servers.linear]"), "got: {on_disk}");
        assert!(on_disk.contains(r#"auth_mode = "oauth""#), "got: {on_disk}");
    }

    #[test]
    fn model_and_base_url_roundtrip_via_disk() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store
            .set_model("openai".to_string(), "gpt-5.5 high".to_string())
            .expect("save model");
        store
            .set_base_url("custom".to_string(), "http://localhost:8000/v1".to_string())
            .expect("save base url");

        let on_disk = std::fs::read_to_string(&path).expect("read");
        assert!(on_disk.contains("[default_models]"), "got: {on_disk}");
        assert!(on_disk.contains("[base_urls]"), "got: {on_disk}");

        let reloaded = SettingsStore::open(path);
        assert_eq!(
            reloaded.snapshot().model_for("openai"),
            Some("gpt-5.5 high")
        );
        assert_eq!(
            reloaded.snapshot().base_url_for("custom"),
            Some("http://localhost:8000/v1")
        );
        assert!(reloaded.snapshot().model_for("anthropic").is_none());
    }

    #[test]
    fn clearing_model_reports_presence() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path);
        assert!(!store.clear_model("openai").expect("clear absent"));
        store
            .set_model("openai".to_string(), "gpt-5.5 high".to_string())
            .expect("save");
        assert!(store.clear_model("openai").expect("clear present"));
        assert!(store.snapshot().model_for("openai").is_none());
    }

    #[test]
    fn clearing_base_url_reports_presence() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path);
        assert!(!store.clear_base_url("custom").expect("clear absent"));
        store
            .set_base_url("custom".to_string(), "http://localhost:1234/v1".to_string())
            .expect("save");
        assert!(store.clear_base_url("custom").expect("clear present"));
        assert!(store.snapshot().base_url_for("custom").is_none());
    }

    #[test]
    fn missing_file_yields_default() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("absent.toml");
        let store = SettingsStore::open(path);
        assert!(store.snapshot().default_provider.is_none());
        assert!(store.snapshot().tokens.is_empty());
    }

    #[test]
    fn malformed_file_yields_default() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        std::fs::write(&path, "this = is = not = toml").expect("write");
        let store = SettingsStore::open(path);
        assert!(store.snapshot().default_provider.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn save_tightens_permissions_on_preexisting_file() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        // Simulate a stale file from a previous yolop version that wrote
        // settings with the default 0o644.
        std::fs::write(&path, "provider = \"openai\"\n").expect("seed");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");

        let store = SettingsStore::open(path.clone());
        store
            .set_token("openai".to_string(), "sk-new".to_string())
            .expect("save");

        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn save_writes_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store
            .set_token("openai".to_string(), "sk-test".to_string())
            .expect("save");

        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn configured_model_set_and_clear_persist_as_one_setting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());

        store
            .set_configured_model("openai".to_string(), "gpt-test".to_string())
            .expect("set configured model");
        let snapshot = store.snapshot();
        assert_eq!(snapshot.default_provider.as_deref(), Some("openai"));
        assert_eq!(
            snapshot.default_models.get("openai").map(String::as_str),
            Some("gpt-test")
        );

        assert!(
            store
                .clear_configured_model()
                .expect("clear configured model")
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.default_provider, None);
        assert_eq!(
            snapshot.default_models.get("openai").map(String::as_str),
            None
        );

        let reloaded = SettingsStore::open(path).snapshot();
        assert_eq!(reloaded.default_provider, None);
        assert_eq!(
            reloaded.default_models.get("openai").map(String::as_str),
            None
        );
    }

    #[test]
    fn hot_reload_picks_up_external_settings_edits() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store
            .set_theme(Some("dark".to_string()))
            .expect("set theme");
        assert_eq!(store.snapshot().theme.as_deref(), Some("dark"));

        // Simulate a hand edit or another process rewriting the file.
        let raw = std::fs::read_to_string(&path).expect("read");
        std::fs::write(&path, raw.replace("dark", "light-mode")).expect("write");
        assert_eq!(store.snapshot().theme.as_deref(), Some("light-mode"));
    }

    #[test]
    fn hot_reload_recovers_when_a_write_lands_during_the_read() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        std::fs::write(&path, "theme = \"dark\"\n").expect("seed");
        let store = SettingsStore::open(path.clone());
        assert_eq!(store.snapshot().theme.as_deref(), Some("dark"));

        // `fs::write` truncates first: the store reads the empty file, and the
        // writer finishes before the store records what it read.
        std::fs::write(&path, "").expect("truncate");
        {
            let mut state = store.inner.lock().expect("lock");
            store
                .refresh_locked_with(&mut state, |p| {
                    let partial = try_load_from(p)?;
                    std::fs::write(p, "theme = \"light-mode\"\n").expect("finish write");
                    Ok(partial)
                })
                .expect("refresh");
            assert_eq!(state.base.theme, None, "the read saw the partial file");
        }

        assert_eq!(store.snapshot().theme.as_deref(), Some("light-mode"));
    }

    #[test]
    fn malformed_hot_reload_retains_settings_and_blocks_writes() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let store = SettingsStore::open(path.clone());
        store
            .set_token("openai".to_string(), "secret".to_string())
            .expect("seed token");

        std::fs::write(&path, "this = is = not = toml").expect("write malformed settings");

        assert_eq!(
            store.snapshot().tokens.get("openai").map(String::as_str),
            Some("secret")
        );
        assert!(store.set_theme(Some("dark".to_string())).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).expect("read malformed settings"),
            "this = is = not = toml"
        );
    }

    #[test]
    fn concurrent_writers_preserve_each_others_changes() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("settings.toml");
        let first = SettingsStore::open(path.clone());
        let second = SettingsStore::open(path.clone());
        first
            .set_theme(Some("dark".to_string()))
            .expect("set theme");
        // The second writer opened before the first write; read-before-write
        // must reload the first writer's change instead of clobbering it.
        second.set_proactive_wake(false).expect("set wake");
        let reloaded = SettingsStore::open(path).snapshot();
        assert_eq!(reloaded.theme.as_deref(), Some("dark"));
        assert!(!reloaded.proactive_wake);
    }

    #[test]
    fn hot_reload_picks_up_external_profile_edits() {
        let tmp = tempfile::tempdir().expect("tmp");
        let store = store_with_profile(tmp.path(), "triage", "approval_policy = 'never'\n");
        assert_eq!(store.snapshot().approval_policy(), ApprovalPolicy::Never);
        std::fs::write(
            tmp.path().join("profiles").join("triage.toml"),
            "approval_policy = 'untrusted'\n",
        )
        .expect("write");
        assert_eq!(
            store.snapshot().approval_policy(),
            ApprovalPolicy::Untrusted
        );
    }
}
