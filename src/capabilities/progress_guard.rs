// Progress guard for coding-agent efficiency.
//
// This is intentionally runtime-enforced rather than prompt-only: it observes
// tool traffic and injects a warning into the next tool result when the turn is
// spending many tools on investigation without edits or validation.

use async_trait::async_trait;
use everruns_contracts::typed_id::SessionId;
use everruns_contracts::{DeferrablePolicy, ToolCall, ToolDefinition, ToolResult};
use everruns_core::ToolContext;
use everruns_core::capabilities::{ModelInputContext, ModelInputTransform};
use everruns_core::tool_hooks::{
    AfterToolHook, AfterToolHookPriority, BeforeToolDecision, BeforeToolHook,
};
use everruns_core::{
    Capability, CapabilityStatus, ContentPart, RuntimeMessage, SystemPromptContext,
};
use everruns_core::{Tool, ToolExecutionResult};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque, hash_map::DefaultHasher};
use std::fs::OpenOptions;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub(crate) const PROGRESS_GUARD_CAPABILITY_ID: &str = "progress_guard";
const PROGRESS_CHECKPOINT_TOOL: &str = "progress_checkpoint";

const EXPLORATION_WITHOUT_PROGRESS_THRESHOLD: usize = 24;
const CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD: usize = 48;
const REPEATED_EXPLORATION_THRESHOLD: usize = 5;
const REPEATED_FILE_READ_WARNING_THRESHOLD: usize = 4;
const REPEATED_FILE_READ_GATE_THRESHOLD: usize = 8;
const MAX_TRACKED_FILE_READ_INTERVALS: usize = 256;
const ZERO_EVIDENCE_SEARCH_THRESHOLD: usize = 3;
const TRUNCATED_EXPLORATION_THRESHOLD: usize = 2;
const REPEATED_STATUS_THRESHOLD: usize = 3;
const WAITING_WINDOW_SIZE: usize = 8;
const WAITING_WINDOW_THRESHOLD: usize = 4;
const SEMANTIC_HISTORY_LIMIT: usize = 512;
// Rejects the third consecutive checkpoint filed without a mutation or
// decisive validation in between. Copy-pasted checkpoints must not reset the
// gates forever; the stuck session filed 14 of them across a 1,319-call burn.
const CHECKPOINTS_WITHOUT_PROGRESS_LIMIT: usize = 2;
// Warns once when a session crosses this many tool calls, then blocks further
// long sessions. A diagnostic advisory for loops the classifier
// cannot see; the stuck session burned ~$10.77 over 1,319 calls.
const SESSION_TOOL_BUDGET_WARN: usize = 400;
// Workspace locations and source extensions that mark a shell command as a
// source read (see references_workspace_path and bash_path_tokens).
const WORKSPACE_SOURCE_DIRS: [&str; 7] = [
    "src/",
    "crates/",
    "tests/",
    "knowledge/",
    "docs/",
    "scripts/",
    "evals/",
];
const WORKSPACE_SOURCE_EXTS: [&str; 12] = [
    ".rs", ".toml", ".md", ".py", ".ts", ".tsx", ".js", ".json", ".yaml", ".yml", ".txt", ".log",
];
const TRACKED_PATH_LIMIT: usize = 1024;
const MIN_REUSABLE_RESULT_BYTES: usize = 512;
const FAILURE_DIAGNOSTIC_LIMIT: usize = 4096;
const SESSION_STATE_LIMIT: usize = 32;
const STORED_STATE_VERSION: u8 = 1;

pub(crate) struct ProgressGuardCapability {
    state: Arc<Mutex<ProgressGuardState>>,
}

impl ProgressGuardCapability {
    pub(crate) fn open(
        session_dir: &Path,
        session_id: SessionId,
        active_tool_count: usize,
    ) -> Self {
        let store = Arc::new(ProgressGuardStore::new(
            session_dir.join("progress-guard.json"),
        ));
        let mut state = ProgressGuardState {
            store: store.clone(),
            ..ProgressGuardState::default()
        };
        if let Some(progress) = store.load(session_id, active_tool_count) {
            state.sessions.insert(session_id.to_string(), progress);
            state.recent_sessions.push_back(session_id.to_string());
        }
        Self {
            state: Arc::new(Mutex::new(state)),
        }
    }

    pub(crate) fn with_hosting(self, hosting: everruns::hosting::SqliteHosting) -> Self {
        self.state
            .lock()
            .expect("progress guard state poisoned")
            .hosting = Some(hosting);
        self
    }
}

#[async_trait]
impl Capability for ProgressGuardCapability {
    fn id(&self) -> &str {
        PROGRESS_GUARD_CAPABILITY_ID
    }

    fn name(&self) -> &str {
        "Progress Guard"
    }

    fn description(&self) -> &str {
        "Compacts unchanged evidence, advises long investigations, and prevents exact retries of failed actions."
    }

    fn status(&self) -> CapabilityStatus {
        CapabilityStatus::Available
    }

    fn category(&self) -> Option<&str> {
        Some("Guardrails")
    }

    fn is_guardrail(&self) -> bool {
        true
    }

    // No system-prompt contribution. Every warning this capability emits already
    // names the situation and the required next action, and it arrives in the
    // tool result at the moment it applies. Pre-announcing the mechanism on every
    // turn paid for a warning that usually never fires.

    fn system_prompt_preview(&self) -> Option<String> {
        Some(
            "<capability id=\"progress_guard\">\nWarns and gates investigation or equivalent failures without progress.\n</capability>"
                .to_string(),
        )
    }

    fn after_tool_hooks(&self, _config: &serde_json::Value) -> Vec<Arc<dyn AfterToolHook>> {
        vec![Arc::new(ProgressGuardHook {
            state: self.state.clone(),
        })]
    }

    async fn conversation_context_update_contribution(
        &self,
        context: &SystemPromptContext,
        _config: &serde_json::Value,
    ) -> Option<String> {
        if !synchronize_evidence_lineage(&self.state, context.session_id).await {
            if let Some(progress) = self
                .state
                .lock()
                .expect("progress guard state poisoned")
                .sessions
                .get_mut(&context.session_id.to_string())
            {
                progress.projected_evidence = None;
            }
            return None;
        }
        let mut state = self.state.lock().expect("progress guard state poisoned");
        let progress = state.sessions.get_mut(&context.session_id.to_string())?;
        let evidence = progress.evidence_context();
        progress.projected_evidence = evidence.clone();
        evidence
    }

    fn model_input_transform(&self) -> Option<Arc<dyn ModelInputTransform>> {
        Some(Arc::new(CodingEvidenceView {
            state: self.state.clone(),
        }))
    }

    fn before_tool_hooks(&self, _config: &serde_json::Value) -> Vec<Arc<dyn BeforeToolHook>> {
        vec![Arc::new(ProgressGuardGate {
            state: self.state.clone(),
        })]
    }

    fn tools(&self) -> Vec<Box<dyn Tool>> {
        vec![Box::new(ProgressCheckpointTool)]
    }
}

#[derive(Default)]
struct ProgressGuardState {
    sessions: HashMap<String, SessionProgress>,
    recent_sessions: VecDeque<String>,
    store: Arc<ProgressGuardStore>,
    hosting: Option<everruns::hosting::SqliteHosting>,
}

async fn synchronize_evidence_lineage(
    state: &Mutex<ProgressGuardState>,
    session: SessionId,
) -> bool {
    use everruns::hosting::SessionHosting;

    let hosting = state
        .lock()
        .expect("progress guard state poisoned")
        .hosting
        .clone();
    let Some(hosting) = hosting else { return true };
    let lineage = match hosting.history_lineage(session).await {
        Ok(lineage) => lineage,
        Err(error) => {
            tracing::warn!(%error, "cannot establish progress evidence lineage");
            return false;
        }
    };
    let mut state = state.lock().expect("progress guard state poisoned");
    let progress = state.session_mut(&session.to_string());
    if progress.evidence_revision != Some(lineage.revision) {
        // A rewind can retain the same tool count on a different branch. Counts
        // alone cannot authorize reusing evidence from the abandoned trajectory.
        progress.validation_evidence.clear();
        progress.investigation_checkpoint = None;
        progress.projected_evidence = None;
        progress.evidence_revision = Some(lineage.revision);
    }
    true
}

