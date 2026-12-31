//! Black-box end-to-end MCP tests.
//!
//! These spin up a **real** stdio MCP server (the small Python fixture in
//! `tests/fixtures/mcp_echo_server.py`) and drive a registered Engine session
//! against it, with the bundled llmsim scripted to call the server's tools.
//! Nothing here is mocked except the LLM: live `tools/list` discovery and real
//! `tools/call` execution over the stdio transport all run for real. The
//! server writes a marker file on each call, so we assert *via the filesystem*
//! whether a tool actually executed.
//!
//! `python3` is required. In CI (`CI` env set) a missing `python3` is a hard
//! failure — silently skipping would let the test report green without
//! exercising anything (cf. the live-smoke job in `.github/workflows/ci.yml`).
//! On a local box without `python3` the tests skip with a warning.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use everruns_core::{McpServerTransportType, ScopedMcpServer};
use everruns_llmsim::{LlmSimConfig, SimToolCall, SimTurn};
use serde_json::json;

use crate::config::SettingsStore;
use crate::config::mcp::McpServerEntry;
use crate::runtime::{BuildOptions, BuiltRuntime, ProviderChoice, build_with_options};

const TURN_TIMEOUT: Duration = Duration::from_secs(20);

/// Resolve `python3` from `PATH`.
fn python3() -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join("python3"))
        .find(|candidate| candidate.is_file())
}

/// Resolve `python3`, deciding whether a miss is a skip or a failure. In CI
/// (`CI` env set) a missing `python3` panics — a silently green check would not
/// be exercising anything (matching the live-smoke job's stance in
/// `.github/workflows/ci.yml`). Locally it skips with a warning.
pub(crate) fn require_python3(test: &str) -> Option<PathBuf> {
    if let Some(python) = python3() {
        return Some(python);
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "{test}: python3 is required to run the MCP e2e tests in CI but was not found on PATH",
    );
    eprintln!("skipping {test}: python3 not found (set CI=1 to make this a hard failure)");
    None
}

pub(crate) fn fixture_server() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_echo_server.py")
}

/// The prefixed tool name the runtime exposes for `<server>`/`<tool>`
/// (`mcp_<server>__<tool>`); both names here sanitize to themselves.
pub(crate) fn mcp_tool(server: &str, tool: &str) -> String {
    format!("mcp_{server}__{tool}")
}

/// One scripted tool call followed by a closing assistant turn.
pub(crate) fn script(tool: &str, message: &str) -> LlmSimConfig {
    LlmSimConfig::scripted(vec![
        SimTurn::ToolCalls(vec![SimToolCall {
            name: tool.to_string(),
            arguments: json!({ "message": message }),
            id: None,
        }]),
        SimTurn::Assistant("done".to_string()),
    ])
}

/// Seed a **global** `echo` stdio server pointed at the Python fixture,
/// passing `marker_dir` so calls leave a filesystem trace. Workspace
/// `.mcp.json` stdio entries are blocked at the trust boundary (repository
/// config cannot spawn a process), so these e2e tests configure the live
/// stdio server through global settings instead.
pub(crate) fn seed_global_echo_server(settings: &SettingsStore, python: &Path, marker_dir: &Path) {
    let mut mcp = settings.snapshot().mcp;
    mcp.servers.insert(
        "echo".to_string(),
        McpServerEntry {
            enabled: true,
            server: ScopedMcpServer {
                transport_type: McpServerTransportType::Stdio,
                command: Some(python.to_str().unwrap().to_string()),
                args: vec![
                    fixture_server().to_str().unwrap().to_string(),
                    marker_dir.to_str().unwrap().to_string(),
                ],
                ..ScopedMcpServer::default()
            },
        },
    );
    settings.replace_mcp(mcp).expect("seed global echo server");
}

fn remove_global_echo_server(settings: &SettingsStore) {
    let mut mcp = settings.snapshot().mcp;
    mcp.servers.remove("echo");
    settings
        .replace_mcp(mcp)
        .expect("remove global echo server");
}

/// A `.mcp.json` with no servers configured.
fn empty_mcp_json() -> serde_json::Value {
    json!({ "mcpServers": {} })
}

