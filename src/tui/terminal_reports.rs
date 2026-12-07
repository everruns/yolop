//! Out-of-band reports yolop sends its terminal between frames: OSC 7501
//! program status (with child records for the task tree and the OSC 9;4
//! indicator mirrored from the same value), the window title, OSC 7577 resume
//! commands, and desktop notifications.
//!
//! yolop drives its own event loop rather than tuika's `Runner`, so it uses
//! the custom-loop halves of the runner's reporting: [`StatusReporter`],
//! [`TaskReporter`], [`WindowTitle`], [`program_resume::Reporter`], and
//! [`Notifier`]. Each one sends only what changed and knows the protocol's
//! exit rule, so the host declares values here and never writes an escape
//! itself.

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Instant;

use tuika::term::attention::{Notification, Notifier, Protocol};
use tuika::term::program_resume::{self, Token};
use tuika::term::program_status::{
    BlockKind, Report, State, StatusReporter, StatusTask, TaskReporter, task_reports,
};
use tuika::term::title::WindowTitle;

/// The app name every top-level report carries.
const APP: &str = "yolop";

/// The OSC 7577 token, taken out of the environment once at startup.
static RESUME_TOKEN: OnceLock<Option<Token>> = OnceLock::new();

/// Take the terminal's OSC 7577 token out of the process environment.
///
/// The token is a credential: a child that inherits it could report a resume
/// command in yolop's name. yolop starts processes from many places (tools,
/// hooks, MCP servers, editors), so rather than scrubbing each `Command`, the
/// variable is removed from the environment before any of them exists.
///
/// Call once, first thing in `main`, while the process is still
/// single-threaded.
pub(crate) fn take_resume_token() {
    let token = Token::from_env();
    if std::env::var_os(program_resume::TOKEN_ENV).is_some() {
        // SAFETY: called at the top of `main`, before the crash reporter, the
        // worker thread, or the tokio runtime start, so no other thread can
        // read the environment concurrently.
        unsafe { std::env::remove_var(program_resume::TOKEN_ENV) };
    }
    let _ = RESUME_TOKEN.set(token);
}

/// The command and directory that bring this session back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResumeCommand {
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
}

/// Every out-of-band report for one interactive session.
pub(crate) struct TerminalReports<W: Write = io::Stdout> {
    out: W,
    status: StatusReporter,
    tasks: TaskReporter,
    title: WindowTitle,
    resume: Option<program_resume::Reporter>,
    notifier: Option<Notifier>,
    /// The turn-level state last declared, before the live detail is added.
    base: Option<Report>,
    /// What a working turn is doing now (`msg=`) and how far through its todo
    /// list it is (`progress=`). Applied only to `working`, so a blocked or
    /// finished record never carries a stale activity.
    activity: Option<String>,
    progress: Option<u8>,
}

impl TerminalReports<io::Stdout> {
    pub(crate) fn stdout() -> Self {
        let resume = RESUME_TOKEN
            .get()
            .cloned()
            .flatten()
            .map(program_resume::Reporter::new);
        Self::new(io::stdout(), resume)
    }
}

impl<W: Write> TerminalReports<W> {
    fn new(out: W, resume: Option<program_resume::Reporter>) -> Self {
        Self {
            out,
            status: StatusReporter::new().with_native_progress(true),
            tasks: TaskReporter::new(),
            title: WindowTitle::new(),
            resume,
            notifier: None,
            base: None,
            activity: None,
            progress: None,
        }
    }

    fn set_status(&mut self, report: Option<Report>) {
        self.base = report;
        self.send_status();
    }

    /// Send the declared state with the live detail merged in. The reporter
    /// drops a report equal to the last one, so calling this every frame
    /// costs nothing while nothing changed.
    fn send_status(&mut self) {
        let report = self.base.clone().map(|mut report| {
            if report.state() == State::Working {
                if let Some(activity) = &self.activity {
                    report = report.msg(activity);
                }
                if let Some(percent) = self.progress {
                    report = report.progress(percent);
                }
            }
            report
        });
        if let Err(error) = self.status.update(&mut self.out, report.as_ref()) {
            tracing::debug!("program status report failed: {error}");
        }
    }