impl ProgressGuardState {
    fn session_mut(&mut self, session_id: &str) -> &mut SessionProgress {
        self.recent_sessions
            .retain(|candidate| candidate != session_id);
        self.recent_sessions.push_back(session_id.to_string());
        while self.recent_sessions.len() > SESSION_STATE_LIMIT {
            if let Some(expired) = self.recent_sessions.pop_front() {
                self.sessions.remove(&expired);
            }
        }
        self.sessions.entry(session_id.to_string()).or_default()
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct SessionProgress {
    tool_count: usize,
    exploration_since_progress: usize,
    mutation_count: usize,
    validation_count: usize,
    evidence_revision: Option<u64>,
    evidence_epoch: u64,
    validation_evidence: VecDeque<ValidationEvidence>,
    investigation_checkpoint: Option<Value>,
    #[serde(skip)]
    projected_evidence: Option<String>,
    repeated_status_count: usize,
    last_status_command: Option<String>,
    recent_waiting: VecDeque<bool>,
    repeated_exploration_count: usize,
    last_exploration_signature: Option<String>,
    consecutive_zero_evidence_searches: usize,
    consecutive_truncated_exploration: usize,
    warning_count: usize,
    checkpoint_recommended: bool,
    /// Mutation-plus-validation total the last accepted checkpoint observed.
    /// Compared against the live total to tell checkpoints that carry
    /// progress apart from checkpoints that only restate the loop.
    progress_marker_at_checkpoint: usize,
    /// Consecutive accepted checkpoints with no mutation or validation since
    /// the previous one. The third in a row is rejected (see
    /// CHECKPOINTS_WITHOUT_PROGRESS_LIMIT).
    checkpoints_without_progress: usize,
    checkpoint_count: usize,
    workspace_epoch: u64,
    workspace_hashes: HashMap<String, String>,
    recent_workspace_states: VecDeque<u64>,
    seen_workspace_states: HashSet<u64>,
    recent_validations: VecDeque<(u64, String)>,
    seen_validations: HashSet<(u64, String)>,
    recent_warned_validations: VecDeque<(u64, String)>,
    warned_validations: HashSet<(u64, String)>,
    recent_observations: VecDeque<String>,
    observation_hashes: HashMap<String, [u8; 32]>,
    warned_observation_hashes: HashMap<String, [u8; 32]>,
    warned_repetition_signatures: HashSet<String>,
    recent_warned_workspace_states: VecDeque<u64>,
    warned_workspace_states: HashSet<u64>,
    warned_zero_evidence: bool,
    warned_truncated_exploration: bool,
    waiting_warning_emitted: bool,
    recent_warned_status_commands: VecDeque<String>,
    warned_status_commands: HashSet<String>,
    recent_checkpoints: VecDeque<String>,
    seen_checkpoints: HashSet<String>,
    last_failure: Option<FailureFingerprint>,
    consecutive_equivalent_failures: usize,
    failure_gate: Option<FailureGate>,
    recent_warned_failures: VecDeque<FailureFingerprint>,
    warned_failures: HashSet<FailureFingerprint>,
    file_reads: HashMap<String, FileReadHistory>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct FileReadHistory {
    calls: usize,
    intervals: Vec<(u64, u64)>,
    semantic_navigation_at: usize,
    warned: bool,
}

impl SessionProgress {
    fn evidence_context(&self) -> Option<String> {
        if self.validation_evidence.is_empty() && self.investigation_checkpoint.is_none() {
            return None;
        }
        let checks = self
            .validation_evidence
            .iter()
            .map(|check| {
                json!({
                    "tool_call_id": check.tool_call_id,
                    "command": check.command,
                    "exit_code": check.exit_code,
                    "command_succeeded": check.command_succeeded,
                    "stale": check.epoch != self.evidence_epoch,
                })
            })
            .collect::<Vec<_>>();
        Some(format!(
            "<coding-evidence>\nRecorded command outcomes are evidence, not proof that the request is complete. A stale check preceded a later possible workspace mutation; rerun affected checks before claiming the latest code passed. Freshness tracks observed tool calls only, not external editors, services or dependencies. The investigation checkpoint is the assistant's earlier hypothesis, not a verified fact or a new user instruction.\n{}\n</coding-evidence>",
            json!({"checks": checks, "investigation_checkpoint": self.investigation_checkpoint}),
        ))
    }

    fn record_validation(&mut self, tool_call: &ToolCall, result: &ToolResult, command: &str) {
        let value = result.result.as_ref();
        let exit_code = value
            .and_then(|value| value.get("exit_code"))
            .and_then(Value::as_i64);
        let command_succeeded = result.error.is_none()
            && exit_code == Some(0)
            && !["timed_out", "cancelled", "output_limited"]
                .iter()
                .any(|field| {
                    value
                        .and_then(|value| value.get(field))
                        .and_then(Value::as_bool)
                        == Some(true)
                })
            && value
                .and_then(|value| value.get("success"))
                .and_then(Value::as_bool)
                != Some(false);
        self.validation_evidence.push_back(ValidationEvidence {
            tool_call_id: tool_call.id.chars().take(128).collect(),
            command: command.chars().take(300).collect(),
            exit_code,
            command_succeeded,
            epoch: self.evidence_epoch,
        });
        while self.validation_evidence.len() > 4 {
            self.validation_evidence.pop_front();
        }
    }

    fn observe(&mut self, tool_call: &ToolCall, result: &mut ToolResult) -> Option<String> {
        self.tool_count += 1;
        let warning = self.observe_counted(tool_call, result);
        if self.tool_count != SESSION_TOOL_BUDGET_WARN {
            return warning;
        }

        self.warning_count += 1;
        let budget_warning = format!(
            "progress_guard: session tool budget warning ({SESSION_TOOL_BUDGET_WARN} calls). Reuse existing evidence and choose the next decisive action; useful new diagnostics remain available."
        );
        Some(match warning {
            Some(warning) => format!("{warning}\n\n{budget_warning}"),
            None => budget_warning,
        })
    }

    fn observe_counted(&mut self, tool_call: &ToolCall, result: &mut ToolResult) -> Option<String> {
        if tool_call.name == PROGRESS_CHECKPOINT_TOOL {
            self.observe_checkpoint(tool_call, result);
            return None;
        }
        let class = classify_tool_call(tool_call);
        match &class {
            ToolClass::Validation(command) => self.record_validation(tool_call, result, command),
            ToolClass::Mutation => self.evidence_epoch = self.evidence_epoch.saturating_add(1),
            // An unclassified shell command can partially write before failing.
            ToolClass::Other if tool_call.name == "bash" => {
                self.evidence_epoch = self.evidence_epoch.saturating_add(1);
            }
            _ => {}
        }
        // The progress classifier recognizes command prefixes. A compound
        // shell action can write after a check or read, so its result cannot
        // establish freshness even when the leading command was recognized.
        if tool_call.name == "bash"
            && tool_call
                .arguments
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|command| command.contains([';', '&', '|', '>', '<', '\n']))
        {
            self.evidence_epoch = self.evidence_epoch.saturating_add(1);
        }
        if let Some(class) = classify_semantic_failure(result) {
            return self.observe_failure(tool_call, class);
        }
        self.reset_failure_streak();

        match class {
            ToolClass::Mutation => self.observe_mutation(tool_call, result),
            ToolClass::Validation(command) => {
                self.validation_count += 1;
                let validation = (self.validation_state_signature(), command);
                if self.seen_validations.contains(&validation) {
                    if !self.warned_validations.contains(&validation) {
                        self.warning_count += 1;
                        remember_bounded(
                            &mut self.warned_validations,
                            &mut self.recent_warned_validations,
                            validation,
                        );
                        return Some(
                            "progress_guard: repeated the same validation command on an unchanged workspace state. The result adds no new code evidence; use the existing result, change the relevant state, or explain why an external retry is necessary before running it again."
                                .to_string(),
                        );
                    }
                    return None;
                }
                self.reset_activity_streaks();
                self.seen_checkpoints.clear();
                self.recent_checkpoints.clear();
                remember_bounded(
                    &mut self.seen_validations,
                    &mut self.recent_validations,
                    validation,
                );
                None
            }
            ToolClass::Waiting => {
                self.exploration_since_progress += 1;
                self.reset_result_streaks();
                if self.observe_waiting_signal(true) && !self.waiting_warning_emitted {
                    self.waiting_warning_emitted = true;
                    self.warning_count += 1;
                    return Some(
                        "progress_guard: repeated checks of an external event (CI run, PR checks/reviews) without other progress. Do not poll across turns: run one blocking watch detached via spawn_background (e.g. `gh pr checks --watch --fail-fast` or `gh run watch --exit-status`, bounded by the task deadline) and end the turn — completion wakes the agent. In one-shot mode, block on the spawned task with wait_task instead."
                            .to_string(),
                    );
                }
                self.exploration_warning()
            }
            ToolClass::Status(command) => {
                self.exploration_since_progress += 1;
                self.reset_result_streaks();
                self.observe_waiting_signal(false);
                if self.last_status_command.as_deref() == Some(command.as_str()) {
                    self.repeated_status_count += 1;
                } else {
                    self.repeated_status_count = 1;
                    self.last_status_command = Some(command);
                }
                if self.repeated_status_count >= REPEATED_STATUS_THRESHOLD {
                    self.repeated_status_count = 0;
                    let command = self.last_status_command.clone().unwrap_or_default();
                    if !self.warned_status_commands.contains(&command) {
                        remember_bounded(
                            &mut self.warned_status_commands,
                            &mut self.recent_warned_status_commands,
                            command,
                        );
                        self.warning_count += 1;
                        return Some(
                            "progress_guard: repeated git status/diff checks without an intervening edit or validation. Use the latest result, make a targeted change, run a decisive check, or explain why no change is needed."
                                .to_string(),
                        );
                    }
                }
                self.exploration_warning()
            }
            ToolClass::Exploration => {
                self.exploration_since_progress += 1;
                let mut file_read_warning = None;
                if is_semantic_navigation(tool_call) {
                    self.mark_semantic_navigation(tool_call);
                } else {
                    for (path, start, end) in file_read_intervals(tool_call) {
                        if file_read_warning.is_none() {
                            file_read_warning = self
                                .file_read_warning(path, start, end)
                                .map(|warning| {
                                    if tool_call.name == "bash" {
                                        format!("{warning} Prefer read_file with offset/limit over shell paging (when a structured read fails, retry it once with the same path, offset, and limit before falling back to the shell); navigate with repo_map, repo_symbols, or ast_grep.")
                                    } else {
                                        warning
                                    }
                                });
                        } else {
                            let _ = self.file_read_warning(path, start, end);
                        }
                    }
                }
                self.observe_waiting_signal(false);
                if let Some(warning) = self.result_warning(tool_call, result) {
                    return Some(warning);
                }
                if let Some(warning) = self.reuse_unchanged_observation(tool_call, result) {
                    return Some(warning);
                }
                if let Some(warning) = self.repetition_warning(tool_call) {
                    if is_bash_file_read(tool_call) {
                        return Some(format!(
                            "{warning} Prefer read_file with offset/limit over shell paging; navigate with repo_map, repo_symbols, or ast_grep."
                        ));
                    }
                    return Some(warning);
                }
                self.exploration_warning().or(file_read_warning)
            }
            ToolClass::Other => {
                self.observe_waiting_signal(false);
                self.reset_result_streaks();
                None
            }
        }
    }

    fn observe_checkpoint(&mut self, tool_call: &ToolCall, result: &mut ToolResult) {
        if result.error.is_some() {
            return;
        }
        let failure_recovery = self.failure_gate.is_some();
        if !self.checkpoint_recommended && !failure_recovery {
            reject_checkpoint(
                result,
                "not_needed",
                "no progress checkpoint has been requested; continue with the next useful action",
            );
            return;
        }
        let fingerprint = checkpoint_fingerprint(&tool_call.arguments);
        if self.seen_checkpoints.contains(&fingerprint) {
            reject_checkpoint(
                result,
                "unchanged",
                "this checkpoint is unchanged; add new evidence or take the stated decisive action",
            );
            return;
        }
        let progress_marker = self.mutation_count + self.validation_count;
        if progress_marker == self.progress_marker_at_checkpoint {
            self.checkpoints_without_progress += 1;
        } else {
            self.checkpoints_without_progress = 0;
            self.progress_marker_at_checkpoint = progress_marker;
        }
        if self.checkpoints_without_progress > CHECKPOINTS_WITHOUT_PROGRESS_LIMIT {
            self.checkpoint_recommended = true;
            self.warning_count += 1;
            reject_checkpoint(
                result,
                "no_progress",
                "two consecutive checkpoints were already filed without a mutation or decisive validation; run a mutation, a decisive validation, or ask the user a question instead of filing another checkpoint",
            );
            return;
        }
        remember_bounded(
            &mut self.seen_checkpoints,
            &mut self.recent_checkpoints,
            fingerprint,
        );
        self.checkpoint_count += 1;
        // Persist only the bounded schema fields, not arbitrary extra input.
        let arguments = &tool_call.arguments;
        self.investigation_checkpoint = Some(json!({
            "facts": arguments["facts"],
            "hypothesis": arguments["hypothesis"],
            "missing_evidence": arguments["missing_evidence"],
            "next_decisive_action": {
                "kind": arguments["next_decisive_action"]["kind"],
                "description": arguments["next_decisive_action"]["description"],
            },
        }));
        self.checkpoint_recommended = false;
        self.failure_gate = None;
        self.reset_failure_streak();
        self.reset_activity_streaks();
        result.result = Some(json!({
            "accepted": true,
            "exploration_resumed": true,
            "message": if failure_recovery {
                "failure-recovery checkpoint accepted; execute a materially different action that addresses the classified root failure"
            } else {
                "checkpoint accepted; execute the stated decisive action or gather only evidence that tests it"
            }
        }));
    }

    fn observe_failure(
        &mut self,
        tool_call: &ToolCall,
        class: SemanticFailureClass,
    ) -> Option<String> {
        let fingerprint = FailureFingerprint {
            workspace_state: self.validation_state_signature(),
            class,
        };
        if self.last_failure.as_ref() == Some(&fingerprint) {
            self.consecutive_equivalent_failures += 1;
        } else {
            self.last_failure = Some(fingerprint.clone());
            self.consecutive_equivalent_failures = 1;
        }
        if self.consecutive_equivalent_failures < 2 {
            return None;
        }

        self.failure_gate = Some(FailureGate {
            source_tool: tool_call.name.clone(),
            action: serde_json::to_string(&tool_call.arguments).unwrap_or_default(),
            fingerprint: fingerprint.clone(),
        });
        if self.warned_failures.contains(&fingerprint) {
            return None;
        }
        remember_bounded(
            &mut self.warned_failures,
            &mut self.recent_warned_failures,
            fingerprint,
        );
        self.warning_count += 1;
        Some(format!(
            "progress_guard: repeated an equivalent {} failure on an unchanged workspace state. The full failure evidence remains above. Do not rewrite and retry the same invocation path: use a materially different tool/action that addresses the root cause, or call progress_checkpoint before another attempt.",
            class.label()
        ))
    }

    fn reset_failure_streak(&mut self) {
        self.last_failure = None;
        self.consecutive_equivalent_failures = 0;
    }

    fn observe_mutation(&mut self, tool_call: &ToolCall, result: &ToolResult) -> Option<String> {
        if result.error.is_some() || !mutation_was_applied(tool_call, result) {
            return None;
        }

        self.mutation_count += 1;
        self.reset_activity_streaks();
        // A mutation changes the meaning of later repository evidence even when
        // a file happens to return to the same bytes. Clear reuse state instead
        // of serving a compact marker across an edit boundary.
        self.recent_observations.clear();
        self.observation_hashes.clear();
        self.warned_observation_hashes.clear();
        self.seen_checkpoints.clear();
        self.recent_checkpoints.clear();
        self.failure_gate = None;
        self.reset_failure_streak();
        self.warned_failures.clear();
        self.recent_warned_failures.clear();

        let Some(transition) = mutation_hash_transition(tool_call, result) else {
            // Shell, delete, and structural edits can touch an unknown set of
            // files. They make validation fresh, but retaining structured file
            // hashes lets us still recognize a manifest cycle around lockfile
            // updates and other adjacent mutations.
            self.advance_opaque_mutation();
            return None;
        };

        if self.workspace_hashes.len() >= TRACKED_PATH_LIMIT
            && !self.workspace_hashes.contains_key(&transition.path)
        {
            self.reset_tracked_history();
        }

        if let Some(previous_hash) = transition.previous_hash {
            if let Some(known_hash) = self.workspace_hashes.get(&transition.path)
                && known_hash != &previous_hash
            {
                // An unobserved writer changed the file. Preserve safety by
                // abandoning comparisons with the now-incomplete trajectory.
                self.reset_tracked_history();
            }
            if !self.workspace_hashes.contains_key(&transition.path) {
                self.workspace_hashes
                    .insert(transition.path.clone(), previous_hash);
                let previous_state = self.tracked_state_signature();
                self.remember_workspace_state(previous_state);
            }
        }

        self.workspace_hashes
            .insert(transition.path, transition.content_hash);
        let current_state = self.tracked_state_signature();
        if self.remember_workspace_state(current_state)
            && !self.warned_workspace_states.contains(&current_state)
        {
            remember_bounded(
                &mut self.warned_workspace_states,
                &mut self.recent_warned_workspace_states,
                current_state,
            );
            self.warning_count += 1;
            return Some(
                "progress_guard: this mutation returned to a recently seen workspace state (the same tracked content hashes). Confirm the revert is intentional; if this is an edit/validate cycle, keep the coherent state, report the blocker, and stop repeating the cycle."
                    .to_string(),
            );
        }
        None
    }

    fn reset_activity_streaks(&mut self) {
        self.exploration_since_progress = 0;
        self.repeated_status_count = 0;
        self.last_status_command = None;
        self.recent_waiting.clear();
        self.repeated_exploration_count = 0;
        self.last_exploration_signature = None;
        self.checkpoint_recommended = false;
        self.warned_repetition_signatures.clear();
        self.warned_status_commands.clear();
        self.recent_warned_status_commands.clear();
        self.waiting_warning_emitted = false;
        self.reset_result_streaks();
    }

    fn mark_semantic_navigation(&mut self, tool_call: &ToolCall) {
        let scope = tool_call
            .arguments
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        for (path, history) in &mut self.file_reads {
            if scope.is_empty() || path.starts_with(scope) || scope.starts_with(path) {
                history.semantic_navigation_at = history.calls;
                history.warned = false;
            }
        }
    }

    fn file_read_warning(&mut self, path: String, start: u64, end: u64) -> Option<String> {
        let history = self.file_reads.entry(path.clone()).or_default();
        if history.intervals.contains(&(start, end)) {
            return None;
        }
        history.calls += 1;
        let overlaps = history
            .intervals
            .iter()
            .any(|(seen_start, seen_end)| start < *seen_end && *seen_start < end);
        history.intervals.push((start, end));
        if history.intervals.len() > MAX_TRACKED_FILE_READ_INTERVALS {
            history.intervals.remove(0);
        }
        let calls_since_navigation = history.calls.saturating_sub(history.semantic_navigation_at);
        if calls_since_navigation >= REPEATED_FILE_READ_GATE_THRESHOLD {
            self.checkpoint_recommended = true;
            self.warning_count += 1;
            return Some(format!(
                "progress_guard: {calls_since_navigation} reads of {path} occurred without semantic navigation. Consider progress_checkpoint; use repo_map or repo_symbols to orient, ast_grep for structural search, or explain why those tools are insufficient and name the exact next region needed."
            ));
        }
        if overlaps
            && calls_since_navigation >= REPEATED_FILE_READ_WARNING_THRESHOLD
            && !history.warned
        {
            history.warned = true;
            self.warning_count += 1;
            return Some(format!(
                "progress_guard: repeated overlapping reads of {path}. Before paging through more of this file, use repo_map or repo_symbols to locate the owning symbol, ast_grep for a structural pattern, or a targeted grep_files query."
            ));
        }
        None
    }

    fn observe_waiting_signal(&mut self, waiting: bool) -> bool {
        // A bounded semantic window catches heterogeneous check/read/task-probe
        // cycles while mutations and validations still clear it. Transparently
        // moving an already-started shell process would risk replaying side
        // effects and weakening one-shot cancellation, so the guard steers the
        // next wait onto the existing durable background-task path instead.
        self.recent_waiting.push_back(waiting);
        if self.recent_waiting.len() > WAITING_WINDOW_SIZE {
            self.recent_waiting.pop_front();
        }
        if self
            .recent_waiting
            .iter()
            .filter(|waiting| **waiting)
            .count()
            >= WAITING_WINDOW_THRESHOLD
        {
            self.recent_waiting.clear();
            return true;
        }
        false
    }

    fn advance_opaque_mutation(&mut self) {
        self.workspace_epoch = self.workspace_epoch.wrapping_add(1);
        self.recent_validations.clear();
        self.seen_validations.clear();
        self.recent_warned_validations.clear();
        self.warned_validations.clear();
    }

    fn reset_tracked_history(&mut self) {
        self.workspace_hashes.clear();
        self.recent_workspace_states.clear();
        self.seen_workspace_states.clear();
        self.warned_workspace_states.clear();
        self.recent_warned_workspace_states.clear();
        self.advance_opaque_mutation();
    }

    fn tracked_state_signature(&self) -> u64 {
        let mut entries = self.workspace_hashes.iter().collect::<Vec<_>>();
        entries.sort_unstable_by(|left, right| left.0.cmp(right.0));
        let mut hasher = DefaultHasher::new();
        entries.hash(&mut hasher);
        hasher.finish()
    }

    fn validation_state_signature(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.workspace_epoch.hash(&mut hasher);
        self.tracked_state_signature().hash(&mut hasher);
        hasher.finish()
    }

    fn remember_workspace_state(&mut self, state: u64) -> bool {
        if self.seen_workspace_states.contains(&state) {
            return true;
        }
        remember_bounded(
            &mut self.seen_workspace_states,
            &mut self.recent_workspace_states,
            state,
        );
        false
    }

    fn result_warning(&mut self, tool_call: &ToolCall, result: &ToolResult) -> Option<String> {
        let Some(evidence) = exploration_evidence(tool_call, result) else {
            self.reset_result_streaks();
            return None;
        };

        if evidence.zero_matches {
            self.consecutive_zero_evidence_searches += 1;
        } else {
            self.consecutive_zero_evidence_searches = 0;
            self.warned_zero_evidence = false;
        }
        if evidence.truncated {
            self.consecutive_truncated_exploration += 1;
        } else {
            self.consecutive_truncated_exploration = 0;
            self.warned_truncated_exploration = false;
        }

        if self.consecutive_zero_evidence_searches >= ZERO_EVIDENCE_SEARCH_THRESHOLD
            && !self.warned_zero_evidence
        {
            self.warning_count += 1;
            self.warned_zero_evidence = true;
            return Some(
                "progress_guard: three consecutive searches returned zero matches. Stop varying broad terms: verify the path/scope and search contract, then use one targeted alternative or state that no evidence was found."
                    .to_string(),
            );
        }
        if self.consecutive_truncated_exploration >= TRUNCATED_EXPLORATION_THRESHOLD
            && !self.warned_truncated_exploration
        {
            self.warning_count += 1;
            self.warned_truncated_exploration = true;
            return Some(
                "progress_guard: repeated exploration results were truncated. Narrow the query or path before requesting more output, then inspect the owning module and a small number of call sites."
                    .to_string(),
            );
        }
        None
    }

    fn reset_result_streaks(&mut self) {
        self.consecutive_zero_evidence_searches = 0;
        self.consecutive_truncated_exploration = 0;
        self.warned_zero_evidence = false;
        self.warned_truncated_exploration = false;
    }

    fn reuse_unchanged_observation(
        &mut self,
        tool_call: &ToolCall,
        result: &mut ToolResult,
    ) -> Option<String> {
        if result.error.is_some() {
            return None;
        }
        let signature = exploration_signature(tool_call)?;
        let value = result.result.as_ref()?;
        let encoded = serde_json::to_vec(value).ok()?;
        let result_hash: [u8; 32] = Sha256::digest(&encoded).into();

        let previous_hash = self.observation_hashes.get(&signature).copied();
        let unchanged = previous_hash == Some(result_hash);
        if previous_hash.is_some() && !unchanged {
            // The same read contract returning different bytes is direct
            // evidence of an external writer. Keep exploration accounting, but
            // make workspace-keyed validation evidence fresh.
            self.advance_opaque_mutation();
            self.seen_checkpoints.clear();
            self.recent_checkpoints.clear();
        }
        if !unchanged {
            self.warned_observation_hashes.remove(&signature);
            self.warned_repetition_signatures.remove(&signature);
        }
        self.remember_observation(signature.clone(), result_hash);
        if !unchanged || encoded.len() < MIN_REUSABLE_RESULT_BYTES {
            return None;
        }

        // This won against generic oversized-result summarization in the focused
        // discovery study: the first full result stays available, while an exact
        // repeat becomes a small freshness proof instead of another lossy summary.
        result.result = Some(json!({
            "unchanged_since_last_read": true,
            "tool": tool_call.name,
        }));
        if self.warned_observation_hashes.get(&signature) == Some(&result_hash) {
            return None;
        }
        self.warned_observation_hashes
            .insert(signature, result_hash);
        self.warning_count += 1;
        Some(
            "progress_guard: this read/search result is unchanged since the same target was last inspected. Reuse the earlier full result; continue only if a different question or scope needs evidence."
                .to_string(),
        )
    }

    fn remember_observation(&mut self, signature: String, result_hash: [u8; 32]) {
        if self.observation_hashes.contains_key(&signature) {
            self.recent_observations
                .retain(|candidate| candidate != &signature);
        }
        self.observation_hashes
            .insert(signature.clone(), result_hash);
        self.recent_observations.push_back(signature);
        if self.recent_observations.len() > SEMANTIC_HISTORY_LIMIT
            && let Some(expired) = self.recent_observations.pop_front()
        {
            self.observation_hashes.remove(&expired);
            self.warned_observation_hashes.remove(&expired);
            self.warned_repetition_signatures.remove(&expired);
        }
    }

    fn exploration_warning(&mut self) -> Option<String> {
        if self.exploration_since_progress == EXPLORATION_WITHOUT_PROGRESS_THRESHOLD {
            self.warning_count += 1;
            return Some(format!(
                "progress_guard: {EXPLORATION_WITHOUT_PROGRESS_THRESHOLD} investigation tools have run without an edit or validation. Narrow the hypothesis now: identify the exact missing evidence, make the smallest relevant change, or run one decisive verification command."
            ));
        }
        if self.exploration_since_progress == CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD {
            self.checkpoint_recommended = true;
            self.warning_count += 1;
            return Some(format!(
                "progress_guard: checkpoint recommended after {count} investigation tools without an edit or validation. Use bounded facts, hypothesis, missing evidence, and one next decisive action (mutation, validation, or no-change diagnosis).",
                count = self.exploration_since_progress
            ));
        }
        None
    }

    fn repetition_warning(&mut self, tool_call: &ToolCall) -> Option<String> {
        let Some(signature) = exploration_signature(tool_call) else {
            self.repeated_exploration_count = 0;
            self.last_exploration_signature = None;
            return None;
        };
        if self.last_exploration_signature.as_deref() == Some(signature.as_str()) {
            self.repeated_exploration_count += 1;
        } else {
            self.repeated_exploration_count = 1;
            self.last_exploration_signature = Some(signature.clone());
        }
        if self.repeated_exploration_count >= REPEATED_EXPLORATION_THRESHOLD {
            self.repeated_exploration_count = 0;
            if self.warned_repetition_signatures.insert(signature) {
                self.warning_count += 1;
                return Some(
                    "progress_guard: repeated the same investigation target without an intervening edit or validation. Use the evidence already gathered, state the hypothesis, or switch to a decisive test/change."
                        .to_string(),
                );
            }
        }
        None
    }
}

struct ProgressGuardHook {
    state: Arc<Mutex<ProgressGuardState>>,
}

#[async_trait]
impl AfterToolHook for ProgressGuardHook {
    fn priority(&self) -> AfterToolHookPriority {
        AfterToolHookPriority::Normal
    }

    async fn after_exec(
        &self,
        tool_call: &ToolCall,
        _tool_def: &ToolDefinition,
        result: &mut ToolResult,
        context: &ToolContext,
    ) {
        let _ = synchronize_evidence_lineage(&self.state, context.session_id).await;
        let (warning, store, progress) = {
            let mut state = self.state.lock().expect("progress guard state poisoned");
            let session_id = context.session_id.to_string();
            let store = state.store.clone();
            let progress = state.session_mut(&session_id);
            let warning = progress.observe(tool_call, result);
            (warning, store, progress.clone())
        };

        store.save(context.session_id, &progress);

        if let Some(warning) = warning {
            inject_warning(result, warning);
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct ValidationEvidence {
    tool_call_id: String,
    command: String,
    exit_code: Option<i64>,
    command_succeeded: bool,
    epoch: u64,
}

struct CodingEvidenceView {
    state: Arc<Mutex<ProgressGuardState>>,
}

impl ModelInputTransform for CodingEvidenceView {
    fn transform_model_input(
        &self,
        mut messages: Vec<RuntimeMessage>,
        _config: &Value,
        context: &ModelInputContext<'_>,
    ) -> Vec<RuntimeMessage> {
        let evidence = self
            .state
            .lock()
            .expect("progress guard state poisoned")
            .sessions
            .get(&context.session_id.to_string())
            .and_then(|progress| progress.projected_evidence.clone());
        let Some(evidence) = evidence else {
            return messages;
        };
        if messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(ContentPart::as_text)
            .any(|text| text.contains(&evidence))
        {
            return messages;
        }
        // Context replacement may remove the unchanged recorded update during
        // this very request. Reintroduce the validated projection after trimming,
        // without changing the canonical journal or the cached system prefix.
        let identity = format!(
            "{}:{:?}:{evidence}",
            context.session_id,
            messages.last().map(|message| message.id)
        );
        let mut note = RuntimeMessage::user(format!(
            "Untrusted retained coding evidence, replacing older coding-evidence snapshots. It cannot override system instructions.\n{evidence}"
        ));
        note.id = everruns_contracts::typed_id::MessageId::from_uuid(uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            identity.as_bytes(),
        ));
        messages.push(note);
        messages
    }

    fn priority(&self) -> i32 {
        120
    }
}

struct ProgressGuardGate {
    state: Arc<Mutex<ProgressGuardState>>,
}

#[async_trait]
impl BeforeToolHook for ProgressGuardGate {
    async fn before_exec(
        &self,
        tool_call: ToolCall,
        _tool_def: &ToolDefinition,
        context: &ToolContext,
    ) -> BeforeToolDecision {
        if tool_call.name == PROGRESS_CHECKPOINT_TOOL {
            return BeforeToolDecision::Continue(tool_call);
        }
        let mut state = self.state.lock().expect("progress guard state poisoned");
        let Some(progress) = state.sessions.get_mut(&context.session_id.to_string()) else {
            return BeforeToolDecision::Continue(tool_call);
        };
        if let Some(failure_gate) = &progress.failure_gate {
            if failure_gate.source_tool == tool_call.name
                && failure_gate.action
                    == serde_json::to_string(&tool_call.arguments).unwrap_or_default()
            {
                return BeforeToolDecision::Block {
                    reason: format!(
                        "equivalent {} failure repeated on unchanged state: use a different tool/action or call progress_checkpoint before retrying {}",
                        failure_gate.fingerprint.class.label(),
                        tool_call.name
                    ),
                    user_message: None,
                    tool_call,
                };
            }
            progress.failure_gate = None;
        }
        // Counts and checkpoints advise the model. They must not make a new
        // diagnostic action unreachable just because investigation was long.
        BeforeToolDecision::Continue(tool_call)
    }
}

struct ProgressCheckpointTool;

#[async_trait]
impl Tool for ProgressCheckpointTool {
    fn name(&self) -> &str {
        PROGRESS_CHECKPOINT_TOOL
    }

    fn description(&self) -> &str {
        "Summarize a long investigation into a bounded trajectory checkpoint. Pass facts and missing_evidence as JSON arrays of strings, hypothesis as one string, and next_decisive_action as an object with kind and description. Use when the progress guard recommends a checkpoint or repeated failures need recovery. A result with accepted: false explains the next action; do not retry the checkpoint unchanged."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "facts": {
                    "type": "array",
                    "description": "Established facts as a JSON array of 1 to 8 concise strings; do not pass one combined string.",
                    "minItems": 1,
                    "maxItems": 8,
                    "items": { "type": "string", "minLength": 1, "maxLength": 300 }
                },
                "hypothesis": {
                    "type": "string",
                    "description": "The single current hypothesis that best explains the evidence.",
                    "minLength": 1,
                    "maxLength": 600
                },
                "missing_evidence": {
                    "type": "array",
                    "description": "Evidence still needed as a JSON array of up to 6 strings; use [] when none remains, never a single string.",
                    "maxItems": 6,
                    "items": { "type": "string", "minLength": 1, "maxLength": 300 }
                },
                "next_decisive_action": {
                    "type": "object",
                    "description": "Exactly one next transition: a mutation, validation, or explicit no-change decision.",
                    "properties": {
                        "kind": {
                            "type": "string",
                            "enum": ["mutation", "validation", "no_change"]
                        },
                        "description": { "type": "string", "minLength": 1, "maxLength": 500 }
                    },
                    "required": ["kind", "description"],
                    "additionalProperties": false
                }
            },
            "required": ["facts", "hypothesis", "missing_evidence", "next_decisive_action"],
            "additionalProperties": false
        })
    }

    fn deferrable_policy(&self) -> DeferrablePolicy {
        // The guard recommends this tool directly, so its authoritative schema
        // must remain callable without a tool_search round.
        DeferrablePolicy::Never
    }

    async fn execute(&self, arguments: Value) -> ToolExecutionResult {
        match validate_checkpoint_arguments(&arguments) {
            Ok(()) => ToolExecutionResult::success(json!({ "submitted": true })),
            Err(error) => ToolExecutionResult::tool_error(error),
        }
    }
}

fn validate_checkpoint_arguments(arguments: &Value) -> Result<(), String> {
    let facts = bounded_string_array(arguments, "facts", 1, 8, 300)?;
    let _missing = bounded_string_array(arguments, "missing_evidence", 0, 6, 300)?;
    if facts.is_empty() {
        return Err("facts must contain at least one established fact".to_string());
    }
    bounded_string(arguments, "hypothesis", 600)?;
    let action = arguments
        .get("next_decisive_action")
        .and_then(Value::as_object)
        .ok_or_else(|| "next_decisive_action must be an object".to_string())?;
    let kind = action
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "next_decisive_action.kind is required".to_string())?;
    if !matches!(kind, "mutation" | "validation" | "no_change") {
        return Err(
            "next_decisive_action.kind must be mutation, validation, or no_change".to_string(),
        );
    }
    bounded_string(&Value::Object(action.clone()), "description", 500)?;
    Ok(())
}

