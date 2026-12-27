//! Capability catalog for hosts without a session.
//!
//! `yolop config` validates `[[capabilities]]` refs against a catalog. Inside a
//! session that is the runtime's own registry; a plain terminal has none, so
//! this module assembles the same entries without starting an engine. The
//! `detached_catalog_matches_a_live_session` test keeps the two equal.

use super::*;
use crate::config::capability_settings::CapabilityCatalog;
use everruns_core::{Capability, CapabilityStatus};

/// Register the capabilities that need nothing from a session. Shared by the
/// runtime and [`detached_catalog`].
pub(super) fn register_session_independent(capabilities: &mut CapabilityRegistry) {
    // Everruns threads: a profile enables them with `ref = "threads"` (plus
    // `ref = "coordinator"` for the routing persona). Threads run in their
    // own yolop processes through `ThreadRouting`.
    capabilities.register(everruns_capabilities::capabilities::ThreadsCapability);
    capabilities.register(everruns_capabilities::capabilities::CoordinatorCapability);
    capabilities.register(SessionCapability);
    capabilities.register(AgentInstructionsCapability);
    capabilities.register(FileSystemCapability);
    capabilities.register(RexCapability::new());
    // `native_edit_tools`: the edit-tool shape each model family was trained
    // on (`apply_patch` for OpenAI GPT/Codex). Catalog-only like `ast_edit`:
    // enable with `[[capabilities]] ref = "native_edit_tools"`. See
    // knowledge/specs/native-edit-tools.md.
    capabilities.register(NativeEditToolsCapability::new());
    capabilities.register(InfinityContextCapability);
    capabilities.register(CompactionCapability);
    capabilities.register(ContextCostControlCapability);
    capabilities.register(StatelessTodoListCapability);
    capabilities.register(LoopDetectionCapability);
    capabilities.register(ToolArgumentValidationCapability);
    capabilities.register(ToolCallRepairCapability);
    capabilities.register(PromptCachingCapability::new());
    capabilities.register(ToolOutputPersistenceCapability);
    capabilities.register(everruns_capabilities::capabilities::SessionTasksCapability);
    capabilities.register(crate::capabilities::NarratedBackgroundExecutionCapability::new());
    capabilities.register(SessionStorageCapability);
    capabilities.register(DaytonaCapability);
    capabilities.register(E2BCapability);
    capabilities.register(UserHooksCapability);
    capabilities.register(DuckDuckGoCapability);
    capabilities.register(WebSearchCapability::from_env());
    capabilities.register(WebFetchCapability::new());
    capabilities.register(MessageMetadataCapability);
    // `/btw` — ephemeral side question. As of everruns 0.11.0 the upstream
    // `BtwCapability` implements `execute_command` end to end through the
    // runtime's `CommandHost` facilities (turn context + a session-scoped,
    // tool-less completion that persists nothing), so the embedded runtime
    // dispatches it like any other capability command — no bespoke executor
    // needed. yolop owns no `/btw` logic; it only registers and enables it.
    capabilities.register(BtwCapability);
    // Durable memory is everruns' `agent_memory` over two mounted stores
    // (see `capabilities::memory`). No hard gate: approval is soft only.
    capabilities.register(AgentMemoryCapability);
}

/// Register the code tools that run over `code_host`'s disk.
pub(super) fn register_code_tools(
    capabilities: &mut CapabilityRegistry,
    code_host: Arc<dyn everruns_coding::CodeHost>,
) {
    capabilities.register(RepoMapCapability::new(code_host.clone()));
    capabilities.register(AstGrepCapability::new(code_host.clone()));
    // `ast_edit` — structural rewrites with preview-first `dry_run`. Registered
    // for the catalog but intentionally NOT part of the default harness; enable
    // with `[[capabilities]] ref = "ast_edit"` in settings.toml.
    capabilities.register(AstEditCapability::new(code_host.clone()));
    // `lsp` — real language servers (diagnostics, go-to-def, references,
    // rename, symbols, code actions). Registered so it appears in the catalog
    // and can be switched on, but intentionally NOT part of the default
    // harness: it spawns external server processes, so it is opt-in via
    // `[[capabilities]] ref = "lsp"` in settings.toml. See knowledge/specs/lsp.md.
    capabilities.register(LspCapability::new(code_host));
}

/// Catalog entry for a capability whose real type holds live session state.
/// None of these take configuration, so the catalog needs only their identity.
struct SessionBound {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    category: &'static str,
}

impl Capability for SessionBound {
    fn id(&self) -> &str {
        self.id
    }
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        self.description
    }
    fn status(&self) -> CapabilityStatus {
        CapabilityStatus::Available
    }
    fn category(&self) -> Option<&str> {
        Some(self.category)
    }
}

