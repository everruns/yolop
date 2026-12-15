//! Host shell launch for every shell entry point.
//!
//! Commands run directly on the host with the user's OS account permissions.
//! Yolop does not contain them: like other minimal coding agents, isolation is
//! the job of the environment Yolop runs in (a container, VM, or dedicated
//! account). Structured file tools keep their own workspace boundary.

use std::path::Path;
use std::process::Stdio;
use tokio::process::Command;

/// Base shell invocation for the current platform, the single place the host
/// shell is chosen. Unix wraps the script in a bash login shell with errexit
/// and pipefail; Windows runs it through PowerShell.
pub(crate) fn command(cwd: &Path, script: &str) -> Command {
    #[cfg(windows)]
    {
        // `powershell.exe` (Windows PowerShell 5.1) ships in-box on every
        // supported Windows, so it needs no install step. `-Command` runs
        // inline script text and is exempt from the script-file execution
        // policy. If argument quoting ever bites, `-EncodedCommand` (base64
        // UTF-16LE) is the hardening path.
        let mut command = Command::new("powershell.exe");
        command
            .arg("-NoProfile")
            .arg("-NonInteractive")
            .arg("-Command")
            .arg(script)
            .current_dir(cwd);
        command
    }
    #[cfg(not(windows))]
    {
        let mut command = Command::new("bash");
        command
            .args(["-e", "-o", "pipefail", "-lc"])
            .arg(script)
            .current_dir(cwd);
        command
    }
}

pub(crate) type ChildOutput = Box<dyn tokio::io::AsyncRead + Unpin + Send>;

/// A running shell command with its output streams taken out for reading.
pub(crate) struct ShellChild {
    stdout: ChildOutput,
    stderr: ChildOutput,
    child: tokio::process::Child,
}

/// Start `command` with piped stdout and stderr in its own process group, so
/// a timeout or cancellation can reap pipeline children too.
pub(crate) fn spawn(mut command: Command) -> std::io::Result<ShellChild> {
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn()?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    Ok(ShellChild {
        stdout: Box::new(stdout),
        stderr: Box::new(stderr),
        child,
    })
}

impl ShellChild {
    /// Take stdout and stderr, leaving empty readers behind.
    pub(crate) fn take_output(&mut self) -> (ChildOutput, ChildOutput) {
        (
            std::mem::replace(&mut self.stdout, Box::new(tokio::io::empty())),
            std::mem::replace(&mut self.stderr, Box::new(tokio::io::empty())),
        )
    }

    pub(crate) fn id(&self) -> Option<u32> {
        self.child.id()
    }

    pub(crate) fn start_kill(&mut self) -> std::io::Result<()> {
        self.child.start_kill()
    }

    /// Wait for exit. `None` when the process ended without an exit code.
    pub(crate) async fn wait(&mut self) -> std::io::Result<Option<i32>> {
        self.child.wait().await.map(|status| status.code())
    }
}