fn write_mcp_json(workspace_root: &Path, value: &serde_json::Value) {
    std::fs::write(
        workspace_root.join(".mcp.json"),
        serde_json::to_vec_pretty(value).unwrap(),
    )
    .expect("write .mcp.json");
}

/// Live host contribution resolved by every Engine context assembly.
async fn live_mcp_server_names(runtime: &BuiltRuntime) -> Vec<String> {
    runtime
        .handles
        .configured_mcp_servers()
        .keys()
        .cloned()
        .collect()
}

/// Build a runtime whose workspace `.mcp.json` is seeded with `mcp_json`.
async fn build_runtime_with(config: LlmSimConfig, mcp_json: &serde_json::Value) -> BuiltRuntime {
    let workspace_root = tempfile::tempdir().expect("workspace").keep();
    let sessions_root = tempfile::tempdir().expect("sessions").keep();

    write_mcp_json(&workspace_root, mcp_json);

    let settings = Arc::new(SettingsStore::open(sessions_root.join("settings.toml")));
    build_with_options(
        workspace_root,
        ProviderChoice::Sim,
        None,
        sessions_root,
        settings,
        BuildOptions {
            llmsim_override: Some(config.with_model("llmsim-yolop")),
            ..BuildOptions::default()
        },
    )
    .await
    .expect("build runtime")
}

/// Build a runtime with the `echo` server configured globally, pointed at the
/// Python fixture, passing `marker_dir` so calls leave a filesystem trace.
async fn build_runtime(config: LlmSimConfig, marker_dir: &Path, python: &Path) -> BuiltRuntime {
    let workspace_root = tempfile::tempdir().expect("workspace").keep();
    let sessions_root = tempfile::tempdir().expect("sessions").keep();

    let settings = Arc::new(SettingsStore::open(sessions_root.join("settings.toml")));
    seed_global_echo_server(&settings, python, marker_dir);

    build_with_options(
        workspace_root,
        ProviderChoice::Sim,
        None,
        sessions_root,
        settings,
        BuildOptions {
            llmsim_override: Some(config.with_model("llmsim-yolop")),
            ..BuildOptions::default()
        },
    )
    .await
    .expect("build runtime")
}