    /// Update what the working turn is doing and its todo progress. Re-sent
    /// only when it changes the record.
    pub(crate) fn set_activity(&mut self, activity: Option<&str>, progress: Option<u8>) {
        self.activity = activity.and_then(status_line);
        self.progress = progress.map(|percent| percent.min(100));
        self.send_status();
    }

    pub(crate) fn working(&mut self) {
        self.set_status(Some(Report::new(State::Working).app(APP)));
    }

    /// Waiting on an approval; `action` says what for.
    pub(crate) fn blocked_permission(&mut self, action: &str) {
        self.set_status(Some(with_msg(
            Report::new(State::Blocked)
                .kind(BlockKind::Permission)
                .app(APP),
            Some(action),
        )));
    }

    /// The turn ended asking the user something.
    pub(crate) fn blocked_question(&mut self) {
        self.set_status(Some(with_msg(
            Report::new(State::Blocked)
                .kind(BlockKind::Question)
                .app(APP),
            Some("Waiting for your reply"),
        )));
    }

    pub(crate) fn done(&mut self) {
        self.set_status(Some(Report::new(State::Done).app(APP)));
    }

    /// The turn failed; `message` is the error, when there is one.
    pub(crate) fn error(&mut self, message: Option<&str>) {
        self.set_status(Some(with_msg(Report::new(State::Error).app(APP), message)));
    }

    /// A cancelled turn: the spec's `idle` for a program the user stopped.
    pub(crate) fn cancelled(&mut self) {
        let report = Report::new(State::Working).app(APP).cancelled();
        self.set_status(Some(report));
    }

    /// Report the task tree as child records under the top-level status.
    /// Sends only records that changed and clears tasks that left the tree.
    pub(crate) fn set_tasks(&mut self, tasks: &[StatusTask]) {
        let reports = task_reports(None, tasks);
        if let Err(error) = self.tasks.update(&mut self.out, &reports) {
            tracing::debug!("task status report failed: {error}");
        }
    }

    /// Show `title` in the window title, saving the terminal's own to restore.
    pub(crate) fn set_title(&mut self, title: &str) {
        if let Err(error) = self.title.set(&mut self.out, Some(title)) {
            tracing::debug!("window title update failed: {error}");
        }
    }

    /// Tell a pane-restoring terminal how to bring this session back. A no-op
    /// when the terminal offered no OSC 7577 token.
    pub(crate) fn set_resume(&mut self, command: ResumeCommand) {
        let Some(reporter) = self.resume.as_mut() else {
            return;
        };
        let mut report = program_resume::Report::resume(command.argv.iter().map(String::as_str));
        if let Some(cwd) = &command.cwd {
            report = report.cwd(cwd);
        }
        if let Err(error) = reporter.update(&mut self.out, &report) {
            tracing::debug!("resume report failed: {error}");
        }
    }

    /// The user deliberately ended the session: forget the resume command.
    pub(crate) fn clear_resume(&mut self) {
        if let Some(reporter) = self.resume.as_mut()
            && reporter.current().is_some()
            && let Err(error) = reporter.clear(&mut self.out)
        {
            tracing::debug!("resume clear failed: {error}");
        }
    }

    /// Pick the desktop-notification protocol, or `None` for off.
    pub(crate) fn set_notify_protocol(&mut self, protocol: Option<Protocol>) {
        self.notifier = protocol.map(Notifier::new);
    }

    /// Send a desktop notification, rate-limited to one every two seconds
    /// (the latest one held back goes out from [`Self::poll`]).
    pub(crate) fn notify(&mut self, notification: Notification) {
        if let Some(notifier) = self.notifier.as_mut()
            && let Err(error) = notifier.notify(&mut self.out, notification, Instant::now())
        {
            tracing::warn!("terminal notification failed: {error}");
        }
    }

