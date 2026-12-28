# Yolop Knowledge

This directory is Yolop's Open Knowledge Format (OKF) bundle: the durable
product, architecture, policy, and development-process memory used by
maintainers and coding agents.

Read this index first, then open only the concepts relevant to the task and
follow their links. Public documentation lives in [`README.md`](../README.md)
and [`docs/`](../docs/); it must not link back into this internal bundle.

## Product direction and interaction

- [Interaction journeys](specs/interaction-journeys.md), shared terminal and editor outcomes under asynchronous work.

- [Task completion](specs/task-completion.md), the engine completion check and its continuation budget.

- [Conversational control](specs/conversational-control.md), steering and interruption behavior.
- [Presentation](specs/presentation.md), terminal-independent presentation semantics.
- [Terminal workflow views](specs/terminal-workflows.md), changes, rewind, sessions, draft context, recovery, and action discovery.
- [Commands](specs/commands.md), client command behavior.
- [Mid-turn steering](specs/steering.md), input received during execution.
- [System prompt composition](specs/system-prompt.md), what earns a place in the per-turn prefix.

## Capabilities and integrations

- [Approval](specs/approval.md), confirmation for consequential actions.
- [Background execution](specs/background.md), asynchronous work and monitoring.
- [ChatGPT sign-in](specs/chatgpt-sign-in.md), the two sign-in routes of the codex provider: the borrowed Codex client and the open-source Sign in with ChatGPT route on the public Responses API.
- [Checkpointing](specs/checkpointing.md), session rewind and workspace restoration.
- [Configuration](specs/configuration.md), schema-driven Yolop settings.
- [Connectors](specs/connectors.md), remote sandbox integrations.
- [Extensions](specs/extensions.md), installable capability packages.
- [Hooks](specs/hooks.md), lifecycle automation.
- [Memory](specs/memory.md), durable user personalization.
- [Model list](specs/model-list.md), the cross-provider menu of models a session offers.
- [Reasoning effort](specs/reasoning-effort.md), how a model's effort scale is resolved and when a mandated-reasoning failure repairs itself.
- [Sessions](specs/session-history.md), discovery of earlier sessions.
- [Session coordination](specs/session-coordination.md), coordinator threads as separate Yolop processes, and messaging between sessions.
- [Session titles](specs/session-titles.md), automatic conversation titles.
- [Skills](specs/skills.md), reusable instruction packs.
- [Tool calling](specs/tool-calling.md), argument shape enforcement and bounded repair.
- [Tool search](specs/tool-search.md), deferred capability loading.
- [Worktrees](specs/worktrees.md), isolated Git workspace behavior.
- [Yolop framing](specs/yolop.md), requests addressed to Yolop itself plus attached session administration.

## Protocols and optional integrations

- [ACP](specs/acp.md), Agent Client Protocol support.
- [AST editing](specs/ast_edit.md), previewed structural rewrites.
- [Herdr](specs/herdr.md), cloud execution integration.
- [Local inference](specs/local-inference.md), weight downloads, the suspended engine and its restoration bar.
- [Native edit tools](specs/native-edit-tools.md), opt-in model-native edit shapes (`apply_patch` for OpenAI models).
- [LSP](specs/lsp.md), language-server integration.
- [MCP](specs/mcp.md), Model Context Protocol client support.
- [OKF](specs/okf.md), Open Knowledge Format integration.
- [Trajectory export](specs/trajectory.md), ATIF trajectory export.
- [Tuika](specs/tuika.md), the terminal-UI toolkit dependency and its boundaries.

## Safety and execution

- [Engine-owned execution](specs/engine-execution.md), native Session APIs, application policy, and retained-session import.
- [Crash reporting](specs/crash-reporting.md), local privacy-preserving panic diagnostics.
- [Progress guard](specs/progress-guard.md), host-enforced trajectory transitions and evidence reuse.
- [Shell execution](specs/sandboxing.md), shell commands run uncontained on the host; why the sandbox was removed.
- [Tool output](specs/tool-output.md), retained command output and bounded model-visible recovery.

## Engineering processes

- [Shipping](specs/shipping.md), requirements for landing a change.
- [Maintenance](specs/maintenance.md), repository health and release readiness.
- [Release](specs/release.md), publishing crates and Homebrew releases.
- [Documentation](specs/documentation.md), public/internal documentation contract.
- [Agent context](specs/agent-context.md), how AGENTS.md, knowledge, and skills are layered.

## Verification

- [Manual test scenarios](test-scenarios/index.md), flows verified by hand because
  the automated suite cannot reach them.
