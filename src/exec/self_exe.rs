//! Re-executing this yolop binary after it may have been replaced on disk.
//!
//! A long-lived session re-executes itself for the attached control child,
//! the `yolop` shim its shell sees, and coordinator thread hosts. An upgrade
//! (`brew upgrade`, `cargo install`, a rebuild) replaces the file under the
//! running process; on Linux `current_exe()` then reports `<path> (deleted)`,
//! which cannot be executed, and every one of those paths broke until restart.
//! On Linux `/proc/<pid>/exe` still resolves to the running image even after
//! the file was replaced, so the session keeps re-executing the exact binary it
//! runs, which also keeps the control protocol on both ends identical.

use std::path::PathBuf;

/// Linux's running image survives replacement. Other platforms return the
/// current executable's pathname.
pub(crate) fn reexec_path() -> std::io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let path = PathBuf::from(format!("/proc/{}/exe", std::process::id()));
        if path.exists() {
            return Ok(path);
        }
    }
    std::env::current_exe()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reexec_path_executes_this_binary() {
        let path = reexec_path().unwrap();
        let target = std::fs::canonicalize(&path).unwrap();
        assert_eq!(
            target,
            std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap()
        );
    }

    /// The failure this module exists for: copy a binary, start it, replace
    /// the file, and the `/proc/<pid>/exe` route still executes the original.
    /// The fixture is `sh`, not `sleep`: multicall coreutils (uutils) refuse to
    /// run when argv[0] or the deleted exe name is not the applet name.
    #[cfg(target_os = "linux")]
    #[test]
    fn proc_exe_survives_replacing_the_binary() {
        let Ok(sh) = which_sh() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("sleeper");
        std::fs::copy(&sh, &copy).unwrap();
        // `read` blocks on the open stdin pipe, keeping the child alive.
        let mut child = spawn_retrying_text_busy(&copy, "read x", true);
        std::fs::remove_file(&copy).unwrap();
        std::fs::write(&copy, b"not a binary").unwrap();
        let proc_exe = PathBuf::from(format!("/proc/{}/exe", child.id()));
        let reexec = spawn_retrying_text_busy(&proc_exe, "exit 0", false);
        let out = reexec.wait_with_output().unwrap();
        child.kill().unwrap();
        let _ = child.wait();
        assert!(
            out.status.success(),
            "{:?} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Another test thread forking while the copy's write fd is still open
    /// makes exec fail with ETXTBSY; the window closes once that child execs.
    #[cfg(target_os = "linux")]
    fn spawn_retrying_text_busy(
        program: &std::path::Path,
        script: &str,
        hold_stdin: bool,
    ) -> std::process::Child {
        for _ in 0..50 {
            let mut command = std::process::Command::new(program);
            command
                .args(["-c", script])
                .stderr(std::process::Stdio::piped());
            if hold_stdin {
                command.stdin(std::process::Stdio::piped());
            }
            match command.spawn() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                other => return other.unwrap(),
            }
        }
        panic!("{} stayed busy", program.display());
    }

    #[cfg(target_os = "linux")]
    fn which_sh() -> Result<PathBuf, ()> {
        ["/bin/sh", "/usr/bin/sh"]
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.exists())
            .ok_or(())
    }
}
