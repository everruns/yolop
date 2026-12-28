//! Bounded UI inbox projected from canonical work, separate from execution state.

use super::*;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use tuika::term::attention::{Notification, Protocol, Urgency};

#[derive(Clone, Debug)]
pub(super) enum Target {
    Task(SessionId, String),
    Recovery,
    Conversation,
}

pub(super) struct Notice {
    pub key: String,
    pub title: String,
    pub detail: String,
    pub target: Target,
}

/// The notification setting the workbench cycles through. `Auto` asks tuika
/// which protocol the terminal speaks (none inside tmux or Screen, which do
/// not forward them).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum NotifyChoice {
    #[default]
    Off,
    Auto,
    Fixed(Protocol),
}

impl NotifyChoice {
    const CYCLE: [NotifyChoice; 5] = [
        Self::Off,
        Self::Auto,
        Self::Fixed(Protocol::Osc9),
        Self::Fixed(Protocol::Osc777),
        Self::Fixed(Protocol::Osc99),
    ];

    pub fn next(self) -> Self {
        let index = Self::CYCLE.iter().position(|c| *c == self).unwrap_or(0);
        Self::CYCLE[(index + 1) % Self::CYCLE.len()]
    }

    /// The protocol to use, or `None` for off or an undetected terminal.
    pub fn protocol(self) -> Option<Protocol> {
        match self {
            Self::Off => None,
            Self::Auto => Protocol::detect(),
            Self::Fixed(protocol) => Some(protocol),
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::Off => "Off".into(),
            Self::Auto => match Protocol::detect() {
                Some(protocol) => format!("Auto ({})", protocol_label(protocol)),
                None => "Auto (terminal not recognised)".into(),
            },
            Self::Fixed(protocol) => protocol_label(protocol).into(),
        }
    }
}

fn protocol_label(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Osc9 => "OSC 9",
        Protocol::Osc777 => "OSC 777",
        Protocol::Osc99 => "OSC 99",
        _ => "terminal",
    }
}

#[derive(Default)]
pub(super) struct Attention {
    pub items: VecDeque<Notice>,
    seen: VecDeque<String>,
    pub focus: Option<bool>,
    /// Desktop notifications: off, or the escape the terminal speaks. Opt-in
    /// for this process, never sends prompt content.
    pub protocol: NotifyChoice,
    seeded: bool,
}

impl Attention {
    /// Returns whether a new item should notify. Acknowledgement does not
    /// forget its identity, so a registry refresh cannot recreate it.
    pub fn push(&mut self, mut notice: Notice) -> bool {
        notice.title = notice.title.chars().take(512).collect();
        notice.detail.truncate(
            notice
                .detail
                .floor_char_boundary((64 * 1024).min(notice.detail.len())),
        );
        if self.seen.contains(&notice.key) {
            return false;
        }
        self.seen.push_back(notice.key.clone());
        while self.seen.len() > 4096 {
            self.seen.pop_front();
        }
        self.items.push_front(notice);
        self.items.truncate(100);
        self.protocol != NotifyChoice::Off && self.focus == Some(false)
    }

    pub fn acknowledge(&mut self, key: &str) {
        self.items.retain(|notice| notice.key != key);
    }

    pub fn observe_tasks(&mut self, tasks: &session_tasks_view::TaskTree) -> bool {
        let mut notify = false;
        for row in &tasks.rows {
            let task = &row.task;
            if !task.state.is_terminal() && task.input_request.is_none() {
                continue;
            }
            let key = format!(
                "task:{}:{}:{}:{}:{}",
                task.session_id,
                task.id,
                task.attempt,
                task.state,
                task.input_request
                    .as_ref()
                    .map(
                        |request| Sha256::digest(serde_json::to_vec(request).unwrap_or_default())
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<String>()
                    )
                    .unwrap_or_default()
            );
            let detail = format!(
                "{}\nOwner: {}\nTask: {}\nState: {}\n{}\n{}",
                task.display_name,
                task.session_id,
                task.id,
                task.state,
                task.summary.as_deref().unwrap_or_default(),
                task.input_request
                    .as_ref()
                    .map(|request| serde_json::to_string_pretty(request).unwrap_or_default())
                    .unwrap_or_default()
            );
            notify |= self.push(Notice {
                key,
                title: format!(
                    "{} · {}",
                    task.display_name,
                    if task.input_request.is_some() {
                        "needs input".to_string()
                    } else {
                        task.state.to_string()
                    }
                ),
                detail,
                target: Target::Task(task.session_id, task.id.clone()),
            });
        }
        // Existing saved completions populate the inbox without desktop noise.
        let notify = self.seeded && notify;
        self.seeded = true;
        notify
    }
}

