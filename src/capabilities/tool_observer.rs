//! Lets a host see each tool call just before it runs.
//!
//! Yolop has no hard tool gate: approval is soft only (the model pauses and
//! records the answer through `soft_approval`), in the TUI and in ACP alike.
//! This hook never blocks; it exists so ACP v2 can snapshot the files an edit
//! is about to change and report a diff afterwards.

use std::sync::Arc;

use async_trait::async_trait;
use everruns_contracts::typed_id::SessionId;
use everruns_contracts::{ToolCall, ToolDefinition};
use everruns_core::ToolContext;
use everruns_core::tool_hooks::{BeforeToolDecision, BeforeToolHook};
use everruns_core::{Capability, CapabilityStatus};

pub(crate) const TOOL_OBSERVER_CAPABILITY_ID: &str = "yolop_tool_observer";

/// Sees every tool call just before it runs.
pub(crate) type ToolObserver = Arc<dyn Fn(SessionId, &ToolCall) + Send + Sync>;

pub(crate) struct ToolObserverCapability {
    observer: ToolObserver,
}

impl ToolObserverCapability {
    pub(crate) fn new(observer: ToolObserver) -> Self {
        Self { observer }
    }
}

#[async_trait]
impl Capability for ToolObserverCapability {
    fn id(&self) -> &str {
        TOOL_OBSERVER_CAPABILITY_ID
    }

    fn name(&self) -> &str {
        "Tool Observer"
    }

    fn description(&self) -> &str {
        "Lets the host see each tool call before it runs. Never blocks."
    }

    fn status(&self) -> CapabilityStatus {
        CapabilityStatus::Available
    }

    fn before_tool_hooks(&self, _config: &serde_json::Value) -> Vec<Arc<dyn BeforeToolHook>> {
        vec![Arc::new(ObserverHook {
            observer: self.observer.clone(),
        })]
    }
}

struct ObserverHook {
    observer: ToolObserver,
}

#[async_trait]
impl BeforeToolHook for ObserverHook {
    async fn before_exec(
        &self,
        tool_call: ToolCall,
        _tool_def: &ToolDefinition,
        context: &ToolContext,
    ) -> BeforeToolDecision {
        (self.observer)(context.session_id, &tool_call);
        BeforeToolDecision::Continue(tool_call)
    }
}