    /// Deliver a held notification once its interval has passed. Called
    /// every loop iteration.
    pub(crate) fn poll(&mut self) {
        if let Some(notifier) = self.notifier.as_mut()
            && let Err(error) = notifier.poll(&mut self.out, Instant::now())
        {
            tracing::warn!("terminal notification failed: {error}");
        }
    }

    /// Hand the terminal to another program (the external editor): restore
    /// the user's title. The status record stays, the editor is part of the
    /// same work.
    pub(crate) fn suspend(&mut self) {
        let _ = self.title.finish(&mut self.out);
    }

    /// The terminal is back: re-send the resume command with a fresh time,
    /// as the spec asks, since the other program may have reported its own.
    pub(crate) fn resume(&mut self) {
        if let Some(reporter) = self.resume.as_mut()
            && let Err(error) = reporter.refresh(&mut self.out)
        {
            tracing::debug!("resume refresh failed: {error}");
        }
    }

    /// The exit rule: clear `working`/`blocked` records and child tasks, hide
    /// the OSC 9;4 indicator, restore the title. `done` and `error` stay for
    /// the user to see. Idempotent.
    pub(crate) fn finish(&mut self) {
        let _ = self.tasks.finish(&mut self.out);
        let _ = self.status.finish(&mut self.out);
        let _ = self.title.finish(&mut self.out);
    }
}

/// Longest `msg=` yolop sends: one glanceable line in a tab tooltip or
/// sidebar, well under the spec's 2048-byte cap.
const MAX_STATUS_MSG_CHARS: usize = 160;

/// Fold `text` into one control-free line for `msg=`: tuika refuses a report
/// whose text holds control characters, and an action or error message from
/// a tool can hold anything. `None` when nothing printable is left.
fn status_line(text: &str) -> Option<String> {
    let line = text
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if line.is_empty() {
        return None;
    }
    let mut chars = line.chars();
    let mut out: String = chars.by_ref().take(MAX_STATUS_MSG_CHARS).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    Some(out)
}

fn with_msg(report: Report, msg: Option<&str>) -> Report {
    match msg.and_then(status_line) {
        Some(line) => report.msg(&line),
        None => report,
    }
}

impl<W: Write> Drop for TerminalReports<W> {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuika::term::program_status::Report as StatusReport;

    fn reports(out: &mut Vec<u8>) -> TerminalReports<&mut Vec<u8>> {
        TerminalReports::new(out, None)
    }

