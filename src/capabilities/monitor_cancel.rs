//! Monitor cancellation for host surfaces (TUI task view, ACP session close).
//!
//! The model's `cancel_task` is upstream's `session_tasks` tool, which disarms
//! monitor schedules before settling (everruns#6061). Host surfaces cancel
//! without a tool context, so they use this helper with the same order:
//! record intent, disarm the schedule, then settle the task terminal.

use everruns_contracts::AgentLoopError;
use everruns_contracts::typed_id::ScheduleId;
use everruns_core::session_services::SessionScheduleStore;
use everruns_core::{SessionTask, SessionTaskRegistry, SessionTaskState, SessionTaskUpdate};
use serde_json::Value;

/// Record intent, disarm the linked schedule, then settle the task terminal.
pub(crate) async fn cancel_monitor_task(
    task: &SessionTask,
    registry: &dyn SessionTaskRegistry,
    schedule_store: &dyn SessionScheduleStore,
) -> everruns_contracts::error::Result<()> {
    let task_id = &task.id;
    let task = registry
        .request_cancel(task.session_id, task_id)
        .await?
        .ok_or_else(|| AgentLoopError::tool(format!("No task found with id: {task_id}")))?;
    let Some(schedule_id) = task
        .spec
        .get("schedule_id")
        .and_then(Value::as_str)
        .and_then(|raw| ScheduleId::parse(raw).ok())
    else {
        return Err(AgentLoopError::tool(format!(
            "Monitor {task_id} has no valid linked schedule_id; cancellation remains pending."
        )));
    };
    let schedule = schedule_store
        .cancel_schedule(task.session_id, schedule_id)
        .await
        .map_err(|_| {
            AgentLoopError::tool(format!(
                "Monitor {task_id} could not be disarmed; cancellation remains pending."
            ))
        })?;
    if schedule.enabled {
        return Err(AgentLoopError::tool(format!(
            "Monitor {task_id} cancellation did not disable its schedule; cancellation remains pending."
        )));
    }

    let canceled = registry
        .update(
            task.session_id,
            task_id,
            SessionTaskUpdate {
                state: Some(SessionTaskState::Canceled),
                summary: Some("Monitor canceled".into()),
                ..Default::default()
            },
        )
        .await?
        .ok_or_else(|| {
            AgentLoopError::tool(format!(
                "Monitor schedule was disarmed, but task {task_id} disappeared before its state was updated."
            ))
        })?;
    if canceled.state != SessionTaskState::Canceled {
        return Err(AgentLoopError::tool(format!(
            "Monitor {task_id} schedule was disarmed, but its task did not reach canceled state."
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use everruns::local::{LocalScheduleStore, LocalSessionTaskRegistry, SqliteDb};
    use everruns_capabilities::capabilities::SessionTasksCapability;
    use everruns_contracts::ToolCall;
    use everruns_contracts::typed_id::{PrincipalId, ScheduleId, SessionId};
    use everruns_core::session_schedule::SessionSchedule;
    use everruns_core::session_services::SessionScheduleStore;
    use everruns_core::tool_narration::ToolNarrationPhase;
    use everruns_core::{Capability, Tool, ToolContext, ToolExecutionResult};
    use everruns_core::{
        CreateSessionTask, SessionTaskRegistry, SessionTaskState, TASK_KIND_MONITOR, TaskWakePolicy,
    };
    use serde_json::json;
    use std::sync::Arc;

    struct FailingScheduleStore;

    #[async_trait]
    impl SessionScheduleStore for FailingScheduleStore {
        async fn create_schedule(
            &self,
            _session_id: SessionId,
            _description: String,
            _cron_expression: Option<String>,
            _scheduled_at: Option<chrono::DateTime<chrono::Utc>>,
            _timezone: String,
        ) -> everruns_contracts::error::Result<SessionSchedule> {
            unimplemented!()
        }

        async fn cancel_schedule(
            &self,
            _session_id: SessionId,
            _schedule_id: ScheduleId,
        ) -> everruns_contracts::error::Result<SessionSchedule> {
            Err(everruns_contracts::error::AgentLoopError::tool(
                "injected schedule cancellation failure",
            ))
        }

        async fn list_schedules(
            &self,
            _session_id: SessionId,
        ) -> everruns_contracts::error::Result<Vec<SessionSchedule>> {
            Ok(vec![])
        }

        async fn count_active_schedules(
            &self,
            _session_id: SessionId,
        ) -> everruns_contracts::error::Result<u32> {
            Ok(0)
        }

        async fn count_active_org_schedules(&self) -> everruns_contracts::error::Result<u32> {
            Ok(0)
        }
    }

    async fn monitor_fixture() -> (
        SessionId,
        ScheduleId,
        Arc<LocalSessionTaskRegistry>,
        Arc<LocalScheduleStore>,
    ) {
        let session_id = SessionId::from_seed(42);
        let db = SqliteDb::open_in_memory().expect("in-memory database");
        let registry = Arc::new(LocalSessionTaskRegistry::new(db.clone()).expect("task registry"));
        let schedules = Arc::new(
            LocalScheduleStore::new(db, 1, PrincipalId::from_seed(1)).expect("schedule store"),
        );
        let schedule = schedules
            .create_schedule(
                session_id,
                "scheduled check".into(),
                None,
                Some(chrono::Utc::now() + chrono::Duration::minutes(10)),
                "UTC".into(),
            )
            .await
            .expect("create schedule");
        registry
            .create(CreateSessionTask {
                session_id,
                id: Some("task_monitor".into()),
                kind: TASK_KIND_MONITOR.into(),
                display_name: "scheduled check".into(),
                spec: json!({"schedule_id": schedule.id.to_string()}),
                state: SessionTaskState::Running,
                links: Default::default(),
                wake_policy: TaskWakePolicy::Silent,
            })
            .await
            .expect("create monitor task");
        (session_id, schedule.id, registry, schedules)
    }

    fn cancel_task_tool() -> Box<dyn Tool> {
        SessionTasksCapability
            .tools()
            .into_iter()
            .find(|tool| tool.name() == "cancel_task")
            .expect("cancel_task tool")
    }

    #[test]
    fn upstream_session_task_tools_narrate_with_task_id() {
        let tool = SessionTasksCapability
            .tools()
            .into_iter()
            .find(|tool| tool.name() == "wait_task")
            .expect("wait_task tool");
        let call = ToolCall {
            id: "call-1".to_owned(),
            name: "wait_task".to_owned(),
            arguments: json!({ "task_id": "task_ci_watch" }),
        };
        let narration = tool
            .narrate(
                &call,
                ToolNarrationPhase::Started,
                None,
                everruns_core::tool_narration::ToolNarrationContext::default(),
            )
            .expect("narration");
        assert!(narration.contains("task_ci_watch"), "{narration}");
    }

    #[tokio::test]
    async fn cancel_monitor_reports_terminal_disarmed_state() {
        let (session_id, _, registry, schedules) = monitor_fixture().await;
        let tool = cancel_task_tool();
        let context = ToolContext::new(session_id)
            .with_session_task_registry(registry.clone())
            .with_schedule_store(schedules.clone());

        let result = tool
            .execute_with_context(json!({"task_id": "task_monitor"}), &context)
            .await;
        let ToolExecutionResult::Success(value) = result else {
            panic!("expected success: {result:?}");
        };

        assert_eq!(value["state"], "canceled");
        assert_eq!(value["terminal"], true);
        assert_eq!(value["disarmed"], true);
        assert_eq!(value["cancellation_pending"], false);
        assert_eq!(
            registry
                .get(session_id, "task_monitor")
                .await
                .expect("load task")
                .expect("monitor task")
                .state,
            SessionTaskState::Canceled
        );
        assert_eq!(
            schedules
                .count_active_schedules(session_id)
                .await
                .expect("count schedules"),
            0
        );
    }

    #[tokio::test]
    async fn cancel_monitor_does_not_claim_disarmed_when_schedule_cancel_fails() {
        let (session_id, _, registry, schedules) = monitor_fixture().await;
        let failing_schedules = Arc::new(FailingScheduleStore);
        let tool = cancel_task_tool();
        let context = ToolContext::new(session_id)
            .with_session_task_registry(registry.clone())
            .with_schedule_store(failing_schedules.clone());

        let result = tool
            .execute_with_context(json!({"task_id": "task_monitor"}), &context)
            .await;

        let ToolExecutionResult::ToolError(message) = result else {
            panic!("expected tool error: {result:?}");
        };
        assert!(
            message.contains("cancellation remains pending"),
            "{message}"
        );
        assert_eq!(
            registry
                .get(session_id, "task_monitor")
                .await
                .expect("load task")
                .expect("monitor task")
                .state,
            SessionTaskState::Running
        );
        assert_eq!(
            schedules
                .count_active_schedules(session_id)
                .await
                .expect("count schedules"),
            1
        );
    }

    #[tokio::test]
    async fn cancel_non_monitor_reports_cooperative_cancellation_as_pending() {
        let session_id = SessionId::from_seed(42);
        let registry = Arc::new(
            LocalSessionTaskRegistry::new(SqliteDb::open_in_memory().expect("in-memory database"))
                .expect("task registry"),
        );
        registry
            .create(CreateSessionTask {
                session_id,
                id: Some("task_external".into()),
                kind: "external_agent".into(),
                display_name: "remote work".into(),
                spec: json!({}),
                state: SessionTaskState::Running,
                links: Default::default(),
                wake_policy: TaskWakePolicy::Silent,
            })
            .await
            .expect("create external task");
        let tool = cancel_task_tool();
        let context = ToolContext::new(session_id).with_session_task_registry(registry);

        let result = tool
            .execute_with_context(json!({"task_id": "task_external"}), &context)
            .await;
        let ToolExecutionResult::Success(value) = result else {
            panic!("expected success: {result:?}");
        };

        assert_eq!(value["state"], "running");
        assert_eq!(value["terminal"], false);
        assert_eq!(value["cancellation_pending"], true);
        assert_eq!(value["task"]["id"], "task_external");
        assert_eq!(value["task"]["state"], value["state"]);
        assert_eq!(
            value["cancel_requested_at"],
            value["task"]["cancel_requested_at"]
        );
        assert!(value["messages"].is_array());
        assert!(value.get("disarmed").is_none());
    }

    #[tokio::test]
    async fn host_cancel_disarms_monitor_and_settles_task() {
        let (session_id, _, registry, schedules) = monitor_fixture().await;
        let task = registry
            .get(session_id, "task_monitor")
            .await
            .expect("load task")
            .expect("monitor task");

        cancel_monitor_task(&task, registry.as_ref(), schedules.as_ref())
            .await
            .expect("cancel monitor");

        let task = registry
            .get(session_id, "task_monitor")
            .await
            .expect("load task")
            .expect("monitor task");
        assert_eq!(task.state, SessionTaskState::Canceled);
        assert_eq!(
            schedules
                .count_active_schedules(session_id)
                .await
                .expect("count schedules"),
            0
        );
    }
}