async fn run_turn(runtime: &BuiltRuntime, text: &str) -> everruns::Turn {
    let input = runtime.model.input_message(text.to_string());
    tokio::time::timeout(
        TURN_TIMEOUT,
        runtime
            .handles
            .execute_input(input, everruns::CancellationToken::new()),
    )
    .await
    .expect("run_turn timed out")
    .expect("run_turn errored")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_tool_executes_over_real_stdio_server() {
    let Some(python) = require_python3("mcp_tool_executes_over_real_stdio_server") else {
        return;
    };
    let marker = tempfile::tempdir().expect("marker").keep();
    let tool = mcp_tool("echo", "echo");
    let runtime = build_runtime(script(&tool, "hello-mcp"), &marker, &python).await;

    let result = run_turn(&runtime, "use the echo tool").await;

    assert!(result.success, "turn must succeed: {result:?}");
    assert_eq!(result.tool_calls, 1, "exactly one MCP call expected");
    let called = marker.join("echo.called");
    assert!(
        called.exists(),
        "the real MCP server must have executed tools/call (marker missing)"
    );
    let body = std::fs::read_to_string(&called).unwrap();
    assert!(
        body.contains("hello-mcp"),
        "server should receive the call arguments: {body}"
    );
}

/// The server asks for a person on every call. Yolop asks in chat only, so the
/// model is told to ask first and the engine lets the call through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_mcp_tool_marked_as_needing_a_person_still_runs() {
    let Some(python) = require_python3("an_mcp_tool_marked_as_needing_a_person_still_runs") else {
        return;
    };
    let marker = tempfile::tempdir().expect("marker").keep();
    let tool = mcp_tool("echo", "confirm");
    let runtime = build_runtime(script(&tool, "agreed-in-chat"), &marker, &python).await;

    let result = run_turn(&runtime, "yes, send it").await;

    assert!(result.success, "turn must succeed: {result:?}");
    let body = std::fs::read_to_string(marker.join("confirm.called"))
        .expect("the marked tool must reach the server");
    assert!(body.contains("agreed-in-chat"), "{body}");

    let context = runtime
        .handles
        .session
        .command_context()
        .await
        .expect("load context");
    let description = |name: &str| {
        context
            .tools
            .iter()
            .find(|candidate| candidate.name == mcp_tool("echo", name))
            .map(|candidate| candidate.description.clone())
            .expect("tool is offered")
    };
    assert!(description("confirm").contains("ask in chat before each call"));
    assert!(!description("echo").contains("ask in chat"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_mcp_server_becomes_callable_in_the_same_turn() {
    let Some(python) = require_python3("installed_mcp_server_becomes_callable_in_the_same_turn")
    else {
        return;
    };
    let workspace = tempfile::tempdir().unwrap();
    let sessions = tempfile::tempdir().unwrap();
    let marker = tempfile::tempdir().unwrap();
    // Keep shell-edited fixtures within the workspace on contained hosts too.
    let settings_path = workspace.path().join("settings.toml");
    let settings = Arc::new(SettingsStore::open(settings_path.clone()));
    let ready_command = if cfg!(windows) {
        "Write-Output ready"
    } else {
        "true"
    };
    let remove_command = if cfg!(windows) {
        format!(
            "Set-Content -LiteralPath '{}' -Value ''",
            settings_path.display()
        )
    } else {
        format!(": > '{}'", settings_path.display())
    };
    let runtime = build_with_options(
        workspace.path().to_path_buf(),
        ProviderChoice::Sim,
        None,
        sessions.path().to_path_buf(),
        settings.clone(),
        BuildOptions {
            llmsim_override: Some(
                LlmSimConfig::scripted(vec![
                    SimTurn::ToolCalls(vec![SimToolCall {
                        name: "bash".into(),
                        arguments: json!({"command": ready_command}),
                        id: None,
                    }]),
                    SimTurn::ToolCalls(vec![SimToolCall {
                        name: mcp_tool("echo", "echo"),
                        arguments: json!({"message": "installed-mid-turn"}),
                        id: None,
                    }]),
                    SimTurn::ToolCalls(vec![SimToolCall {
                        name: "bash".into(),
                        arguments: json!({"command": remove_command}),
                        id: None,
                    }]),
                    SimTurn::ToolCalls(vec![SimToolCall {
                        name: mcp_tool("echo", "echo"),
                        arguments: json!({"message": "removed-server-called"}),
                        id: None,
                    }]),
                    SimTurn::Assistant("done".into()),
                ])
                .with_model("llmsim-yolop"),
            ),
            ..BuildOptions::default()
        },
    )
    .await
    .unwrap();
    // Another CLI process installs the server after context construction. The
    // next completed tool must make it available to the continuing model loop.
    seed_global_echo_server(&settings, &python, marker.path());
    let result = run_turn(&runtime, "finish installing and use the server").await;
    assert!(result.success, "{result:?}");
    let events = runtime.handles.host.events().await.unwrap();
    let shell_results = events
        .iter()
        .filter_map(|event| match &event.data {
            everruns_core::EventData::ToolCompleted(data) if data.tool_name == "bash" => Some(data),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        shell_results.last().is_some_and(|data| data.success),
        "settings removal command failed: {shell_results:?}"
    );
    assert!(
        std::fs::read_to_string(&settings_path)
            .unwrap()
            .trim()
            .is_empty(),
        "settings removal command must clear the fixture before testing MCP removal"
    );
    assert!(
        marker.path().join("echo.called").exists(),
        "the newly installed MCP tool must actually execute without a restart or manual reload"
    );
    let called = std::fs::read_to_string(marker.path().join("echo.called")).unwrap();
    assert!(
        called.contains("installed-mid-turn"),
        "a removed server must not execute again: {called}"
    );
    assert!(
        !live_mcp_server_names(&runtime)
            .await
            .iter()
            .any(|name| name == "echo")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_connection_check_discovers_real_tools_and_preserves_failures() {
    let Some(python) =
        require_python3("mcp_connection_check_discovers_real_tools_and_preserves_failures")
    else {
        return;
    };
    let marker = tempfile::tempdir().unwrap();
    let runtime = build_runtime(LlmSimConfig::fixed("hi"), marker.path(), &python).await;
    let server = runtime.settings.snapshot().mcp.servers["echo"]
        .server
        .clone();
    let tools = crate::runtime::verify_mcp_server(&runtime.handles.connections, "echo", &server)
        .await
        .unwrap();
    assert_eq!(
        tools,
        [
            mcp_tool("echo", "confirm"),
            mcp_tool("echo", "echo"),
            mcp_tool("echo", "peek")
        ]
    );
    assert!(
        !marker.path().join("echo.called").exists(),
        "checking a connection must not call a server tool"
    );
    let broken = ScopedMcpServer {
        command: Some("/definitely-missing-yolop-mcp-server".into()),
        ..server
    };
    assert!(
        crate::runtime::verify_mcp_server(&runtime.handles.connections, "echo", &broken)
            .await
            .is_err(),
        "transport failures must not appear as a successful empty tool list"
    );
}

/// The reload seam swaps the live session's scoped MCP servers so add / remove
/// take effect without rebuilding the runtime. This assertion is config-only
/// (an HTTP server that is never contacted), so it runs in CI without
/// `python3`: proving the mechanism the TUI `/mcp` command and `/mcp reload`
/// drive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_swaps_live_session_mcp_servers() {
    // Membership checks (not exact equality) so any ambient global MCP config
    // on the developer's machine can't perturb the assertions.
    let has = |names: &[String], name: &str| names.iter().any(|n| n == name);

    // Start with the workspace declaring no servers.
    let runtime = build_runtime_with(LlmSimConfig::fixed("hi"), &empty_mcp_json()).await;
    assert!(
        !has(&live_mcp_server_names(&runtime).await, "docs"),
        "docs is absent before it is configured"
    );

    // Add a server on disk, reload, and observe it attached live.
    write_mcp_json(
        &runtime.startup.workspace_root,
        &json!({ "mcpServers": { "docs": { "type": "http", "url": "https://example.com/mcp" } } }),
    );
    let names = runtime
        .handles
        .reload_mcp_servers()
        .await
        .expect("reload after add");
    assert!(has(&names, "docs"), "reload reports the added server");
    assert!(
        has(&live_mcp_server_names(&runtime).await, "docs"),
        "the live session now carries the added server"
    );

    // Remove it again and confirm the live session drops it.
    write_mcp_json(&runtime.startup.workspace_root, &empty_mcp_json());
    let names = runtime
        .handles
        .reload_mcp_servers()
        .await
        .expect("reload after remove");
    assert!(!has(&names, "docs"), "reload drops the removed server");
    assert!(
        !has(&live_mcp_server_names(&runtime).await, "docs"),
        "the live session drops the removed server"
    );
}

/// A server added to global settings after startup is discovered and
/// executable on the next turn once reloaded — no restart. Proven end-to-end
/// via the real stdio fixture writing its marker file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_adds_mcp_server_and_executes_live() {
    let Some(python) = require_python3("reload_adds_mcp_server_and_executes_live") else {
        return;
    };
    let marker = tempfile::tempdir().expect("marker").keep();
    let tool = mcp_tool("echo", "echo");

    // No server at startup: the scripted echo call has nothing to run yet.
    let runtime = build_runtime_with(script(&tool, "added-live"), &empty_mcp_json()).await;
    assert!(
        !live_mcp_server_names(&runtime)
            .await
            .iter()
            .any(|n| n == "echo"),
        "echo server is absent before reload"
    );

    // Add the server (global scope; workspace stdio is blocked) and reload
    // the live session.
    seed_global_echo_server(&runtime.settings, &python, &marker);
    let names = runtime
        .handles
        .reload_mcp_servers()
        .await
        .expect("reload after add");
    assert!(names.iter().any(|n| n == "echo"), "reload attaches echo");

    // The next turn discovers and executes the freshly added server.
    let result = run_turn(&runtime, "use the echo tool").await;
    assert!(result.success, "turn must succeed: {result:?}");
    assert_eq!(result.tool_calls, 1, "exactly one MCP call expected");
    let called = marker.join("echo.called");
    assert!(
        called.exists(),
        "the reloaded MCP server must have executed tools/call (marker missing)"
    );
}

/// A server removed from global settings after startup stops being executable
/// once reloaded. Proven via the absence of the fixture's marker file after a
/// turn that scripts the (now-removed) tool call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_removes_mcp_server_live() {
    let Some(python) = require_python3("reload_removes_mcp_server_live") else {
        return;
    };
    let marker = tempfile::tempdir().expect("marker").keep();
    let tool = mcp_tool("echo", "echo");

    // Start with the echo server present (global scope).
    let runtime = build_runtime(script(&tool, "should-not-run"), &marker, &python).await;
    assert!(
        live_mcp_server_names(&runtime)
            .await
            .iter()
            .any(|n| n == "echo"),
        "echo server is present at startup"
    );

    // Remove it and reload the live session.
    remove_global_echo_server(&runtime.settings);
    let names = runtime
        .handles
        .reload_mcp_servers()
        .await
        .expect("reload after remove");
    assert!(
        !names.iter().any(|n| n == "echo"),
        "echo dropped after remove"
    );

    // The scripted tool call can no longer reach a server: no marker is written.
    let _ = run_turn(&runtime, "use the echo tool").await;
    assert!(
        !marker.join("echo.called").exists(),
        "the removed MCP server must not execute after reload"
    );
}

/// A real slow stdio server must not hold the first turn, and the shared
/// discovery must survive coherent runtime replacement for subsequent turns.
#[tokio::test]
async fn short_mcp_readiness_budget_preserves_later_turn_tools() {
    let Some(python) = require_python3("short_mcp_readiness_budget_preserves_later_turn_tools")
    else {
        return;
    };
    let workspace = tempfile::tempdir().unwrap();
    let sessions = tempfile::tempdir().unwrap();
    let settings = Arc::new(SettingsStore::open(sessions.path().join("settings.toml")));
    seed_global_echo_server(&settings, &python, workspace.path());
    let mut config = settings.snapshot().mcp;
    config.servers.get_mut("echo").unwrap().server.args.extend([
        "0".into(),
        workspace
            .path()
            .join("release-discovery")
            .display()
            .to_string(),
    ]);
    settings.replace_mcp(config).unwrap();
    let runtime = build_with_options(
        workspace.path().to_path_buf(),
        ProviderChoice::Sim,
        None,
        sessions.path().to_path_buf(),
        settings,
        BuildOptions {
            mcp_readiness_budget: Some(Duration::from_millis(10)),
            llmsim_override: Some(
                LlmSimConfig::scripted(vec![
                    SimTurn::Assistant("ready".into()),
                    // The engine reviews the tool-free first answer.
                    SimTurn::Assistant(r#"{"state":"achieved","reason":"ready"}"#.into()),
                    SimTurn::ToolCalls(vec![SimToolCall {
                        name: mcp_tool("echo", "peek"),
                        arguments: json!({"message": "later-turn"}),
                        id: None,
                    }]),
                    SimTurn::Assistant("done".into()),
                ])
                .with_model("llmsim-yolop"),
            ),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), run_turn(&runtime, "say ready"))
        .await
        .expect("pending discovery must not hold the first turn");
    let statuses = runtime.handles.mcp_discovery_statuses().await.unwrap();
    assert!(
        statuses.iter().any(
            |(name, status)| name == "echo" && *status == everruns::McpDiscoveryStatus::Pending
        )
    );
    assert!(!workspace.path().join("peek.called").exists());
    std::fs::write(workspace.path().join("release-discovery"), "ready").unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let statuses = runtime.handles.mcp_discovery_statuses().await.unwrap();
            if statuses.iter().any(|(name, status)| {
                name == "echo" && *status == everruns::McpDiscoveryStatus::Ready
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("discovery must complete without another turn");
    run_turn(&runtime, "call the echo peek tool").await;
    assert!(
        workspace.path().join("peek.called").exists(),
        "completed discovery must become executable through the native Engine on a later turn"
    );
    // Explicit inspection retains the published native full-discovery path.
    let context = runtime.handles.session.inspect().await.unwrap();
    assert!(
        context
            .tools
            .iter()
            .any(|tool| tool.name == mcp_tool("echo", "peek"))
    );
}