impl App {
    pub(super) fn record_attention(
        &mut self,
        key: String,
        title: &str,
        detail: String,
        target: Target,
    ) {
        if self.attention.push(Notice {
            key,
            title: title.into(),
            detail,
            target,
        }) {
            // These titles are yolop's own fixed wording, never prompt text.
            self.notify_attention(Some(title));
        }
    }

    /// The terminal is being handed to another program (the external editor)
    /// or released at exit: stop focus reports and restore the user's title.
    pub(crate) fn suspend_attention_reporting(&mut self) {
        self.focus_reporting = None;
        self.attention.focus = None;
        if let Some(reports) = self.reports.as_mut() {
            reports.suspend();
        }
    }

    /// The terminal is back: re-enable focus reports and refresh the resume
    /// command, which the other program may have replaced.
    pub(crate) fn resume_attention_reporting(&mut self) {
        self.set_attention_protocol();
        if let Some(reports) = self.reports.as_mut() {
            reports.resume();
        }
    }

    pub(super) fn set_attention_protocol(&mut self) {
        let protocol = self.attention.protocol.protocol();
        if let Some(reports) = self.reports.as_mut() {
            reports.set_notify_protocol(protocol);
        }
        if protocol.is_none() {
            self.focus_reporting = None;
            self.attention.focus = None;
            return;
        }
        if self.native_progress && self.focus_reporting.is_none() {
            match tuika::term::attention::FocusReporting::enable(std::io::stdout()) {
                Ok(guard) => self.focus_reporting = Some(guard),
                Err(error) => {
                    self.attention.protocol = NotifyChoice::Off;
                    if let Some(reports) = self.reports.as_mut() {
                        reports.set_notify_protocol(None);
                    }
                    self.workflow.notice = format!(
                        "Could not enable focus reporting: {error}. Inbox remains available."
                    );
                }
            }
            self.attention.focus = None;
        }
    }

    /// Raise a desktop notification while the terminal is unfocused. Task
    /// names can carry prompt text, so only yolop's own fixed wording goes in
    /// the body.
    pub(super) fn notify_attention(&mut self, title: Option<&str>) {
        if !self.native_progress || self.attention.focus != Some(false) {
            return;
        }
        let urgency = if title.is_some_and(|title| title.contains("needs")) {
            Urgency::Critical
        } else {
            Urgency::Normal
        };
        let notification = Notification::new("Yolop")
            .body(title.unwrap_or("Work needs attention. Open /attention in your session."))
            .urgency(urgency);
        if let Some(reports) = self.reports.as_mut() {
            reports.notify(notification);
        }
    }

    pub(super) fn observe_attention(&mut self) {
        if self.attention.observe_tasks(&self.session_tasks) {
            self.notify_attention(None);
        }
        if self.workflow.panel == Some(workflow::WorkflowPanel::Attention) {
            self.open_workbench(workflow::WorkflowPanel::Attention);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn notice(key: &str) -> Notice {
        Notice {
            key: key.into(),
            title: "Finished".into(),
            detail: "Evidence".into(),
            target: Target::Conversation,
        }
    }
    #[test]
    fn notify_choice_cycles_through_every_protocol_back_to_off() {
        let mut choice = NotifyChoice::Off;
        let mut seen = vec![choice];
        for _ in 0..5 {
            choice = choice.next();
            seen.push(choice);
        }
        assert_eq!(seen[1], NotifyChoice::Auto);
        assert_eq!(seen[5], NotifyChoice::Off);
        assert_eq!(NotifyChoice::Off.protocol(), None);
        assert_eq!(
            NotifyChoice::Fixed(Protocol::Osc99).protocol(),
            Some(Protocol::Osc99)
        );
        let labels: Vec<_> = seen[2..5].iter().map(|c| c.label()).collect();
        assert_eq!(labels, ["OSC 9", "OSC 777", "OSC 99"]);
        assert!(NotifyChoice::Auto.label().starts_with("Auto"));
    }

    #[test]
    fn inbox_deduplicates_acknowledged_items_and_notifies_only_known_blurred_focus() {
        let mut state = Attention {
            protocol: NotifyChoice::Fixed(Protocol::Osc9),
            ..Default::default()
        };
        assert!(!state.push(notice("a")));
        state.focus = Some(true);
        assert!(!state.push(notice("b")));
        state.focus = Some(false);
        assert!(state.push(notice("c")));
        state.acknowledge("c");
        assert!(!state.push(notice("c")));
        assert_eq!(state.items.len(), 2);
        for index in 0..5000 {
            state.push(notice(&index.to_string()));
        }
        assert_eq!(state.items.len(), 100);
        assert_eq!(state.seen.len(), 4096);
    }
}