    #[test]
    fn reports_status_changes_once_and_mirrors_native_progress() {
        let mut out = Vec::new();
        {
            let mut status = reports(&mut out);
            status.working();
            status.working();
            status.blocked_permission("rm -rf target");
            status.done();
        }
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.matches("state=working").count(), 1, "{out:?}");
        let blocked = status_reports(&out)
            .into_iter()
            .find(|report| report.state() == State::Blocked)
            .unwrap();
        assert_eq!(blocked.block_kind(), Some(BlockKind::Permission));
        assert_eq!(blocked.message(), Some("rm -rf target"));
        assert!(out.contains("\x1b]7501;state=done:app=yolop\x1b\\"));
        // OSC 9;4 follows the same value.
        assert!(out.contains("\x1b]9;4;3"), "{out:?}");
        // Done stays for the user on exit; only the indicator is hidden.
        assert!(!out.contains("state=clear"), "{out:?}");
    }

    /// Every OSC 7501 report in `out`, read back the way a terminal reads it.
    fn status_reports(out: &str) -> Vec<StatusReport> {
        out.split("\x1b]7501;")
            .skip(1)
            .filter_map(|rest| {
                let body = rest.split("\x1b\\").next()?;
                StatusReport::decode(body.as_bytes())
            })
            .collect()
    }

    #[test]
    fn working_carries_activity_and_todo_progress() {
        let mut out = Vec::new();
        {
            let mut status = reports(&mut out);
            status.working();
            status.set_activity(Some("Running · cargo test"), Some(40));
            // Unchanged detail sends nothing new.
            status.set_activity(Some("Running · cargo test"), Some(40));
            status.blocked_question();
            // Detail never leaks onto a blocked record.
            status.set_activity(Some("Thinking"), Some(80));
            status.error(Some("provider\nreturned 500"));
        }
        let out = String::from_utf8(out).unwrap();
        let sent = status_reports(&out);
        let working: Vec<_> = sent
            .iter()
            .filter(|report| report.state() == State::Working)
            .collect();
        assert_eq!(working.len(), 2, "{sent:?}");
        assert_eq!(working[1].message(), Some("Running · cargo test"));
        assert_eq!(working[1].percent(), Some(40));
        let blocked: Vec<_> = sent
            .iter()
            .filter(|report| report.state() == State::Blocked)
            .collect();
        assert_eq!(blocked.len(), 1, "{sent:?}");
        assert_eq!(blocked[0].block_kind(), Some(BlockKind::Question));
        assert_eq!(blocked[0].message(), Some("Waiting for your reply"));
        assert_eq!(blocked[0].percent(), None);
        let error = sent.last().unwrap();
        assert_eq!(error.state(), State::Error);
        // Control characters fold into one line instead of voiding the report.
        assert_eq!(error.message(), Some("provider returned 500"));
    }

    #[test]
    fn status_line_folds_and_truncates() {
        assert_eq!(status_line(" \t\n "), None);
        assert_eq!(status_line("a\u{1b}[31mb  c").as_deref(), Some("a [31mb c"));
        let long = "x".repeat(MAX_STATUS_MSG_CHARS + 5);
        let line = status_line(&long).unwrap();
        assert_eq!(line.chars().count(), MAX_STATUS_MSG_CHARS + 1);
        assert!(line.ends_with('…'));
    }

    #[test]
    fn exit_clears_live_work() {
        let mut out = Vec::new();
        {
            let mut status = reports(&mut out);
            status.working();
        }
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.ends_with("\x1b]7501;state=clear\x1b\\\x1b]9;4;0;0\x07"),
            "{out:?}"
        );
    }

    #[test]
    fn task_tree_becomes_child_records_and_clears_on_exit() {
        let mut out = Vec::new();
        {
            let mut status = reports(&mut out);
            status.set_tasks(&[StatusTask::new(
                "task-1",
                StatusReport::new(State::Working).title("Planner"),
            )]);
        }
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("id=task-1"), "{out:?}");
        assert!(out.contains("state=clear:id=task-1"), "{out:?}");
    }

    #[test]
    fn title_is_restored_on_exit() {
        let mut out = Vec::new();
        {
            let mut status = reports(&mut out);
            status.set_title("yolop · repo");
            status.set_title("yolop · repo");
        }
        let out = String::from_utf8(out).unwrap();
        assert_eq!(
            out,
            format!(
                "{}{}{}",
                tuika::term::title::encode_push(),
                tuika::term::title::encode("yolop · repo"),
                tuika::term::title::encode_pop()
            )
        );
    }

    #[test]
    fn resume_reports_are_signed_and_verify() {
        let token = Token::new("test-token-0123456789abcdef").unwrap();
        let mut out = Vec::new();
        {
            let mut status =
                TerminalReports::new(&mut out, Some(program_resume::Reporter::new(token.clone())));
            status.set_resume(ResumeCommand {
                argv: vec!["yolop".into(), "--session".into(), "abc".into()],
                cwd: Some("/tmp".into()),
            });
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(
            matches!(
                program_resume::verify(&out, &token, now),
                program_resume::Verdict::Accepted(_)
            ),
            "{:?}",
            program_resume::verify(&out, &token, now)
        );
    }

    #[test]
    fn notifications_need_a_protocol() {
        let mut out = Vec::new();
        {
            let mut status = reports(&mut out);
            status.notify(Notification::new("Yolop"));
            assert!(status.notifier.is_none());
            status.set_notify_protocol(Some(Protocol::Osc9));
            status.notify(Notification::new("Yolop").body("Turn completed"));
        }
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("\x1b]9;Yolop: Turn completed"), "{out:?}");
    }
}