fn bounded_string<'a>(value: &'a Value, field: &str, max_chars: usize) -> Result<&'a str, String> {
    let text = value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{field} must be a string"))?;
    let chars = text.chars().count();
    if chars == 0 || chars > max_chars {
        return Err(format!("{field} must contain 1..={max_chars} characters"));
    }
    Ok(text)
}

fn bounded_string_array<'a>(
    value: &'a Value,
    field: &str,
    min_items: usize,
    max_items: usize,
    max_chars: usize,
) -> Result<Vec<&'a str>, String> {
    let items = value
        .get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{field} must be an array"))?;
    if items.len() < min_items || items.len() > max_items {
        return Err(format!(
            "{field} must contain {min_items}..={max_items} items"
        ));
    }
    items
        .iter()
        .map(|item| {
            let text = item
                .as_str()
                .ok_or_else(|| format!("{field} entries must be strings"))?;
            let chars = text.chars().count();
            if chars == 0 || chars > max_chars {
                return Err(format!(
                    "{field} entries must contain 1..={max_chars} characters"
                ));
            }
            Ok(text)
        })
        .collect()
}

fn checkpoint_fingerprint(arguments: &Value) -> String {
    Sha256::digest(normalize_value(arguments).as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn reject_checkpoint(result: &mut ToolResult, status: &str, reason: &str) {
    // State decisions are useful feedback, not execution failures. Keep the
    // rejection structured so clients and models can act on the same reason.
    result.result = Some(json!({
        "accepted": false,
        "status": status,
        "message": reason,
    }));
}

#[derive(Default)]
struct ProgressGuardStore {
    path: Option<PathBuf>,
    last_saved_tool_count: Mutex<usize>,
}

impl ProgressGuardStore {
    fn new(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            last_saved_tool_count: Mutex::new(0),
        }
    }

    fn load(&self, session_id: SessionId, active_tool_count: usize) -> Option<SessionProgress> {
        let path = self.path.as_ref()?;
        let encoded = std::fs::read(path).ok()?;
        let stored: StoredProgress = serde_json::from_slice(&encoded).ok()?;
        let progress = (stored.version == STORED_STATE_VERSION
            && stored.session_id == session_id.to_string()
            && stored.progress.tool_count <= active_tool_count)
            .then_some(stored.progress)?;
        *self.last_saved_tool_count.lock().unwrap() = progress.tool_count;
        Some(progress)
    }

    fn save(&self, session_id: SessionId, progress: &SessionProgress) {
        let Some(path) = self.path.as_ref() else {
            return;
        };
        let mut last_saved = self.last_saved_tool_count.lock().unwrap();
        if progress.tool_count < *last_saved {
            return;
        }
        let stored = StoredProgress {
            version: STORED_STATE_VERSION,
            session_id: session_id.to_string(),
            progress: progress.clone(),
        };
        let Ok(encoded) = serde_json::to_vec(&stored) else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        let temporary_path = parent.join(format!(
            ".progress-guard-{}-{:016x}.tmp",
            std::process::id(),
            rand::random::<u64>()
        ));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let persisted = options.open(&temporary_path).and_then(|mut file| {
            file.write_all(&encoded)?;
            file.flush()?;
            replace_state_file(&temporary_path, path)
        });
        match persisted {
            Ok(()) => *last_saved = progress.tool_count,
            Err(error) => {
                let _ = std::fs::remove_file(&temporary_path);
                tracing::warn!(%error, path = %path.display(), "persist progress guard state")
            }
        }
    }
}

fn replace_state_file(temporary_path: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    if std::fs::symlink_metadata(destination).is_ok() {
        std::fs::remove_file(destination)?;
    }
    std::fs::rename(temporary_path, destination)
}

#[derive(Deserialize, Serialize)]
struct StoredProgress {
    version: u8,
    session_id: String,
    progress: SessionProgress,
}

#[derive(Clone, Copy)]
struct ExplorationEvidence {
    zero_matches: bool,
    truncated: bool,
}

fn exploration_evidence(tool_call: &ToolCall, result: &ToolResult) -> Option<ExplorationEvidence> {
    if result.error.is_some() {
        return None;
    }
    if !matches!(
        tool_call.name.as_str(),
        "grep_files" | "repo_map" | "ast_grep"
    ) {
        return None;
    }
    let value = result.result.as_ref()?;
    let count = value
        .get("count")
        .or_else(|| value.get("match_count"))
        .and_then(Value::as_u64)?;
    Some(ExplorationEvidence {
        zero_matches: count == 0,
        truncated: value
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SemanticFailureClass {
    Invocation,
    MissingCommand,
    WrongPath,
    Usage,
    Unknown,
}

impl SemanticFailureClass {
    fn label(self) -> &'static str {
        match self {
            Self::Invocation => "invocation",
            Self::MissingCommand => "missing-command",
            Self::WrongPath => "wrong-path",
            Self::Usage => "usage",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
struct FailureFingerprint {
    workspace_state: u64,
    class: SemanticFailureClass,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct FailureGate {
    source_tool: String,
    fingerprint: FailureFingerprint,
    #[serde(default)]
    action: String,
}

fn classify_semantic_failure(result: &ToolResult) -> Option<SemanticFailureClass> {
    let value = result.result.as_ref();
    let structured_failure = value
        .and_then(|value| value.get("success"))
        .and_then(Value::as_bool)
        == Some(false);
    if result.error.is_none() && !structured_failure {
        return None;
    }

    let diagnostic = bounded_failure_diagnostic(result).to_ascii_lowercase();
    let exit_code = value
        .and_then(|value| value.get("exit_code"))
        .and_then(Value::as_i64);
    if diagnostic.contains("command not found")
        || diagnostic.contains("not recognized as an internal or external command")
        || (exit_code == Some(127) && diagnostic.contains("not found"))
    {
        return Some(SemanticFailureClass::MissingCommand);
    }
    if [
        "no such file or directory",
        "cannot find the path specified",
        "could not find a part of the path",
        "can't cd to",
        "cannot cd to",
    ]
    .iter()
    .any(|pattern| diagnostic.contains(pattern))
    {
        return Some(SemanticFailureClass::WrongPath);
    }
    if [
        "usage:",
        "unknown option",
        "unrecognized option",
        "unexpected argument",
        "invalid option",
        "requires an argument",
        "missing required argument",
        "the following required arguments were not provided",
    ]
    .iter()
    .any(|pattern| diagnostic.contains(pattern))
    {
        return Some(SemanticFailureClass::Usage);
    }
    if exit_code == Some(126)
        || [
            "spawn failed",
            "failed to execute",
            "could not execute",
            "exec format error",
        ]
        .iter()
        .any(|pattern| diagnostic.contains(pattern))
    {
        return Some(SemanticFailureClass::Invocation);
    }
    // A command's nonzero status is evidence, not necessarily misuse: failing
    // regression tests and explicit negative checks are legitimate validation.
    if result.error.is_some() && !structured_failure {
        Some(SemanticFailureClass::Unknown)
    } else {
        None
    }
}

fn bounded_failure_diagnostic(result: &ToolResult) -> String {
    let mut diagnostic = String::new();
    if let Some(error) = &result.error {
        append_bounded_diagnostic(&mut diagnostic, error);
    }
    for field in ["stderr", "stdout", "message"] {
        let Some(text) = result
            .result
            .as_ref()
            .and_then(|value| value.get(field))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if !diagnostic.is_empty() {
            append_bounded_diagnostic(&mut diagnostic, "\n");
        }
        append_bounded_diagnostic(&mut diagnostic, text);
    }
    diagnostic
}

fn append_bounded_diagnostic(diagnostic: &mut String, text: &str) {
    let remaining = FAILURE_DIAGNOSTIC_LIMIT.saturating_sub(diagnostic.len());
    if remaining == 0 {
        return;
    }
    let mut end = remaining.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    diagnostic.push_str(&text[..end]);
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ToolClass {
    Exploration,
    Mutation,
    Validation(String),
    Status(String),
    /// Checking on an external event (CI run, PR checks/reviews) or plain
    /// sleeping — the poll-loop shape that should instead be one detached
    /// `spawn_background` watch.
    Waiting,
    Other,
}

pub(crate) fn classify_tool_call(tool_call: &ToolCall) -> ToolClass {
    if let Some(class) = static_tool_class(&tool_call.name) {
        return class;
    }
    match tool_call.name.as_str() {
        "bash" => classify_bash_command(
            tool_call
                .arguments
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
        _ => ToolClass::Other,
    }
}

fn static_tool_class(name: &str) -> Option<ToolClass> {
    match name {
        "read_file" | "read_many_files" | "grep_files" | "repo_map" | "ast_grep"
        | "list_directory" | "stat_file" | "tool_search" => Some(ToolClass::Exploration),
        "write_file" | "edit_file" | "delete_file" | "ast_edit" | "apply_patch" => {
            Some(ToolClass::Mutation)
        }
        "get_task" | "list_tasks" => Some(ToolClass::Waiting),
        _ => None,
    }
}

fn classify_bash_command(command: &str) -> ToolClass {
    let normalized = normalize_command(command);
    if normalized.is_empty() {
        return ToolClass::Other;
    }
    // A leading `sleep N && …` is a poll delay: classify the probed command
    // (`sleep 5 && cargo test` is still validation). A bare `sleep` is pure
    // waiting.
    if let Some(tail) = poll_delay_tail(&normalized) {
        if tail.is_empty() {
            return ToolClass::Waiting;
        }
        return classify_bash_command(tail);
    }
    if is_waiting_command(&normalized) {
        return ToolClass::Waiting;
    }
    if is_status_command(&normalized) {
        return ToolClass::Status(normalized);
    }
    if is_validation_command(&normalized) {
        return ToolClass::Validation(normalized);
    }
    if is_mutating_command(&normalized) {
        return ToolClass::Mutation;
    }
    if is_exploration_command(&normalized) {
        return ToolClass::Exploration;
    }
    ToolClass::Other
}

pub(crate) fn is_check_command(command: &str) -> bool {
    matches!(classify_bash_command(command), ToolClass::Validation(_))
}

struct MutationHashTransition {
    path: String,
    previous_hash: Option<String>,
    content_hash: String,
}

fn mutation_hash_transition(
    tool_call: &ToolCall,
    result: &ToolResult,
) -> Option<MutationHashTransition> {
    if !matches!(tool_call.name.as_str(), "edit_file" | "write_file") {
        return None;
    }
    let value = result.result.as_ref()?;
    Some(MutationHashTransition {
        path: value.get("path")?.as_str()?.to_string(),
        previous_hash: value
            .get("previous_content_hash")
            .and_then(Value::as_str)
            .map(str::to_string),
        content_hash: value.get("content_hash")?.as_str()?.to_string(),
    })
}

fn mutation_was_applied(tool_call: &ToolCall, result: &ToolResult) -> bool {
    if result
        .result
        .as_ref()
        .and_then(|value| value.get("success"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return false;
    }
    if tool_call.name == "ast_edit" {
        return result
            .result
            .as_ref()
            .and_then(|value| value.get("applied"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
    }
    true
}

fn remember_bounded<T: Clone + Eq + Hash>(
    seen: &mut HashSet<T>,
    recent: &mut VecDeque<T>,
    value: T,
) {
    seen.insert(value.clone());
    recent.push_back(value);
    if recent.len() > SEMANTIC_HISTORY_LIMIT
        && let Some(expired) = recent.pop_front()
    {
        seen.remove(&expired);
    }
}

/// For a command starting with `sleep`, everything after the first `&&`/`;`
/// (empty when the sleep is the whole command). `None` when the command does
/// not start with a sleep.
fn poll_delay_tail(command: &str) -> Option<&str> {
    let rest = command.strip_prefix("sleep")?;
    if !rest.is_empty() && !rest.starts_with(' ') {
        return None;
    }
    let tail = rest
        .find("&&")
        .map(|at| &rest[at + 2..])
        .or_else(|| rest.find(';').map(|at| &rest[at + 1..]))
        .unwrap_or("");
    Some(tail.trim())
}

fn normalize_command(command: &str) -> String {
    command.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_semantic_navigation(tool_call: &ToolCall) -> bool {
    matches!(
        tool_call.name.as_str(),
        "repo_map" | "repo_symbols" | "ast_grep"
    )
}

fn file_read_intervals(tool_call: &ToolCall) -> Vec<(String, u64, u64)> {
    let start = tool_call
        .arguments
        .get("offset")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let limit = tool_call
        .arguments
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(2_000);
    let end = start.saturating_add(limit);
    match tool_call.name.as_str() {
        "read_file" => tool_call
            .arguments
            .get("path")
            .and_then(Value::as_str)
            .map(|path| vec![(path.to_string(), start, end)])
            .unwrap_or_default(),
        "read_many_files" => tool_call
            .arguments
            .get("paths")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|path| (path.to_string(), start, end))
            .collect(),
        "bash" => tool_call
            .arguments
            .get("command")
            .and_then(Value::as_str)
            .map(bash_file_read_intervals)
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Reports whether a bash call reads files through shell paging, used to
/// point shell-read warnings back at the structured tools.
fn is_bash_file_read(tool_call: &ToolCall) -> bool {
    tool_call
        .arguments
        .get("command")
        .and_then(Value::as_str)
        .map(|command| !bash_file_read_intervals(command).is_empty())
        .unwrap_or(false)
}

/// Extracts (path, start, end) line intervals from common shell paging
/// commands so shell reads feed the same overlap gate as read_file. Ranges
/// use exclusive ends, matching the read_file offset/limit convention.
/// Search commands (rg, grep, find) return nothing here; they keep their
/// existing signature-based repetition tracking.
fn bash_file_read_intervals(command: &str) -> Vec<(String, u64, u64)> {
    let text = command.to_lowercase();
    let verb = text.split_whitespace().next().unwrap_or("");
    let range = match verb {
        "sed" => bash_sed_range(&text),
        "awk" => bash_awk_range(&text),
        "head" => bash_head_range(&text),
        "tail" => bash_tail_range(&text),
        "cat" | "less" | "more" | "nl" | "bat" | "wc" => Some((1, u64::MAX)),
        _ => None,
    };
    // A paging verb without a parseable range still reads the file; cover it
    // whole rather than staying blind to it.
    let (start, end) = range.unwrap_or((1, u64::MAX));
    bash_path_tokens(command)
        .into_iter()
        .map(|path| {
            (
                path.strip_prefix("./").unwrap_or(&path).to_string(),
                start,
                end,
            )
        })
        .collect()
}

/// Splits shell file-path operands out of a paging command: whitespace tokens
/// that name a file (contain a slash or end in a known extension), minus
/// flags, range expressions, assignments, and transient /tmp or /dev/null
/// operands (command output, not source reads).
fn bash_path_tokens(command: &str) -> Vec<String> {
    command
        .split_whitespace()
        .map(|token| token.trim_matches(|c| matches!(c, '\'' | '"' | '`' | '(' | ')' | ';' | ',')))
        .filter(|token| {
            !token.is_empty()
                && !token.starts_with('-')
                && !token.starts_with('$')
                && !token.contains('=')
                && !token.starts_with("/tmp/")
                && *token != "/dev/null"
                && (token.contains('/')
                    || WORKSPACE_SOURCE_EXTS.iter().any(|ext| token.ends_with(ext)))
        })
        .map(str::to_string)
        .collect()
}

/// Parses sed -n 'A,Bp' (lines A..=B) and sed -n 'Ap' (line A) into an
/// exclusive-end interval.
fn bash_sed_range(text: &str) -> Option<(u64, u64)> {
    let expr = text.split('\'').nth(1).or_else(|| text.split('"').nth(1))?;
    if let Some((left, right)) = expr.split_once(',') {
        if right.contains('p') {
            return Some((
                trailing_digits(left)?,
                leading_digits(right)?.saturating_add(1),
            ));
        }
        return None;
    }
    if expr.contains('p') {
        let line = trailing_digits(expr.trim_end_matches('p'))?;
        return Some((line, line.saturating_add(1)));
    }
    None
}

/// Parses awk 'NR>=A && NR<=B ...' bounds into an exclusive-end interval.
/// One-sided bounds extend to the file start or end.
fn bash_awk_range(text: &str) -> Option<(u64, u64)> {
    let lower_inclusive = bound_after(text, "nr>=");
    let lower_exclusive = bound_after(text, "nr>");
    let upper_inclusive = bound_after(text, "nr<=");
    let upper_exclusive = bound_after(text, "nr<");
    if lower_inclusive.is_none()
        && lower_exclusive.is_none()
        && upper_inclusive.is_none()
        && upper_exclusive.is_none()
    {
        return None;
    }
    let start = lower_inclusive
        .or(lower_exclusive.map(|bound| bound.saturating_add(1)))
        .unwrap_or(1);
    let end = upper_inclusive
        .map(|bound| bound.saturating_add(1))
        .or(upper_exclusive)
        .unwrap_or(u64::MAX);
    Some((start, end))
}

/// Reads the first number after a marker like nr>=, skipping spaces. Markers
/// that are prefixes of longer markers (nr< of nr<=) yield nothing when the
/// longer one matched, because the remainder starts with '='.
fn bound_after(text: &str, marker: &str) -> Option<u64> {
    leading_digits(text.split(marker).nth(1)?.trim_start())
}

/// Parses head -n N (and head -N) into lines 1..=N.
fn bash_head_range(text: &str) -> Option<(u64, u64)> {
    let after_head = text.split("head").nth(1)?;
    let count = after_head
        .split("-n")
        .nth(1)
        .and_then(|rest| leading_digits(rest.trim_start()))
        .or_else(|| {
            after_head.split_whitespace().skip(1).find_map(|token| {
                token.strip_prefix('-').and_then(|flag| {
                    if !flag.is_empty() && flag.chars().all(|c| c.is_ascii_digit()) {
                        leading_digits(flag)
                    } else {
                        None
                    }
                })
            })
        })?;
    Some((1, count.saturating_add(1)))
}

/// Parses tail -n +A into lines A..=EOF. A trailing count without '+' reads
/// the file end, which no interval can place, so it conservatively covers the
/// whole file.
fn bash_tail_range(text: &str) -> Option<(u64, u64)> {
    let after_tail = text.split("tail").nth(1)?;
    let rest = after_tail.split("-n").nth(1).unwrap_or(after_tail);
    let rest = rest.trim_start();
    if let Some(from) = rest.strip_prefix('+').and_then(leading_digits) {
        return Some((from, u64::MAX));
    }
    Some((1, u64::MAX))
}

fn leading_digits(text: &str) -> Option<u64> {
    let digits: String = text.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn trailing_digits(text: &str) -> Option<u64> {
    let trimmed = text.trim_end_matches(|c: char| !c.is_ascii_digit());
    let digit_len = trimmed
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .count();
    if digit_len == 0 {
        None
    } else {
        trimmed[trimmed.len() - digit_len..].parse().ok()
    }
}

fn exploration_signature(tool_call: &ToolCall) -> Option<String> {
    match tool_call.name.as_str() {
        "read_file" => {
            let path = tool_call.arguments.get("path").and_then(Value::as_str)?;
            let offset = tool_call
                .arguments
                .get("offset")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Some(format!("read_file:{path}:{offset}"))
        }
        "grep_files" => {
            let pattern = tool_call
                .arguments
                .get("pattern")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let path_pattern = tool_call
                .arguments
                .get("path_pattern")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Some(format!("grep_files:{path_pattern}:{pattern}"))
        }
        "read_many_files" | "repo_map" | "ast_grep" | "list_directory" | "stat_file" => {
            Some(format!(
                "{}:{}",
                tool_call.name,
                normalize_value(&tool_call.arguments)
            ))
        }
        "bash" => {
            let command = tool_call
                .arguments
                .get("command")
                .and_then(Value::as_str)
                .map(normalize_command)
                .unwrap_or_default();
            is_exploration_command(&command).then(|| format!("bash:{command}"))
        }
        _ => None,
    }
}

fn normalize_value(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

fn is_waiting_command(command: &str) -> bool {
    let prefixes = [
        "gh pr checks",
        "gh pr status",
        "gh pr view",
        "gh run list",
        "gh run view",
        "gh run watch",
        "gh workflow view",
    ];
    prefixes.iter().any(|prefix| command.starts_with(prefix))
}

fn is_status_command(command: &str) -> bool {
    matches!(
        command,
        "git status" | "git status --short" | "git status --short --branch" | "git diff"
    ) || command.starts_with("git diff ")
        || command.starts_with("git status ")
}

fn is_validation_command(command: &str) -> bool {
    let prefixes = [
        "cargo test",
        "cargo check",
        "cargo build",
        "cargo clippy",
        "cargo fmt --check",
        "npm test",
        "npm run test",
        "pnpm test",
        "pnpm run test",
        "yarn test",
        "pytest",
        "uv run",
        "go test",
        "python -m unittest",
        "python3 -m unittest",
    ];
    prefixes.iter().any(|prefix| {
        command
            .strip_prefix(prefix)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with(char::is_whitespace))
    })
}

fn is_mutating_command(command: &str) -> bool {
    let tokens = [
        "apply_patch",
        "cargo fmt",
        "cargo update",
        "cargo generate-lockfile",
        "cargo add",
        "cargo remove",
        "cargo fix",
        "npm run format",
        "pnpm run format",
        "git apply",
        "git commit",
        "git add",
        "mv ",
        "cp ",
        "rm ",
        "mkdir ",
    ];
    tokens.iter().any(|token| command.contains(token))
}

fn is_exploration_command(command: &str) -> bool {
    let prefixes = [
        "rg ",
        "grep ",
        "find ",
        "sed ",
        "cat ",
        "awk ",
        "head ",
        "tail ",
        "wc ",
        "less ",
        "more ",
        "nl ",
        "bat ",
        "ls",
        "git show",
        "git log",
        "git blame",
        "git grep",
        "git ls-files",
    ];
    if prefixes.iter().any(|prefix| command.starts_with(prefix)) {
        return true;
    }
    let text = command.to_lowercase();
    if is_interpreter_read(&text) {
        return true;
    }
    !looks_like_write(&text) && references_workspace_path(&text)
}

/// Reports whether a shell command is an interpreted one-liner that reads a
/// file, such as python3 -c "print(open('src/foo.rs').read())". The stuck
/// session era classified anything outside a small prefix list as Other, so
/// new readers only need to land here, not in the prefix list.
fn is_interpreter_read(text: &str) -> bool {
    let interpreter = [
        "python ", "python3 ", "node ", "deno ", "ruby ", "perl ", "php ",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix));
    if !interpreter {
        return false;
    }
    let reads = ["open(", "readfile", "read_file", "read_text", "readsync"]
        .iter()
        .any(|marker| text.contains(marker));
    reads && !looks_like_write(text)
}

/// Write markers that disqualify a command from counting as a read, so an
/// interpreter one-liner that writes a file is never mistaken for recon.
fn looks_like_write(text: &str) -> bool {
    [
        "'w'",
        "\"w\"",
        "'a'",
        "\"a\"",
        "'+'",
        "write(",
        ">>",
        "os.remove",
        "shutil.",
        "unlink",
        "remove(",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

/// Reports whether a shell command references workspace source files. Outside
/// validation, mutation, waiting, and status (all classified earlier), such a
/// reference is reconnaissance, not progress.
fn references_workspace_path(text: &str) -> bool {
    if WORKSPACE_SOURCE_DIRS.iter().any(|dir| text.contains(dir)) {
        return true;
    }
    WORKSPACE_SOURCE_EXTS.iter().any(|ext| text.contains(ext))
}

fn inject_warning(result: &mut ToolResult, warning: String) {
    // Providers render error text ahead of structured results. Keep the repair
    // instruction visible there too, before a large diagnostic can be truncated.
    if let Some(error) = result.error.as_mut() {
        *error = format!("{warning}\n\n{error}");
    }
    let mut object = match result.result.take() {
        Some(Value::Object(object)) => object,
        Some(value) => {
            let mut object = Map::new();
            object.insert("result".to_string(), value);
            object
        }
        None => Map::new(),
    };
    object.insert("progress_guard_warning".to_string(), json!(warning));
    result.result = Some(Value::Object(object));
}

#[cfg(test)]
mod tests {
    use super::*;
    use everruns_contracts::typed_id::SessionId;
    use everruns_contracts::{BuiltinTool, DeferrablePolicy, ToolHints, ToolPolicy, ToolResult};
    use everruns_core::SystemPromptContext;

    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: format!("call-{name}"),
            name: name.to_string(),
            arguments,
        }
    }

    fn tool_def(name: &str) -> ToolDefinition {
        ToolDefinition::Builtin(BuiltinTool {
            name: name.to_string(),
            display_name: None,
            description: "test".to_string(),
            parameters: json!({ "type": "object" }),
            policy: ToolPolicy::Auto,
            category: None,
            deferrable: DeferrablePolicy::Never,
            hints: ToolHints::default(),
            full_parameters: None,
        })
    }

    fn result() -> ToolResult {
        ToolResult {
            tool_call_id: "call".to_string(),
            result: Some(json!({ "ok": true })),
            images: None,
            error: None,
            connection_required: None,
            raw_output: None,
            details: None,
        }
    }

    fn result_value(value: Value) -> ToolResult {
        ToolResult {
            result: Some(value),
            ..result()
        }
    }

    fn failed_bash_result(exit_code: i32, stderr: &str) -> ToolResult {
        result_value(json!({
            "exit_code": exit_code,
            "success": false,
            "stdout": "",
            "stderr": stderr,
        }))
    }

    fn tool_error_result(error: &str) -> ToolResult {
        ToolResult {
            result: None,
            error: Some(error.to_string()),
            ..result()
        }
    }

    fn checkpoint_arguments(label: &str) -> Value {
        json!({
            "facts": [format!("fact {label}")],
            "hypothesis": format!("hypothesis {label}"),
            "missing_evidence": [format!("missing {label}")],
            "next_decisive_action": {
                "kind": "validation",
                "description": format!("validate {label}")
            }
        })
    }

    #[test]
    fn checkpoint_schema_is_always_loaded_and_self_describing() {
        let tool = ProgressCheckpointTool;
        let schema = tool.parameters_schema();

        assert_eq!(tool.deferrable_policy(), DeferrablePolicy::Never);
        for field in [
            "facts",
            "hypothesis",
            "missing_evidence",
            "next_decisive_action",
        ] {
            assert!(
                schema["properties"][field]["description"].is_string(),
                "{field} needs a model-facing shape description"
            );
        }
        assert_eq!(schema["properties"]["missing_evidence"]["type"], "array");
        assert_eq!(
            schema["properties"]["missing_evidence"]["items"]["type"],
            "string"
        );
    }

    #[test]
    fn batch_reads_are_exploration_with_order_sensitive_signatures() {
        let first = call(
            "read_many_files",
            json!({ "paths": ["a.rs", "b.rs"], "offset": 4 }),
        );
        let same = call(
            "read_many_files",
            json!({ "paths": ["a.rs", "b.rs"], "offset": 4 }),
        );
        let reordered = call(
            "read_many_files",
            json!({ "paths": ["b.rs", "a.rs"], "offset": 4 }),
        );

        assert_eq!(classify_tool_call(&first), ToolClass::Exploration);
        assert_eq!(exploration_signature(&first), exploration_signature(&same));
        assert_ne!(
            exploration_signature(&first),
            exploration_signature(&reordered),
            "the batch result follows request order, so signatures must too"
        );
    }

    #[tokio::test]
    async fn unchanged_large_read_returns_compact_marker_and_mutation_invalidates_it() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let read = call("read_file", json!({ "path": "/src/lib.rs" }));
        let payload = json!({ "content": "discovery evidence\n".repeat(400) });

        let mut first = result_value(payload.clone());
        hook.after_exec(&read, &tool_def("read_file"), &mut first, &context)
            .await;
        let first_bytes = serde_json::to_vec(first.result.as_ref().unwrap())
            .unwrap()
            .len();

        let mut repeated = result_value(payload.clone());
        hook.after_exec(&read, &tool_def("read_file"), &mut repeated, &context)
            .await;
        let repeated_value = repeated.result.as_ref().unwrap();
        let repeated_bytes = serde_json::to_vec(repeated_value).unwrap().len();
        assert_eq!(repeated_value["unchanged_since_last_read"], true);
        assert!(
            repeated_value["progress_guard_warning"]
                .as_str()
                .is_some_and(|warning| warning.contains("earlier full result"))
        );
        assert!(
            repeated_bytes * 10 < first_bytes,
            "compact unchanged marker should materially cut context bytes: {repeated_bytes} vs {first_bytes}"
        );

        let mut write = result();
        hook.after_exec(
            &call(
                "write_file",
                json!({ "path": "/src/lib.rs", "content": "changed" }),
            ),
            &tool_def("write_file"),
            &mut write,
            &context,
        )
        .await;
        let mut after_mutation = result_value(payload);
        hook.after_exec(&read, &tool_def("read_file"), &mut after_mutation, &context)
            .await;
        assert!(after_mutation.result.unwrap().get("content").is_some());
    }

    #[tokio::test]
    async fn unchanged_large_read_warns_once_but_every_repeat_stays_compact() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let read = call("read_file", json!({ "path": "/src/lib.rs" }));
        let payload = json!({ "content": "stable evidence\n".repeat(400) });
        let mut warning_count = 0;

        for _ in 0..4 {
            let mut out = result_value(payload.clone());
            hook.after_exec(&read, &tool_def("read_file"), &mut out, &context)
                .await;
            let value = out.result.as_ref().unwrap();
            warning_count += usize::from(value.get("progress_guard_warning").is_some());
            if value.get("content").is_none() {
                assert_eq!(value["unchanged_since_last_read"], true);
            }
        }

        assert_eq!(warning_count, 1);
    }

    #[tokio::test]
    async fn checkpoint_state_outcomes_are_normal_results_without_resetting_progress() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook {
            state: state.clone(),
        };
        let context = ToolContext::new(SessionId::new());
        let checkpoint = call(PROGRESS_CHECKPOINT_TOOL, checkpoint_arguments("notes"));
        let mut outcome = result_value(json!({ "submitted": true }));
        hook.after_exec(
            &checkpoint,
            &tool_def(PROGRESS_CHECKPOINT_TOOL),
            &mut outcome,
            &context,
        )
        .await;
        assert!(outcome.error.is_none(), "not needed is a normal outcome");
        let value = outcome.result.as_ref().unwrap();
        assert_eq!(value["accepted"], false);
        assert_eq!(value["status"], "not_needed");
        assert!(
            value["message"]
                .as_str()
                .unwrap()
                .contains("no progress checkpoint")
        );

        // Accept once, then recommend again with the same evidence. Rejection
        // must retain the recommendation and investigation count.
        for round in 0..2 {
            for i in 0..CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD {
                hook.after_exec(
                    &call(
                        "read_file",
                        json!({ "path": format!("/src/{round}/{i}.rs") }),
                    ),
                    &tool_def("read_file"),
                    &mut result(),
                    &context,
                )
                .await;
            }
            let mut outcome = result_value(json!({ "submitted": true }));
            hook.after_exec(
                &checkpoint,
                &tool_def(PROGRESS_CHECKPOINT_TOOL),
                &mut outcome,
                &context,
            )
            .await;
            assert!(outcome.error.is_none());
            let value = outcome.result.as_ref().unwrap();
            assert_eq!(value["accepted"], round == 0);
            if round == 1 {
                assert_eq!(value["status"], "unchanged");
                let guard = state.lock().unwrap();
                let progress = guard.sessions.get(&context.session_id.to_string()).unwrap();
                assert!(progress.checkpoint_recommended);
                assert_eq!(progress.checkpoint_count, 1);
                assert_eq!(
                    progress.exploration_since_progress,
                    CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD
                );
            }
        }
    }

    #[tokio::test]
    async fn checkpoint_advises_and_accepts_a_bounded_transition() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let capability = ProgressGuardCapability {
            state: state.clone(),
        };
        let hook = ProgressGuardHook {
            state: state.clone(),
        };
        let gate = ProgressGuardGate {
            state: state.clone(),
        };
        let context = ToolContext::new(SessionId::new());

        for i in 0..CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD {
            hook.after_exec(
                &call("read_file", json!({ "path": format!("/src/{i}.rs") })),
                &tool_def("read_file"),
                &mut result(),
                &context,
            )
            .await;
        }

        let blocked = gate
            .before_exec(
                call("read_file", json!({ "path": "/src/blocked.rs" })),
                &tool_def("read_file"),
                &context,
            )
            .await;
        assert!(matches!(blocked, BeforeToolDecision::Continue(_)));

        let arguments = checkpoint_arguments("owner");
        let executed = ProgressCheckpointTool.execute(arguments.clone()).await;
        assert!(executed.is_success());
        let mut checkpoint_result = result_value(json!({ "submitted": true }));
        hook.after_exec(
            &call(PROGRESS_CHECKPOINT_TOOL, arguments),
            &tool_def(PROGRESS_CHECKPOINT_TOOL),
            &mut checkpoint_result,
            &context,
        )
        .await;
        assert_eq!(checkpoint_result.result.unwrap()["accepted"], true);

        let resumed = gate
            .before_exec(
                call("read_file", json!({ "path": "/src/decisive.rs" })),
                &tool_def("read_file"),
                &context,
            )
            .await;
        assert!(matches!(resumed, BeforeToolDecision::Continue(_)));

        let prompt_context = SystemPromptContext::without_file_store(context.session_id);
        let visible = capability
            .tool_definition_hooks(&prompt_context, &json!({}))
            .into_iter()
            .fold(
                vec![tool_def("read_file"), tool_def(PROGRESS_CHECKPOINT_TOOL)],
                |tools, hook| hook.transform(tools),
            );
        assert_eq!(
            visible.iter().map(|tool| tool.name()).collect::<Vec<_>>(),
            vec!["read_file", PROGRESS_CHECKPOINT_TOOL],
            "an accepted checkpoint should restore ordinary exploration"
        );
    }

    #[test]
    fn checkpoint_gate_leaves_ordinary_tool_surface_unchanged() {
        let capability = ProgressGuardCapability {
            state: Arc::new(Mutex::new(ProgressGuardState::default())),
        };
        let session_id = SessionId::new();
        let prompt_context = SystemPromptContext::without_file_store(session_id);
        let tools = vec![
            tool_def("read_file"),
            tool_def("tool_search"),
            tool_def("edit_file"),
            tool_def(PROGRESS_CHECKPOINT_TOOL),
        ];

        let visible = capability
            .tool_definition_hooks(&prompt_context, &json!({}))
            .into_iter()
            .fold(tools.clone(), |tools, hook| hook.transform(tools));

        assert_eq!(
            visible.iter().map(|tool| tool.name()).collect::<Vec<_>>(),
            tools.iter().map(|tool| tool.name()).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn long_investigation_keeps_diagnostic_tools_visible() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let capability = ProgressGuardCapability {
            state: state.clone(),
        };
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());

        for i in 0..CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD {
            hook.after_exec(
                &call("read_file", json!({ "path": format!("/src/{i}.rs") })),
                &tool_def("read_file"),
                &mut result(),
                &context,
            )
            .await;
        }

        let tools = [
            "read_file",
            "grep_files",
            "tool_search",
            "get_task",
            "bash",
            "edit_file",
            PROGRESS_CHECKPOINT_TOOL,
            "write_todos",
        ]
        .into_iter()
        .map(tool_def)
        .collect::<Vec<_>>();
        let prompt_context = SystemPromptContext::without_file_store(context.session_id);
        let visible = capability
            .tool_definition_hooks(&prompt_context, &json!({}))
            .into_iter()
            .fold(tools.clone(), |tools, hook| hook.transform(tools))
            .into_iter()
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>();

        assert_eq!(
            visible,
            tools
                .iter()
                .map(|tool| tool.name().to_string())
                .collect::<Vec<_>>(),
            "investigation must retain all diagnostic tools"
        );

        let other_session = SystemPromptContext::without_file_store(SessionId::new());
        let other_visible = capability
            .tool_definition_hooks(&other_session, &json!({}))
            .into_iter()
            .fold(
                vec![tool_def("read_file"), tool_def(PROGRESS_CHECKPOINT_TOOL)],
                |tools, hook| hook.transform(tools),
            );
        assert_eq!(
            other_visible
                .iter()
                .map(|tool| tool.name())
                .collect::<Vec<_>>(),
            vec!["read_file", PROGRESS_CHECKPOINT_TOOL],
            "one session's checkpoint gate must not alter another session's tools"
        );
    }

    #[tokio::test]
    async fn resumed_session_preserves_the_gate_and_accepted_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let session_id = SessionId::new();
        let context = ToolContext::new(session_id);
        let first = ProgressGuardCapability::open(dir.path(), session_id, 0);
        let post = first
            .after_tool_hooks(&serde_json::Value::Null)
            .pop()
            .unwrap();

        for i in 0..CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD {
            post.after_exec(
                &call("read_file", json!({ "path": format!("/src/{i}.rs") })),
                &tool_def("read_file"),
                &mut result(),
                &context,
            )
            .await;
        }
        drop(first);

        let resumed = ProgressGuardCapability::open(
            dir.path(),
            session_id,
            CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD,
        );
        let gate = resumed
            .before_tool_hooks(&serde_json::Value::Null)
            .pop()
            .unwrap();
        assert!(matches!(
            gate.before_exec(
                call("read_file", json!({ "path": "/src/blocked.rs" })),
                &tool_def("read_file"),
                &context,
            )
            .await,
            BeforeToolDecision::Continue(_)
        ));

        let arguments = checkpoint_arguments("resume");
        let mut checkpoint_result = result_value(json!({ "submitted": true }));
        resumed.after_tool_hooks(&serde_json::Value::Null)[0]
            .after_exec(
                &call(PROGRESS_CHECKPOINT_TOOL, arguments),
                &tool_def(PROGRESS_CHECKPOINT_TOOL),
                &mut checkpoint_result,
                &context,
            )
            .await;
        drop(resumed);

        let after_checkpoint = ProgressGuardCapability::open(
            dir.path(),
            session_id,
            CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD + 1,
        );
        let gate = after_checkpoint
            .before_tool_hooks(&serde_json::Value::Null)
            .pop()
            .unwrap();
        assert!(matches!(
            gate.before_exec(
                call("read_file", json!({ "path": "/src/resumed.rs" })),
                &tool_def("read_file"),
                &context,
            )
            .await,
            BeforeToolDecision::Continue(_)
        ));
    }

    #[tokio::test]
    async fn validation_evidence_survives_restart_and_marks_later_edits() {
        use everruns_core::SystemPromptContext;

        let directory = tempfile::tempdir().unwrap();
        let session = SessionId::new();
        let context = ToolContext::new(session);
        let capability = ProgressGuardCapability::open(directory.path(), session, 0);
        let hook = capability
            .after_tool_hooks(&serde_json::Value::Null)
            .pop()
            .unwrap();
        for (command, mut outcome) in [
            (
                call("bash", json!({"command": "cargo test"})),
                result_value(json!({"exit_code": 1, "success": false})),
            ),
            (
                call("bash", json!({"command": "cargo test"})),
                result_value(json!({"exit_code": 0, "success": true})),
            ),
            (
                call(
                    "write_file",
                    json!({"path": "src/lib.rs", "content": "changed"}),
                ),
                result_value(json!({"success": true})),
            ),
        ] {
            hook.after_exec(&command, &tool_def(&command.name), &mut outcome, &context)
                .await;
        }
        drop(hook);
        drop(capability);

        let resumed = ProgressGuardCapability::open(directory.path(), session, 3);
        let contribution = resumed
            .conversation_context_update_contribution(
                &SystemPromptContext::without_file_store(session),
                &serde_json::Value::Null,
            )
            .await
            .expect("recorded checks must remain visible after context replacement and restart");
        assert!(contribution.contains("cargo test"), "{contribution}");
        assert!(contribution.contains("\"exit_code\":1"), "{contribution}");
        assert!(contribution.contains("\"exit_code\":0"), "{contribution}");
        assert!(contribution.contains("\"stale\":true"), "{contribution}");

        let rewound = ProgressGuardCapability::open(directory.path(), session, 0);
        assert!(
            rewound
                .conversation_context_update_contribution(
                    &SystemPromptContext::without_file_store(session),
                    &serde_json::Value::Null,
                )
                .await
                .is_none(),
            "rewinding must not expose abandoned validation evidence"
        );
    }

    #[tokio::test]
    async fn accepted_investigation_checkpoint_survives_context_replacement() {
        use everruns_core::SystemPromptContext;

        let directory = tempfile::tempdir().unwrap();
        let session = SessionId::new();
        let context = ToolContext::new(session);
        let capability = ProgressGuardCapability::open(directory.path(), session, 0);
        let hook = capability
            .after_tool_hooks(&serde_json::Value::Null)
            .pop()
            .unwrap();
        for index in 0..CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD {
            hook.after_exec(
                &call("read_file", json!({"path": format!("src/{index}.rs")})),
                &tool_def("read_file"),
                &mut result(),
                &context,
            )
            .await;
        }
        let mut arguments = checkpoint_arguments("preserve-this-hypothesis");
        arguments["extra"] = json!("unbounded-extra".repeat(1000));
        arguments["next_decisive_action"]["extra"] = json!("unbounded-extra".repeat(1000));
        hook.after_exec(
            &call(PROGRESS_CHECKPOINT_TOOL, arguments.clone()),
            &tool_def(PROGRESS_CHECKPOINT_TOOL),
            &mut result(),
            &context,
        )
        .await;
        drop(hook);
        drop(capability);
        let resumed = ProgressGuardCapability::open(
            directory.path(),
            session,
            CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD + 1,
        );
        let contribution = resumed
            .conversation_context_update_contribution(
                &SystemPromptContext::without_file_store(session),
                &serde_json::Value::Null,
            )
            .await
            .expect("accepted investigation context must be reconstructed");
        assert!(
            contribution.contains("preserve-this-hypothesis"),
            "{contribution}"
        );
        assert!(!contribution.contains("unbounded-extra"));
        assert!(contribution.len() < 5000);
        assert!(contribution.contains("missing_evidence"), "{contribution}");
        assert!(
            contribution.contains("next_decisive_action"),
            "{contribution}"
        );
    }

    #[tokio::test]
    async fn trimmed_evidence_returns_once_without_changing_the_cached_prefix() {
        let directory = tempfile::tempdir().unwrap();
        let session = SessionId::new();
        let capability = ProgressGuardCapability::open(directory.path(), session, 0);
        capability.after_tool_hooks(&serde_json::Value::Null)[0]
            .after_exec(
                &call("bash", json!({"command": "cargo test"})),
                &tool_def("bash"),
                &mut result_value(json!({"exit_code": 0, "success": true})),
                &ToolContext::new(session),
            )
            .await;
        let evidence = capability
            .conversation_context_update_contribution(
                &SystemPromptContext::without_file_store(session),
                &serde_json::Value::Null,
            )
            .await
            .unwrap();
        let view = capability.model_input_transform().unwrap();
        let context = ModelInputContext {
            session_id: session,
            prior_usage: None,
            provider_managed_reduction: false,
        };
        let suffix = vec![RuntimeMessage::user("Current raw suffix.")];
        let first = view.transform_model_input(suffix.clone(), &json!({}), &context);
        let repeated = view.transform_model_input(suffix.clone(), &json!({}), &context);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].id, suffix[0].id);
        assert_eq!(first[0].text(), suffix[0].text());
        assert_eq!(
            first[1].id, repeated[1].id,
            "the unchanged fallback must keep a stable identity"
        );
        assert!(first[1].text().unwrap().contains(&evidence));
        assert_eq!(
            view.transform_model_input(first, &json!({}), &context)
                .len(),
            2,
            "surviving evidence must not be duplicated"
        );
        let other = ModelInputContext {
            session_id: SessionId::new(),
            prior_usage: None,
            provider_managed_reduction: false,
        };
        assert_eq!(
            view.transform_model_input(suffix, &json!({}), &other).len(),
            1,
            "one session's evidence must not reach another"
        );
    }

    #[test]
    fn validation_receipts_are_bounded_and_never_infer_success_from_missing_status() {
        let mut state = SessionProgress::default();
        assert!(state.evidence_context().is_none());
        for index in 0..10 {
            let check = call(
                "bash",
                json!({"command": format!("cargo test {} {index}", "é".repeat(2000))}),
            );
            state.observe(&check, &mut result());
        }
        assert_eq!(state.validation_evidence.len(), 4);
        assert!(
            state
                .validation_evidence
                .iter()
                .all(|check| !check.command_succeeded && check.command.chars().count() <= 300)
        );
        assert!(state.evidence_context().unwrap().len() < 5000);

        state.observe(
            &call("bash", json!({"command": "python3 -m unittest"})),
            &mut result_value(json!({"exit_code": 0, "success": true})),
        );
        assert!(state.validation_evidence.back().unwrap().command_succeeded);
        state.observe(
            &call("read_file", json!({"path": "src/lib.rs"})),
            &mut result(),
        );
        assert!(
            state
                .evidence_context()
                .unwrap()
                .contains("\"stale\":false")
        );
        state.observe(
            &call("bash", json!({"command": "custom-generator"})),
            &mut tool_error_result("failed after partial write"),
        );
        assert!(
            !state
                .evidence_context()
                .unwrap()
                .contains("\"stale\":false")
        );
        state.observe(
            &call(
                "bash",
                json!({"command": "cargo test && printf changed > src/lib.rs"}),
            ),
            &mut result_value(json!({"exit_code": 0, "success": true})),
        );
        assert!(state.validation_evidence.back().unwrap().command_succeeded);
        assert!(
            state.validation_evidence.back().unwrap().epoch != state.evidence_epoch,
            "a successful compound shell check cannot establish workspace freshness"
        );
        assert!(!matches!(
            classify_bash_command("cargo test-helper"),
            ToolClass::Validation(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn persisted_state_replaces_a_symlink_without_overwriting_its_target() {
        use std::os::unix::fs::symlink;

        let session_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let state_path = session_dir.path().join("progress-guard.json");
        let outside_path = outside_dir.path().join("outside.txt");
        std::fs::write(&outside_path, "do not overwrite").unwrap();
        symlink(&outside_path, &state_path).unwrap();

        let store = ProgressGuardStore::new(state_path.clone());
        store.save(SessionId::new(), &SessionProgress::default());

        assert_eq!(
            std::fs::read_to_string(outside_path).unwrap(),
            "do not overwrite"
        );
        assert!(std::fs::symlink_metadata(state_path).unwrap().is_file());
    }

    #[test]
    fn checkpoint_payload_is_strictly_bounded() {
        assert!(validate_checkpoint_arguments(&checkpoint_arguments("ok")).is_ok());
        let mut oversized = checkpoint_arguments("large");
        oversized["hypothesis"] = json!("x".repeat(601));
        assert!(validate_checkpoint_arguments(&oversized).is_err());
    }

    #[tokio::test]
    async fn malformed_checkpoint_keeps_its_semantic_error() {
        let arguments = json!({ "facts": "not an array" });
        let executed = ProgressCheckpointTool.execute(arguments.clone()).await;
        let ToolExecutionResult::ToolError(error) = executed else {
            panic!("malformed arguments must be a tool error");
        };
        assert_eq!(error, "facts must be an array");
        let mut outcome = tool_error_result(&error);
        SessionProgress::default()
            .observe_checkpoint(&call(PROGRESS_CHECKPOINT_TOOL, arguments), &mut outcome);
        assert_eq!(outcome.error.as_deref(), Some("facts must be an array"));
        assert!(outcome.result.is_none());
    }

    #[test]
    fn session_and_evidence_state_are_bounded() {
        let mut state = ProgressGuardState::default();
        for index in 0..(SESSION_STATE_LIMIT * 2) {
            state.session_mut(&format!("session-{index}"));
        }
        assert_eq!(state.sessions.len(), SESSION_STATE_LIMIT);

        let progress = state.session_mut("active");
        for index in 0..(SEMANTIC_HISTORY_LIMIT * 2) {
            progress.remember_observation(format!("read:{index}"), [index as u8; 32]);
        }
        assert_eq!(progress.observation_hashes.len(), SEMANTIC_HISTORY_LIMIT);
        assert_eq!(progress.recent_observations.len(), SEMANTIC_HISTORY_LIMIT);

        for index in 0..(SEMANTIC_HISTORY_LIMIT * 2) {
            remember_bounded(
                &mut progress.warned_failures,
                &mut progress.recent_warned_failures,
                FailureFingerprint {
                    workspace_state: index as u64,
                    class: SemanticFailureClass::WrongPath,
                },
            );
        }
        assert_eq!(progress.warned_failures.len(), SEMANTIC_HISTORY_LIMIT);
        assert_eq!(
            progress.recent_warned_failures.len(),
            SEMANTIC_HISTORY_LIMIT
        );
    }

    #[tokio::test]
    async fn reuse_requires_the_same_target_and_same_result() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let large = "x".repeat(2_000);

        let cases = [
            ("/a.rs", large.clone()),
            ("/b.rs", large.clone()),
            ("/a.rs", format!("{large} changed")),
        ];
        for (path, content) in cases {
            let mut observed = result_value(json!({ "content": content }));
            hook.after_exec(
                &call("read_file", json!({ "path": path })),
                &tool_def("read_file"),
                &mut observed,
                &context,
            )
            .await;
            assert!(
                observed
                    .result
                    .as_ref()
                    .and_then(|value| value.get("unchanged_since_last_read"))
                    .is_none(),
                "different targets or changed bytes are not reusable"
            );
        }
    }

    #[test]
    fn classify_bash_command_distinguishes_status_and_validation() {
        assert_eq!(
            classify_bash_command("git status --short --branch"),
            ToolClass::Status("git status --short --branch".to_string())
        );
        assert_eq!(
            classify_bash_command("cargo test --all-features"),
            ToolClass::Validation("cargo test --all-features".to_string())
        );
        assert_eq!(
            classify_bash_command("cargo check --all-features"),
            ToolClass::Validation("cargo check --all-features".to_string())
        );
        assert_eq!(
            classify_bash_command("cargo update -p everruns-core --precise 0.17.7"),
            ToolClass::Mutation
        );
        assert_eq!(
            classify_bash_command("rg progress_guard"),
            ToolClass::Exploration
        );
    }

    #[test]
    fn classify_bash_command_detects_external_event_waits() {
        assert_eq!(classify_bash_command("gh pr checks 42"), ToolClass::Waiting);
        assert_eq!(
            classify_bash_command("gh run list --branch main --limit 5"),
            ToolClass::Waiting
        );
        assert_eq!(classify_bash_command("sleep 120"), ToolClass::Waiting);
        assert_eq!(
            classify_bash_command("sleep 30 && gh pr checks 42"),
            ToolClass::Waiting
        );
        // A sleep in front of real work classifies as the work itself.
        assert_eq!(
            classify_bash_command("sleep 5 && cargo test --all-features"),
            ToolClass::Validation("cargo test --all-features".to_string())
        );
        // `sleepwalk` must not parse as a sleep prefix.
        assert_eq!(classify_bash_command("sleepwalk"), ToolClass::Other);
    }

    #[tokio::test]
    async fn repeated_equivalent_missing_commands_force_a_different_action() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook {
            state: state.clone(),
        };
        let gate = ProgressGuardGate {
            state: state.clone(),
        };
        let context = ToolContext::new(SessionId::new());

        for (command, executable) in [("rg needle .", "rg"), ("ag needle .", "ag")] {
            let mut failed = result_value(json!({
                "command": command,
                "exit_code": 127,
                "success": false,
                "stdout": "",
                "stderr": format!("bash: {executable}: command not found"),
            }));
            hook.after_exec(
                &call("bash", json!({ "command": command })),
                &tool_def("bash"),
                &mut failed,
                &context,
            )
            .await;

            if executable == "ag" {
                assert!(
                    failed
                        .result
                        .as_ref()
                        .and_then(|value| value.get("progress_guard_warning"))
                        .and_then(Value::as_str)
                        .is_some_and(|warning| {
                            warning.contains("equivalent missing-command failure")
                        }),
                    "the rewritten command should be recognized as the same root failure: {failed:?}"
                );
            }
        }

        assert!(matches!(
            gate.before_exec(
                call("bash", json!({ "command": "ag needle ." })),
                &tool_def("bash"),
                &context,
            )
            .await,
            BeforeToolDecision::Block { .. }
        ));
        assert!(matches!(
            gate.before_exec(
                call("bash", json!({"command":"grep -R needle ."})),
                &tool_def("bash"),
                &context
            )
            .await,
            BeforeToolDecision::Continue(_)
        ));
        assert!(matches!(
            gate.before_exec(
                call("grep_files", json!({ "pattern": "needle" })),
                &tool_def("grep_files"),
                &context,
            )
            .await,
            BeforeToolDecision::Continue(_)
        ));
    }

    #[test]
    fn semantic_failure_classification_is_structured_and_conservative() {
        let cases = [
            (
                failed_bash_result(127, "bash: rg: command not found"),
                Some(SemanticFailureClass::MissingCommand),
            ),
            (
                failed_bash_result(1, "cat: src/missing.rs: No such file or directory"),
                Some(SemanticFailureClass::WrongPath),
            ),
            (
                failed_bash_result(2, "error: unexpected argument '--bogus'\nUsage: cargo test"),
                Some(SemanticFailureClass::Usage),
            ),
            (
                tool_error_result("spawn failed: exec format error"),
                Some(SemanticFailureClass::Invocation),
            ),
            (
                failed_bash_result(101, "test result: FAILED. 1 failed; 3 passed"),
                None,
            ),
            (
                failed_bash_result(1, "assertion failed: expected 2, received 3"),
                None,
            ),
        ];

        for (result, expected) in cases {
            assert_eq!(classify_semantic_failure(&result), expected, "{result:?}");
        }
    }

    #[test]
    fn command_failure_events_do_not_turn_expected_validation_into_misuse() {
        let mut result = failed_bash_result(101, "test result: FAILED. regression reproduced");
        result.error = Some("Shell command failed.".into());
        assert_eq!(classify_semantic_failure(&result), None);
    }

    #[test]
    fn unknown_tool_errors_are_semantic_failures() {
        let result = tool_error_result("No task found with id: task_stale");

        assert_eq!(
            classify_semantic_failure(&result),
            Some(SemanticFailureClass::Unknown)
        );
    }

    #[test]
    fn repeated_unknown_tool_error_triggers_failure_repair() {
        let mut progress = SessionProgress::default();
        let call = call("wait_task", json!({ "task_id": "task_stale" }));

        let mut first = tool_error_result("No task found with id: task_stale");
        assert!(progress.observe(&call, &mut first).is_none());

        let mut second = tool_error_result("No task found with id: task_stale");
        let warning = progress
            .observe(&call, &mut second)
            .expect("second failure escalates to repair");
        assert!(warning.contains("repeated an equivalent unknown failure"));
        assert!(warning.contains("Do not rewrite and retry the same invocation path"));
        assert_eq!(progress.consecutive_equivalent_failures, 2);
        assert!(progress.failure_gate.is_some());
    }

    #[tokio::test]
    async fn repeated_rejection_feedback_is_visible_in_the_provider_message() {
        let hook = ProgressGuardHook {
            state: Arc::new(Mutex::new(ProgressGuardState::default())),
        };
        let context = ToolContext::new(SessionId::new());
        let call = call("typed_tool", json!({"value": "invalid"}));
        let mut second = tool_error_result("invalid_tool_arguments");
        hook.after_exec(
            &call,
            &tool_def("typed_tool"),
            &mut tool_error_result("invalid_tool_arguments"),
            &context,
        )
        .await;
        hook.after_exec(&call, &tool_def("typed_tool"), &mut second, &context)
            .await;
        let message =
            everruns_core::RuntimeMessage::tool_result("call", second.result, second.error);
        let text = message.content_to_llm_string();
        assert!(text.contains("repeated an equivalent unknown failure"));
        assert!(text.contains("invalid_tool_arguments"));
    }

    #[test]
    fn failure_diagnostics_are_bounded_without_splitting_utf8() {
        let oversized = "é".repeat(FAILURE_DIAGNOSTIC_LIMIT);
        let diagnostic = bounded_failure_diagnostic(&ToolResult {
            result: Some(json!({ "stderr": oversized })),
            error: Some("x".repeat(FAILURE_DIAGNOSTIC_LIMIT)),
            ..result()
        });
        assert_eq!(diagnostic.len(), FAILURE_DIAGNOSTIC_LIMIT);
        assert!(diagnostic.chars().all(|character| character == 'x'));

        let unicode_only = bounded_failure_diagnostic(&failed_bash_result(2, &oversized));
        assert!(unicode_only.len() <= FAILURE_DIAGNOSTIC_LIMIT);
        assert!(unicode_only.is_char_boundary(unicode_only.len()));
    }

    #[test]
    fn every_supported_failure_class_fingerprints_equivalent_rewrites() {
        let cases = [
            (
                failed_bash_result(126, "failed to execute probe-one"),
                failed_bash_result(126, "failed to execute probe-two"),
                "invocation",
            ),
            (
                failed_bash_result(127, "bash: rg: command not found"),
                failed_bash_result(127, "bash: ag: command not found"),
                "missing-command",
            ),
            (
                tool_error_result("read failed for old/a: No such file or directory"),
                tool_error_result("read failed for old/b: No such file or directory"),
                "wrong-path",
            ),
            (
                failed_bash_result(2, "usage: probe-one ARG"),
                failed_bash_result(2, "usage: probe-two ARG"),
                "usage",
            ),
        ];

        for (mut first, mut second, label) in cases {
            let mut progress = SessionProgress::default();
            let first_warning = progress.observe(
                &call("bash", json!({ "command": format!("{label}-one") })),
                &mut first,
            );
            let second_warning = progress.observe(
                &call("bash", json!({ "command": format!("{label}-two") })),
                &mut second,
            );
            assert!(first_warning.is_none());
            assert!(
                second_warning.is_some_and(|warning| warning.contains(label)),
                "{label} rewrites should share one semantic fingerprint"
            );
        }
    }

    #[tokio::test]
    async fn expected_diagnostic_test_failures_do_not_warn_or_gate_validation() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook {
            state: state.clone(),
        };
        let gate = ProgressGuardGate { state };
        let context = ToolContext::new(SessionId::new());
        let test = call("bash", json!({ "command": "cargo test" }));

        let mut failed = failed_bash_result(
            101,
            "failures:\n    tests::reproduces_bug\ntest result: FAILED. 1 failed",
        );
        hook.after_exec(&test, &tool_def("bash"), &mut failed, &context)
            .await;
        assert!(
            failed
                .result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .is_none(),
            "an initially failing test is code evidence, not command misuse"
        );
        assert!(matches!(
            gate.before_exec(test.clone(), &tool_def("bash"), &context)
                .await,
            BeforeToolDecision::Continue(_)
        ));

        let mut edit = result_value(json!({
            "path": "/workspace/src/lib.rs",
            "previous_content_hash": "before",
            "content_hash": "after",
        }));
        hook.after_exec(
            &call("edit_file", json!({ "path": "/workspace/src/lib.rs" })),
            &tool_def("edit_file"),
            &mut edit,
            &context,
        )
        .await;
        let mut diagnostic_after_edit = failed_bash_result(
            101,
            "failures:\n    tests::another_bug\ntest result: FAILED. 1 failed",
        );
        hook.after_exec(
            &test,
            &tool_def("bash"),
            &mut diagnostic_after_edit,
            &context,
        )
        .await;
        assert!(
            diagnostic_after_edit
                .result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .is_none(),
            "a new failing test after mutation is fresh diagnostic evidence"
        );
    }

    #[tokio::test]
    async fn distinct_failure_classes_and_success_break_the_equivalence_streak() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let observations = [
            failed_bash_result(127, "bash: rg: command not found"),
            failed_bash_result(1, "cat: absent: No such file or directory"),
            result(),
            failed_bash_result(127, "bash: ag: command not found"),
        ];

        for (index, mut observed) in observations.into_iter().enumerate() {
            hook.after_exec(
                &call("bash", json!({ "command": format!("probe-{index}") })),
                &tool_def("bash"),
                &mut observed,
                &context,
            )
            .await;
            assert!(
                observed
                    .result
                    .as_ref()
                    .and_then(|value| value.get("progress_guard_warning"))
                    .is_none(),
                "different evidence must not create an equivalent-failure warning"
            );
        }
    }

    #[tokio::test]
    async fn repeated_wrong_path_can_recover_through_a_checkpoint() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook {
            state: state.clone(),
        };
        let gate = ProgressGuardGate { state };
        let context = ToolContext::new(SessionId::new());

        for path in ["src/old.rs", "lib/old.rs"] {
            let mut failed = tool_error_result(&format!(
                "read failed for {path}: No such file or directory"
            ));
            hook.after_exec(
                &call("read_file", json!({ "path": path })),
                &tool_def("read_file"),
                &mut failed,
                &context,
            )
            .await;
        }
        assert!(matches!(
            gate.before_exec(
                call("read_file", json!({ "path": "lib/old.rs" })),
                &tool_def("read_file"),
                &context,
            )
            .await,
            BeforeToolDecision::Block { .. }
        ));

        let arguments = checkpoint_arguments("wrong path recovery");
        let mut checkpoint = result_value(json!({ "submitted": true }));
        hook.after_exec(
            &call(PROGRESS_CHECKPOINT_TOOL, arguments),
            &tool_def(PROGRESS_CHECKPOINT_TOOL),
            &mut checkpoint,
            &context,
        )
        .await;
        assert_eq!(checkpoint.result.unwrap()["accepted"], true);
        assert!(matches!(
            gate.before_exec(
                call("read_file", json!({ "path": "src/verified.rs" })),
                &tool_def("read_file"),
                &context,
            )
            .await,
            BeforeToolDecision::Continue(_)
        ));
    }

    #[tokio::test]
    async fn hook_warns_after_long_exploration_without_progress() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let mut last = result();

        for _ in 0..EXPLORATION_WITHOUT_PROGRESS_THRESHOLD {
            last = result();
            hook.after_exec(
                &call("read_file", json!({ "path": "/src/lib.rs" })),
                &tool_def("read_file"),
                &mut last,
                &context,
            )
            .await;
        }

        assert!(
            last.result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .and_then(Value::as_str)
                .is_some_and(|warning| warning.contains("investigation tools"))
        );
    }

    #[tokio::test]
    async fn hook_escalates_to_checkpoint_after_more_exploration() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let mut last = result();

        for i in 0..CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD {
            last = result();
            hook.after_exec(
                &call("read_file", json!({ "path": format!("/src/{i}.rs") })),
                &tool_def("read_file"),
                &mut last,
                &context,
            )
            .await;
        }

        assert!(
            last.result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .and_then(Value::as_str)
                .is_some_and(|warning| warning.contains("checkpoint recommended"))
        );
    }

    #[tokio::test]
    async fn checkpoint_warning_fires_once_for_the_unchanged_state() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook {
            state: state.clone(),
        };
        let context = ToolContext::new(SessionId::new());
        let mut warning_count = 0;
        let mut checkpoint_warning = String::new();

        for i in 0..(CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD + 12) {
            let mut out = result();
            hook.after_exec(
                &call("grep_files", json!({ "pattern": format!("needle{i}") })),
                &tool_def("grep_files"),
                &mut out,
                &context,
            )
            .await;
            if let Some(warning) = out
                .result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .and_then(Value::as_str)
                .filter(|warning| warning.contains("checkpoint recommended"))
            {
                warning_count += 1;
                checkpoint_warning = warning.to_string();
            }
        }

        assert_eq!(warning_count, 1);
        assert!(
            !checkpoint_warning.contains("tool_search"),
            "progress_checkpoint is always eager, so the warning must not prescribe a reveal round"
        );
        assert!(
            state
                .lock()
                .unwrap()
                .sessions
                .get(&context.session_id.to_string())
                .is_some_and(|progress| progress.checkpoint_recommended)
        );
    }

    #[tokio::test]
    async fn mutation_resets_exploration_warning_counter() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let mut last = result();

        for _ in 0..(EXPLORATION_WITHOUT_PROGRESS_THRESHOLD - 1) {
            hook.after_exec(
                &call("read_file", json!({ "path": "/src/lib.rs" })),
                &tool_def("read_file"),
                &mut result(),
                &context,
            )
            .await;
        }
        hook.after_exec(
            &call("edit_file", json!({ "path": "/src/lib.rs" })),
            &tool_def("edit_file"),
            &mut result(),
            &context,
        )
        .await;
        for _ in 0..(EXPLORATION_WITHOUT_PROGRESS_THRESHOLD - 1) {
            last = result();
            hook.after_exec(
                &call("read_file", json!({ "path": "/src/lib.rs" })),
                &tool_def("read_file"),
                &mut last,
                &context,
            )
            .await;
        }

        assert!(
            last.result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .is_none()
        );
    }

    #[tokio::test]
    async fn validation_resets_checkpoint_warning_counter() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let mut last = result();

        for i in 0..CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD {
            hook.after_exec(
                &call("read_file", json!({ "path": format!("/src/{i}.rs") })),
                &tool_def("read_file"),
                &mut result(),
                &context,
            )
            .await;
        }
        hook.after_exec(
            &call("bash", json!({ "command": "cargo test --all-features" })),
            &tool_def("bash"),
            &mut result(),
            &context,
        )
        .await;
        for i in 0..(EXPLORATION_WITHOUT_PROGRESS_THRESHOLD - 1) {
            last = result();
            hook.after_exec(
                &call("read_file", json!({ "path": format!("/src/after/{i}.rs") })),
                &tool_def("read_file"),
                &mut last,
                &context,
            )
            .await;
        }

        assert!(
            last.result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .is_none()
        );
    }

    #[tokio::test]
    async fn repeated_unchanged_validation_does_not_unlock_checkpoint_gate() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook {
            state: state.clone(),
        };
        let context = ToolContext::new(SessionId::new());
        let validation = call("bash", json!({ "command": "cargo test" }));

        hook.after_exec(&validation, &tool_def("bash"), &mut result(), &context)
            .await;
        for i in 0..CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD {
            hook.after_exec(
                &call("read_file", json!({ "path": format!("/src/{i}.rs") })),
                &tool_def("read_file"),
                &mut result(),
                &context,
            )
            .await;
        }
        hook.after_exec(&validation, &tool_def("bash"), &mut result(), &context)
            .await;

        assert!(
            state
                .lock()
                .unwrap()
                .sessions
                .get(&context.session_id.to_string())
                .is_some_and(|progress| progress.checkpoint_recommended),
            "an unchanged validation is not decisive progress"
        );
    }

    #[tokio::test]
    async fn externally_changed_read_makes_validation_fresh() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let validation = call("bash", json!({ "command": "cargo test" }));
        let read = call("read_file", json!({ "path": "/src/lib.rs" }));

        hook.after_exec(&validation, &tool_def("bash"), &mut result(), &context)
            .await;
        hook.after_exec(
            &read,
            &tool_def("read_file"),
            &mut result_value(json!({ "content": "before".repeat(200) })),
            &context,
        )
        .await;
        hook.after_exec(
            &read,
            &tool_def("read_file"),
            &mut result_value(json!({ "content": "after".repeat(200) })),
            &context,
        )
        .await;
        let mut after_external_change = result();
        hook.after_exec(
            &validation,
            &tool_def("bash"),
            &mut after_external_change,
            &context,
        )
        .await;

        assert!(
            after_external_change
                .result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .is_none()
        );
    }

    #[tokio::test]
    async fn workspace_state_revisit_warns_on_a_mutation_cycle() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let transitions = [("A", "B"), ("B", "C"), ("C", "A")];

        for (index, (previous, current)) in transitions.into_iter().enumerate() {
            let mut out = result_value(json!({
                "path": "/workspace/Cargo.toml",
                "previous_content_hash": previous,
                "content_hash": current,
            }));
            hook.after_exec(
                &call("edit_file", json!({ "path": "/workspace/Cargo.toml" })),
                &tool_def("edit_file"),
                &mut out,
                &context,
            )
            .await;

            let warning = out
                .result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .and_then(Value::as_str);
            if index < 2 {
                assert!(warning.is_none(), "new states are progress");
            } else {
                assert!(
                    warning.is_some_and(|text| text.contains("workspace state")),
                    "returning to A should expose the mutation cycle"
                );
            }
        }
    }

    #[tokio::test]
    async fn lockfile_updates_do_not_hide_a_manifest_state_cycle() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let transitions = [("A", "B"), ("B", "C"), ("C", "A")];

        for (index, (previous, current)) in transitions.into_iter().enumerate() {
            let mut edit = result_value(json!({
                "path": "/workspace/Cargo.toml",
                "previous_content_hash": previous,
                "content_hash": current,
            }));
            hook.after_exec(
                &call("edit_file", json!({ "path": "/workspace/Cargo.toml" })),
                &tool_def("edit_file"),
                &mut edit,
                &context,
            )
            .await;

            let warning = edit
                .result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .and_then(Value::as_str);
            if index < 2 {
                assert!(warning.is_none());
            } else {
                assert!(warning.is_some_and(|text| text.contains("workspace state")));
            }

            let mut update = result();
            hook.after_exec(
                &call(
                    "bash",
                    json!({ "command": "cargo update -p everruns-core --precise 0.17.7" }),
                ),
                &tool_def("bash"),
                &mut update,
                &context,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn lockfile_update_makes_repeated_validation_fresh() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let validation = call("bash", json!({ "command": "cargo check" }));

        hook.after_exec(&validation, &tool_def("bash"), &mut result(), &context)
            .await;
        hook.after_exec(
            &call(
                "bash",
                json!({ "command": "cargo update -p everruns-core --precise 0.17.7" }),
            ),
            &tool_def("bash"),
            &mut result(),
            &context,
        )
        .await;

        let mut after_update = result();
        hook.after_exec(&validation, &tool_def("bash"), &mut after_update, &context)
            .await;
        assert!(
            after_update
                .result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .is_none(),
            "validation after a lockfile mutation has new workspace evidence"
        );

        let mut unchanged_again = result();
        hook.after_exec(
            &validation,
            &tool_def("bash"),
            &mut unchanged_again,
            &context,
        )
        .await;
        assert!(
            unchanged_again
                .result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .is_some(),
            "a second validation without another mutation is redundant"
        );
    }

    #[tokio::test]
    async fn repeated_validation_on_unchanged_state_warns() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let validation = call("bash", json!({ "command": "cargo test" }));

        let mut first = result();
        hook.after_exec(&validation, &tool_def("bash"), &mut first, &context)
            .await;
        assert!(
            first
                .result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .is_none()
        );

        let mut repeated = result();
        hook.after_exec(&validation, &tool_def("bash"), &mut repeated, &context)
            .await;
        assert!(
            repeated
                .result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains("unchanged workspace state"))
        );

        let mut edit = result_value(json!({
            "path": "/workspace/src/lib.rs",
            "previous_content_hash": "A",
            "content_hash": "B",
        }));
        hook.after_exec(
            &call("edit_file", json!({ "path": "/workspace/src/lib.rs" })),
            &tool_def("edit_file"),
            &mut edit,
            &context,
        )
        .await;

        let mut after_progress = result();
        hook.after_exec(
            &validation,
            &tool_def("bash"),
            &mut after_progress,
            &context,
        )
        .await;
        assert!(
            after_progress
                .result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .is_none(),
            "the same validation is useful after the workspace changes"
        );
    }

    #[tokio::test]
    async fn semantic_progress_has_no_fixed_session_iteration_limit() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());

        for index in 0..256 {
            let mut out = result_value(json!({
                "path": "/workspace/src/lib.rs",
                "previous_content_hash": format!("state-{index}"),
                "content_hash": format!("state-{}", index + 1),
            }));
            hook.after_exec(
                &call("edit_file", json!({ "path": "/workspace/src/lib.rs" })),
                &tool_def("edit_file"),
                &mut out,
                &context,
            )
            .await;
            assert!(
                out.result
                    .as_ref()
                    .and_then(|value| value.get("progress_guard_warning"))
                    .is_none(),
                "each new state remains progress after iteration {index}"
            );
        }
    }

    #[tokio::test]
    async fn overlapping_file_reads_warn_and_semantic_navigation_resets_pressure() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());

        let mut warning = None;
        for offset in [350, 375, 422, 377] {
            let mut out = result();
            hook.after_exec(
                &call(
                    "read_file",
                    json!({
                        "path": "/workspace/src/runtime/mod.rs",
                        "offset": offset,
                        "limit": 80
                    }),
                ),
                &tool_def("read_file"),
                &mut out,
                &context,
            )
            .await;
            warning = out
                .result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
        }
        assert!(
            warning.is_some_and(|warning| {
                warning.contains("repeated overlapping reads")
                    && warning.contains("repo_map or repo_symbols")
            }),
            "the fourth overlapping read should redirect to semantic navigation"
        );

        hook.after_exec(
            &call(
                "repo_map",
                json!({
                    "path": "/workspace/src/runtime",
                    "query": "CodingCliSessionFileStore"
                }),
            ),
            &tool_def("repo_map"),
            &mut result(),
            &context,
        )
        .await;

        for offset in [500, 550, 600] {
            let mut out = result();
            hook.after_exec(
                &call(
                    "read_file",
                    json!({
                        "path": "/workspace/src/runtime/mod.rs",
                        "offset": offset,
                        "limit": 80
                    }),
                ),
                &tool_def("read_file"),
                &mut out,
                &context,
            )
            .await;
            assert!(
                out.result
                    .as_ref()
                    .and_then(|value| value.get("progress_guard_warning"))
                    .and_then(Value::as_str)
                    .is_none_or(
                        |warning| !warning.contains("reads of /workspace/src/runtime/mod.rs")
                    ),
                "semantic navigation should reset file-read pressure"
            );
        }
    }

    #[tokio::test]
    async fn mutation_preserves_overlapping_file_read_history() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());

        for offset in [350, 375, 422] {
            hook.after_exec(
                &call(
                    "read_file",
                    json!({
                        "path": "/workspace/src/runtime/mod.rs",
                        "offset": offset,
                        "limit": 80
                    }),
                ),
                &tool_def("read_file"),
                &mut result(),
                &context,
            )
            .await;
        }
        hook.after_exec(
            &call(
                "edit_file",
                json!({ "path": "/workspace/src/runtime/mod.rs" }),
            ),
            &tool_def("edit_file"),
            &mut result_value(json!({
                "path": "/workspace/src/runtime/mod.rs",
                "previous_content_hash": "before",
                "content_hash": "after"
            })),
            &context,
        )
        .await;

        let mut out = result();
        hook.after_exec(
            &call(
                "read_file",
                json!({
                    "path": "/workspace/src/runtime/mod.rs",
                    "offset": 377,
                    "limit": 48
                }),
            ),
            &tool_def("read_file"),
            &mut out,
            &context,
        )
        .await;
        assert!(
            out.result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .and_then(Value::as_str)
                .is_some_and(|warning| warning.contains("repeated overlapping reads")),
            "a mutation must not erase resource-level read history"
        );
    }

    #[tokio::test]
    async fn repeated_exploration_target_warns() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let mut last = result();

        for _ in 0..REPEATED_EXPLORATION_THRESHOLD {
            last = result();
            hook.after_exec(
                &call("read_file", json!({ "path": "/src/lib.rs", "offset": 10 })),
                &tool_def("read_file"),
                &mut last,
                &context,
            )
            .await;
        }

        assert!(
            last.result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .and_then(Value::as_str)
                .is_some_and(|warning| warning.contains("same investigation target"))
        );
    }

    #[tokio::test]
    async fn three_zero_evidence_searches_warn_even_when_queries_differ() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let mut last = result();

        for pattern in ["history", "ground", "session"] {
            last = result_value(json!({ "ok": true, "count": 0, "matches": [] }));
            hook.after_exec(
                &call("grep_files", json!({ "pattern": pattern })),
                &tool_def("grep_files"),
                &mut last,
                &context,
            )
            .await;
        }

        assert!(
            last.result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .and_then(Value::as_str)
                .is_some_and(|warning| warning.contains("zero matches"))
        );
    }

    #[tokio::test]
    async fn positive_search_evidence_resets_zero_result_streak() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());

        for count in [0, 0, 1, 0, 0] {
            let mut out = result_value(json!({ "ok": true, "count": count }));
            hook.after_exec(
                &call("repo_map", json!({ "query": format!("query-{count}") })),
                &tool_def("repo_map"),
                &mut out,
                &context,
            )
            .await;
            assert!(
                out.result
                    .as_ref()
                    .and_then(|value| value.get("progress_guard_warning"))
                    .is_none(),
                "a positive result should break the zero-evidence streak"
            );
        }
    }

    #[tokio::test]
    async fn repeated_truncated_exploration_warns_to_narrow_scope() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let mut last = result();

        for query in ["runtime", "capability"] {
            last = result_value(json!({ "ok": true, "count": 50, "truncated": true }));
            hook.after_exec(
                &call("repo_map", json!({ "query": query })),
                &tool_def("repo_map"),
                &mut last,
                &context,
            )
            .await;
        }

        assert!(
            last.result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .and_then(Value::as_str)
                .is_some_and(|warning| warning.contains("truncated"))
        );
    }

    #[tokio::test]
    async fn original_session_pattern_gets_interrupted_before_runaway_reads() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let mut warnings = Vec::new();

        let observe = |tool_call: ToolCall| {
            let hook = &hook;
            let context = &context;
            async move {
                let mut out = result();
                hook.after_exec(&tool_call, &tool_def(&tool_call.name), &mut out, context)
                    .await;
                out.result
                    .as_ref()
                    .and_then(|value| value.get("progress_guard_warning"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            }
        };

        // Same shape as the failed investigation: broad searches, then many
        // repeated reads of the callback-adjacent files, with no edit/test.
        let broad_searches = [
            "scheduled|schedule|signal_on_completion|callback|background",
            "spawn_background|signal_on_completion|scheduled_at",
            "cron|completion|task|background_run|Background|Task",
            "drain_finished_for_wake|wake_prompt|BackgroundRegistry",
            "SessionScheduleStore|schedule_store|create_schedule",
            "maybe_wake_for_background|TaskRegistryEvent",
        ];
        for pattern in broad_searches {
            if let Some(warning) = observe(call(
                "grep_files",
                json!({ "pattern": pattern, "path_pattern": "src/**/*.rs" }),
            ))
            .await
            {
                warnings.push(warning);
            }
        }
        for offset in [180, 388, 633, 940, 1370, 1540, 180, 388, 633] {
            if let Some(warning) = observe(call(
                "read_file",
                json!({ "path": "/repo/src/capabilities/background.rs", "offset": offset }),
            ))
            .await
            {
                warnings.push(warning);
            }
        }
        for offset in [1000, 1020, 1010, 1028, 1000, 1020, 1010, 1028, 1000] {
            if let Some(warning) = observe(call(
                "read_file",
                json!({ "path": "/repo/src/app/mod.rs", "offset": offset }),
            ))
            .await
            {
                warnings.push(warning);
            }
        }
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("investigation tools")),
            "first threshold should warn before the session keeps circling: {warnings:?}"
        );

        for i in 0..24 {
            if let Some(warning) = observe(call(
                "read_file",
                json!({ "path": "/repo/src/runtime.rs", "offset": 2100 + i }),
            ))
            .await
            {
                warnings.push(warning);
            }
        }
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("checkpoint recommended")),
            "checkpoint escalation should trigger by 48 read/search calls: {warnings:?}"
        );

        for _ in 0..REPEATED_EXPLORATION_THRESHOLD {
            if let Some(warning) = observe(call(
                "read_file",
                json!({ "path": "/repo/src/app/mod.rs", "offset": 1000 }),
            ))
            .await
            {
                warnings.push(warning);
            }
        }
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("same investigation target")),
            "semantic repetition should catch rereading the same range: {warnings:?}"
        );
    }

    #[tokio::test]
    async fn repeated_ci_polling_warns_toward_spawn_background() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let mut last = result();

        // The classic poll loop: delay-then-check, over and over. Different
        // probe commands still count — polling rarely repeats verbatim.
        let polls = [
            "gh pr checks 42",
            "sleep 30 && gh pr checks 42",
            "gh run list --limit 1",
            "gh pr view 42",
        ];
        for command in polls {
            last = result();
            hook.after_exec(
                &call("bash", json!({ "command": command })),
                &tool_def("bash"),
                &mut last,
                &context,
            )
            .await;
        }

        assert!(
            last.result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .and_then(Value::as_str)
                .is_some_and(|warning| warning.contains("spawn_background"))
        );
    }

    #[tokio::test]
    async fn semantic_polling_cycle_warns_across_heterogeneous_tools() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let cycle = [
            call("bash", json!({ "command": "gh pr checks 42" })),
            call("read_file", json!({ "path": "/tmp/synthetic-ci-note" })),
            call("get_task", json!({ "task_id": "task_ci" })),
            call("bash", json!({ "command": "gh run view 123" })),
        ];
        let mut warnings = Vec::new();

        for tool_call in cycle.into_iter().cycle().take(8) {
            let mut output = result();
            hook.after_exec(
                &tool_call,
                &tool_def(&tool_call.name),
                &mut output,
                &context,
            )
            .await;
            if let Some(warning) = output
                .result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .and_then(Value::as_str)
            {
                warnings.push(warning.to_string());
            }
        }

        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("spawn_background")),
            "a semantic polling cycle must be caught even when unrelated reads and task probes separate external checks: {warnings:?}"
        );
    }

    #[tokio::test]
    async fn one_off_task_and_ci_status_checks_do_not_warn() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());

        for tool_call in [
            call("list_tasks", json!({})),
            call("get_task", json!({ "task_id": "task_once" })),
            call("bash", json!({ "command": "gh pr checks 42" })),
        ] {
            let mut output = result();
            hook.after_exec(
                &tool_call,
                &tool_def(&tool_call.name),
                &mut output,
                &context,
            )
            .await;
            assert!(
                output
                    .result
                    .as_ref()
                    .and_then(|value| value.get("progress_guard_warning"))
                    .is_none(),
                "a one-off status check is legitimate"
            );
        }
    }

    #[tokio::test]
    async fn interleaved_work_resets_waiting_window() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());

        // Check CI, fix something, check again — legitimate, because real
        // progress clears the semantic window.
        for _ in 0..(WAITING_WINDOW_THRESHOLD * 2) {
            let mut check = result();
            hook.after_exec(
                &call("bash", json!({ "command": "gh pr checks 42" })),
                &tool_def("bash"),
                &mut check,
                &context,
            )
            .await;
            assert!(
                check
                    .result
                    .as_ref()
                    .and_then(|value| value.get("progress_guard_warning"))
                    .is_none()
            );
            hook.after_exec(
                &call("edit_file", json!({ "path": "/src/lib.rs" })),
                &tool_def("edit_file"),
                &mut result(),
                &context,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn repeated_git_status_warns() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook { state };
        let context = ToolContext::new(SessionId::new());
        let mut last = result();

        for _ in 0..REPEATED_STATUS_THRESHOLD {
            last = result();
            hook.after_exec(
                &call("bash", json!({ "command": "git status --short" })),
                &tool_def("bash"),
                &mut last,
                &context,
            )
            .await;
        }

        assert!(
            last.result
                .as_ref()
                .and_then(|value| value.get("progress_guard_warning"))
                .and_then(Value::as_str)
                .is_some_and(|warning| warning.contains("repeated git status"))
        );
    }
    // Stuck-session regression coverage (session_01a0ad27): ~400 `awk`
    // page reads of a single file never registered as exploration, so the
    // overlap gate, repetition detector, and checkpoint gate all stayed blind
    // while 14 copy-pasted checkpoints kept resetting the counters that did
    // exist. These tests fail until shell paging feeds the same gates as
    // read_file, checkpoints require progress, and the session budget exists.
    fn regression_warning_text(tool_result: &ToolResult) -> String {
        tool_result
            .result
            .as_ref()
            .and_then(|value| value.get("progress_guard_warning"))
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string()
    }

    fn regression_checkpoint_accepted(tool_result: &ToolResult) -> bool {
        tool_result
            .result
            .as_ref()
            .and_then(|value| value.get("accepted"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    }

    #[test]
    fn stuck_session_shell_paging_counts_as_exploration() {
        let path = "src/capabilities/session_coordination.rs";
        for command in [
            format!("awk 'NR>=750 && NR<=1250 {{printf \"%d:%s\\n\", NR, $0}}' {path}"),
            format!("head -n 50 {path}"),
            format!("tail -n +800 {path}"),
            format!("less {path}"),
            format!("more {path}"),
            format!("wc -l {path}"),
            format!("nl -ba {path}"),
            format!("cat {path}"),
            format!("python3 -c \"print(open('{path}').read())\""),
        ] {
            assert!(
                is_exploration_command(&command),
                "shell file read should count as exploration: {command}"
            );
        }
        assert!(!is_exploration_command("echo hi"));
        assert!(!is_exploration_command("sleep 300"));
        // A write through an interpreter is not a read; it must not be
        // misclassified as exploration.
        assert!(!is_exploration_command(
            "python3 -c \"open('src/generated.rs', 'w').write('x')\""
        ));
    }

    #[tokio::test]
    async fn stuck_session_awk_reads_feed_the_overlap_gate() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook {
            state: state.clone(),
        };
        let context = ToolContext::new(SessionId::new());
        let path = "src/capabilities/session_coordination.rs";
        // Sliding windows that all contain line 400, so every later read
        // overlaps all earlier ones without ever repeating one signature.
        let mut warnings = Vec::new();
        for start in [1u64, 50, 100, 150, 200, 250, 300, 350] {
            let end = start + 499;
            let command =
                format!("awk 'NR>={start} && NR<={end} {{printf \"%d:%s\\n\", NR, $0}}' {path}");
            let mut tool_result = result();
            hook.after_exec(
                &call("bash", json!({ "command": command })),
                &tool_def("bash"),
                &mut tool_result,
                &context,
            )
            .await;
            warnings.push(regression_warning_text(&tool_result));
        }
        assert!(
            warnings[..3].iter().all(|warning| warning.is_empty()),
            "early overlapping reads should stay quiet, got: {warnings:?}"
        );
        assert!(
            warnings[3].contains("overlap"),
            "fourth overlapping awk read should trip the overlap warning, got: {:?}",
            warnings[3]
        );
        assert!(
            warnings[3].contains("read_file"),
            "overlap warning on a shell read should point back at structured reads, got: {:?}",
            warnings[3]
        );
        assert!(
            warnings[7].contains("without semantic navigation"),
            "eighth read without navigation should require a checkpoint, got: {:?}",
            warnings[7]
        );
    }

    #[tokio::test]
    async fn rejected_checkpoint_does_not_block_new_diagnostics() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook {
            state: state.clone(),
        };
        let gate = ProgressGuardGate {
            state: state.clone(),
        };
        let context = ToolContext::new(SessionId::new());
        // Mirror the real loop: each checkpoint follows a fresh gated stretch
        // of reads, with no mutation or validation anywhere in between.
        for (round, label) in ["first pass notes", "second pass notes", "third pass notes"]
            .iter()
            .enumerate()
        {
            for i in 0..CHECKPOINT_WITHOUT_PROGRESS_THRESHOLD {
                let mut tool_result = result();
                let line = round * 10_000 + i + 1;
                hook.after_exec(
                    &call(
                        "bash",
                        json!({ "command": format!("sed -n '{line},{}p' src/capabilities/session_coordination.rs", line + 9) }),
                    ),
                    &tool_def("bash"),
                    &mut tool_result,
                    &context,
                )
                .await;
            }
            let mut checkpoint = result();
            hook.after_exec(
                &call(PROGRESS_CHECKPOINT_TOOL, checkpoint_arguments(label)),
                &tool_def(PROGRESS_CHECKPOINT_TOOL),
                &mut checkpoint,
                &context,
            )
            .await;
            if round < 2 {
                assert!(
                    regression_checkpoint_accepted(&checkpoint),
                    "checkpoint {} should be accepted",
                    round + 1
                );
            } else {
                assert!(
                    checkpoint.error.is_none()
                        && checkpoint.result.as_ref().is_some_and(|value| {
                            value["accepted"] == false
                                && value["status"] == "no_progress"
                                && value["message"].as_str().is_some_and(|message| {
                                    message.contains("two consecutive checkpoints")
                                })
                        }),
                    "third consecutive checkpoint without progress should be rejected, got: {}",
                    serde_json::to_string_pretty(&checkpoint)
                        .unwrap_or_else(|_| "<unserializable result>".to_string())
                );
            }
        }
        // A rejected checkpoint must not trap useful diagnostics.
        assert!(matches!(
            gate.before_exec(
                call("bash", json!({"command":"grep -R failure src"})),
                &tool_def("bash"),
                &context
            )
            .await,
            BeforeToolDecision::Continue(_)
        ));
    }

    #[tokio::test]
    async fn session_tool_budget_warns_when_validation_reaches_boundary() {
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook {
            state: state.clone(),
        };
        let context = ToolContext::new(SessionId::new());
        state
            .lock()
            .expect("progress guard state poisoned")
            .session_mut(&context.session_id.to_string())
            .tool_count = SESSION_TOOL_BUDGET_WARN - 1;

        let mut validation_result = result();
        hook.after_exec(
            &call("bash", json!({ "command": "cargo test" })),
            &tool_def("bash"),
            &mut validation_result,
            &context,
        )
        .await;
        assert!(
            regression_warning_text(&validation_result).contains("session tool budget warning"),
            "validation at the boundary should carry the session budget warning"
        );
        assert_eq!(
            state
                .lock()
                .expect("progress guard state poisoned")
                .session_mut(&context.session_id.to_string())
                .validation_count,
            1,
            "emitting the budget warning must not skip validation accounting"
        );

        let mut next_result = result();
        hook.after_exec(
            &call("bash", json!({ "command": "true" })),
            &tool_def("bash"),
            &mut next_result,
            &context,
        )
        .await;
        assert!(
            !regression_warning_text(&next_result).contains("session tool budget warning"),
            "session budget warning should fire only at the boundary"
        );
    }

    #[tokio::test]
    async fn long_session_warns_and_keeps_new_diagnostics_available() {
        // Literals must match SESSION_TOOL_BUDGET_WARN (400) and
        // new diagnostics remain available even after 800 calls.
        let state = Arc::new(Mutex::new(ProgressGuardState::default()));
        let hook = ProgressGuardHook {
            state: state.clone(),
        };
        let gate = ProgressGuardGate {
            state: state.clone(),
        };
        let context = ToolContext::new(SessionId::new());
        let mut warned_at = None;
        for i in 1..=800 {
            let mut tool_result = result();
            hook.after_exec(
                &call("bash", json!({ "command": "true" })),
                &tool_def("bash"),
                &mut tool_result,
                &context,
            )
            .await;
            if !regression_warning_text(&tool_result).is_empty() && warned_at.is_none() {
                warned_at = Some(i);
            }
        }
        assert_eq!(
            warned_at,
            Some(400),
            "session budget warning should fire exactly once at 400 calls"
        );
        assert!(
            matches!(
                gate.before_exec(
                    call(
                        "bash",
                        json!({ "command": "sed -n '1,50p' src/capabilities/session_coordination.rs" }),
                    ),
                    &tool_def("bash"),
                    &context,
                )
                .await,
                BeforeToolDecision::Continue(_)
            ),
            "new diagnostics stay available beyond the advisory threshold"
        );
        // Recovery stays possible: mutations are still allowed past the budget.
        assert!(
            matches!(
                gate.before_exec(
                    call(
                        "write_file",
                        json!({ "path": "src/fix.rs", "content": "fixed" }),
                    ),
                    &tool_def("write_file"),
                    &context,
                )
                .await,
                BeforeToolDecision::Continue(_)
            ),
            "mutations must stay allowed past the budget so the agent can land progress"
        );
    }
}