const SESSION_BOUND: &[SessionBound] = &[
    SessionBound {
        id: crate::capabilities::CHECKPOINT_CAPABILITY_ID,
        name: "Session Checkpoints",
        description: "List, preview, confirm, undo, redo, or rewind durable session checkpoints.",
        category: "Sessions",
    },
    SessionBound {
        id: MODELS_CAPABILITY_ID,
        name: "Models",
        description: "Discover and control models, providers, reasoning, and provider credentials.",
        category: "Examples",
    },
    SessionBound {
        id: BACKGROUND_CAPABILITY_ID,
        name: "Background execution",
        description: "List detached background tasks (started with `spawn_background`, e.g. waiting for CI) and \
         their status. Completions wake the agent automatically; inspect results with \
         `get_task`/`list_tasks`.",
        category: "Execution",
    },
    SessionBound {
        id: CODING_BASH_CAPABILITY_ID,
        name: "Coding CLI Bash",
        description: "Shell command execution rooted at the host workspace.",
        category: "Examples",
    },
    SessionBound {
        id: AGENT_COMMANDS_CAPABILITY_ID,
        name: "Agent Commands",
        description: "Runs this session's registered slash commands on the model's behalf.",
        category: "Examples",
    },
    SessionBound {
        id: CLIENT_COMMANDS_CAPABILITY_ID,
        name: "Client Commands",
        description: "Terminal-side commands (help, tools, mcp, cwd, status, model, effort, clear, shell, quit).",
        category: "Examples",
    },
];

/// The catalog over `capabilities`, plus what the framework registers itself.
pub(super) fn catalog_of(capabilities: &CapabilityRegistry) -> CapabilityCatalog {
    let mut catalog = CapabilityCatalog::new();
    // On the default harness and configurable, but registered by the engine
    // rather than by yolop, so the registry above does not list it.
    catalog.register_arc(Arc::new(
        everruns_capabilities::capabilities::SpawnAgentsCapability,
    ));
    for capability in capabilities.list() {
        catalog.register_arc(capability.clone());
    }
    catalog
}

/// Build the catalog a session started in `workspace` would expose, without
/// starting one. `shared` holds the capabilities the detached CLI already
/// built for its own routes.
pub(crate) fn detached_catalog(
    settings: &Arc<SettingsStore>,
    workspace: &Path,
    extensions_dir: &Path,
    shared: Vec<Arc<dyn Capability>>,
) -> CapabilityCatalog {
    let mut capabilities = CapabilityRegistry::new();
    register_session_independent(&mut capabilities);
    register_code_tools(
        &mut capabilities,
        Arc::new(everruns_coding::LocalCodeHost::with_root_provider({
            let workspace = workspace.to_path_buf();
            move || Ok(workspace.clone())
        })),
    );
    let root = Arc::new(RwLock::new(workspace.to_path_buf()));
    if !crate::capabilities::rg::system_rg_available()
        && let Ok(host) = WorkspaceHost::new(root.clone(), workspace.to_path_buf())
    {
        capabilities.register(crate::capabilities::RgCapability::new(Arc::new(host)));
    }
    capabilities.register(ScopedSkillsCapability::new(
        crate::capabilities::skills::skills_config(
            &crate::capabilities::SkillDirs::resolve(workspace, None),
            &[],
        ),
    ));
    capabilities.register(HerdrCapability::new(false));
    capabilities.register(ToolSearchCapability::new());
    capabilities.register(everruns_core::builtins::ask_user::AskUserCapability::new(
        Arc::new(crate::capabilities::ask_user::HostResponder(None)),
    ));
    capabilities.register(HooksCapability::new(
        crate::config::hooks::HooksStore::beside_settings(settings, workspace.to_path_buf()),
    ));
    capabilities.register(ModelRuntimeContextCapability::new(Arc::new(RwLock::new(
        ProviderChoice::Sim,
    ))));
    capabilities.register(CodingCliEnvironmentCapability::new(
        workspace.to_path_buf(),
        root,
        ClientUiContext::None,
        EnvironmentContextRegistry::default(),
    ));
    capabilities.register(AttributionCapability {
        config: settings.clone(),
    });
    capabilities.register(YolopMcpCapability {
        store: Arc::new(McpConfigStore::new(
            settings.path().to_path_buf(),
            workspace.to_path_buf(),
        )),
        session: None,
    });
    capabilities.register(
        crate::capabilities::soft_approval_capability(settings.clone(), settings.clone()).0,
    );
    capabilities.register(ProgressGuardCapability::open(
        Path::new("/dev/null/yolop"),
        SessionId::new(),
        0,
    ));
    capabilities.register(YolopCapability::new(&[]));
    for package in crate::extensions::discover_extensions(extensions_dir) {
        capabilities.register(crate::extensions::ExtensionCapability::new(
            package,
            workspace.to_path_buf(),
        ));
    }

    let mut catalog = catalog_of(&capabilities);
    for entry in SESSION_BOUND {
        catalog.register_arc(Arc::new(SessionBound { ..*entry }));
    }
    for capability in shared {
        catalog.register_arc(capability);
    }
    catalog
}
