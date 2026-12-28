use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{
    Child, CommandBuilder, ExitStatus, MasterPty, NativePtySystem, PtySize, PtySystem,
};

pub struct TuiHarness {
    pub child: Box<dyn Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    output_rx: Receiver<Vec<u8>>,
    output: Vec<u8>,
    rows: u16,
    cols: u16,
    answer_cursor_queries: Arc<AtomicBool>,
    _session_dir: tempfile::TempDir,
    _home: tempfile::TempDir,
}

#[derive(Clone)]
pub struct TuiSpawnOptions {
    pub rows: u16,
    pub cols: u16,
    pub cursor_row: u16,
    /// How many `CSI 6n` cursor-position queries the harness answers before
    /// going silent, emulating an emulator that stops replying mid-session.
    /// `usize::MAX` (the default) answers every query like a real terminal.
    pub cursor_reply_budget: usize,
    /// Directory prepended to `PATH` for subprocess lookup in the spawned TUI.
    pub path_prefix: Option<PathBuf>,
    /// Pass `--inline` instead of using the default fullscreen renderer.
    pub inline: bool,
    /// Expect compact fullscreen work. The harness passes the opt-out when false
    /// so existing tests retain expanded transcript assertions.
    pub compact_work: bool,
    /// Workspace passed through `-C`; useful for real-binary containment tests.
    pub workspace: Option<PathBuf>,
    /// Tracing filter passed to the spawned binary.
    pub rust_log: Option<String>,
    pub editor: Option<String>,
    pub simulation: Option<(&'static str, PathBuf)>,
}

impl Default for TuiSpawnOptions {
    fn default() -> Self {
        Self {
            rows: 24,
            cols: 80,
            cursor_row: 1,
            cursor_reply_budget: usize::MAX,
            path_prefix: None,
            inline: true,
            compact_work: false,
            workspace: None,
            rust_log: None,
            editor: None,
            simulation: None,
        }
    }
}

impl TuiHarness {
    pub fn write_input(&mut self, bytes: &[u8]) {
        let mut writer = self.writer.lock().expect("lock pty writer");
        writer.write_all(bytes).expect("write pty input");
        writer.flush().expect("flush pty input");
    }

    /// Pause or resume the harness answering `CSI 6n` cursor-position
    /// queries. Pausing emulates a busy terminal emulator that stops
    /// replying (see `tui_survives_slow_cursor_position_reply_after_resize`).
    pub fn set_answer_cursor_queries(&self, answer: bool) {
        self.answer_cursor_queries.store(answer, Ordering::SeqCst);
    }

    /// The settings.toml the spawned TUI reads and writes.
    pub fn settings_path(&self) -> PathBuf {
        #[cfg(target_os = "macos")]
        {
            self._home
                .path()
                .join("Library/Application Support/yolop/settings.toml")
        }

        #[cfg(not(target_os = "macos"))]
        self._home.path().join(".config/yolop/settings.toml")
    }

    pub fn sessions_path(&self) -> PathBuf {
        self._session_dir.path().to_path_buf()
    }

    /// Directory where an interactive child writes tracing output.
    pub fn trace_logs_path(&self) -> PathBuf {
        #[cfg(target_os = "macos")]
        {
            self._home
                .path()
                .join("Library/Application Support/yolop/logs")
        }

        #[cfg(not(target_os = "macos"))]
        self._home.path().join(".local/share/yolop/logs")
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("resize pty");
        self.cols = cols;
        self.rows = rows;
    }

    pub fn wait_for_output(&mut self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.shows(needle) {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        self.shows(needle)
    }

    /// Whether the session has shown `needle` — either in the raw byte stream
    /// (which is how anything published into the terminal scrollback appears)
    /// or on the reconstructed screen grid.
    ///
    /// Both are needed because the split-footer renderer produces text two ways:
    /// a published transcript block is written as contiguous text, while the
    /// footer is painted cell by cell through ratatui's diff, so its words are
    /// separated by cursor-positioning escapes and never appear as a contiguous
    /// run of bytes.
    pub fn shows(&mut self, needle: &str) -> bool {
        self.drain_output();
        if self.output_text().contains(needle) {
            return true;
        }
        self.screen_lines().iter().any(|line| line.contains(needle))
    }

    pub fn wait_or_kill(&mut self, timeout: Duration) -> ExitStatus {
        if let Some(status) = wait_for_exit(&mut *self.child, timeout) {
            return status;
        }
        let _ = self.child.kill();
        panic!(
            "TUI did not exit within {:?}: {}",
            timeout,
            self.output_text()
        );
    }

    pub fn output_text(&mut self) -> String {
        self.drain_output();
        String::from_utf8_lossy(&self.output).into_owned()
    }

    /// Reconstruct the visible terminal grid after applying all captured ANSI
    /// control sequences. Use `clear_output` immediately before the action
    /// under test when that action follows a PTY resize.
    pub fn screen_lines(&mut self) -> Vec<String> {
        self.drain_output();
        let rows = NonZeroU16::new(self.rows).expect("harness rows are non-zero");
        let cols = NonZeroU16::new(self.cols).expect("harness cols are non-zero");
        let mut parser = vt100::Parser::new(rows, cols, 0);
        parser.process(&self.output);
        parser
            .screen()
            .contents()
            .lines()
            .map(ToOwned::to_owned)
            .collect()
    }

    /// Poll the reconstructed screen grid until `predicate` holds or `timeout`
    /// elapses, returning the final grid either way.
    ///
    /// A PTY resize makes the app emit several intermediate frames before it
    /// settles (the composer re-anchors to the new bottom row over more than one
    /// redraw). `wait_for_output` returns the instant a needle's bytes appear —
    /// which can be a mid-transition frame — so snapshotting `screen_lines`
    /// right after it races the final layout. Poll on the settled grid instead.
    pub fn wait_for_screen(
        &mut self,
        timeout: Duration,
        mut predicate: impl FnMut(&[String]) -> bool,
    ) -> Vec<String> {
        let deadline = Instant::now() + timeout;
        loop {
            let screen = self.screen_lines();
            if predicate(&screen) || Instant::now() >= deadline {
                return screen;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn clear_output(&mut self) {
        while self.output_rx.try_recv().is_ok() {}
        self.output.clear();
    }

    fn drain_output(&mut self) {
        while let Ok(chunk) = self.output_rx.try_recv() {
            self.output.extend_from_slice(&chunk);
        }
    }
}

impl Drop for TuiHarness {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
    }
}

pub fn spawn_tui_llmsim(binary: &PathBuf) -> TuiHarness {
    spawn_tui_llmsim_with(binary, TuiSpawnOptions::default())
}

pub fn spawn_tui_llmsim_with(binary: &PathBuf, options: TuiSpawnOptions) -> TuiHarness {
    spawn_tui_llmsim_with_settings(binary, options, "provider = \"llmsim\"\n")
}

pub fn spawn_tui_llmsim_with_settings(
    binary: &PathBuf,
    options: TuiSpawnOptions,
    settings_toml: &str,
) -> TuiHarness {
    let rows = options.rows;
    let cols = options.cols;
    let session_dir = tempfile::tempdir().expect("session tempdir");
    let home = tempfile::tempdir().expect("home tempdir");
    if options.simulation.is_none() {
        for settings_dir in [
            home.path().join(".config/yolop"),
            home.path().join("Library/Application Support/yolop"),
        ] {
            std::fs::create_dir_all(&settings_dir).expect("create settings dir");
            std::fs::write(settings_dir.join("settings.toml"), settings_toml)
                .expect("write settings");
        }
    }
    let pty_system = NativePtySystem::default();
    let pair = pty_system
        .openpty(PtySize {
            rows: options.rows,
            cols: options.cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");

    let mut cmd = CommandBuilder::new(binary);
    if let Some((scenario, steps)) = options.simulation {
        cmd.args([
            "--simulate",
            scenario,
            "--simulation-delay-ms",
            "0",
            "--simulation-steps",
        ]);
        cmd.arg(steps);
    } else {
        cmd.args(["--provider", "llmsim"]);
    }
    cmd.arg("--session-dir");
    cmd.arg(session_dir.path());
    if options.inline {
        cmd.arg("--inline");
    }
    if !options.inline && !options.compact_work {
        cmd.arg("--no-compact-work");
    }
    if let Some(workspace) = options.workspace {
        cmd.arg("-C");
        cmd.arg(workspace);
    }
    cmd.env("HOME", home.path());
    cmd.env("XDG_CONFIG_HOME", home.path().join(".config"));
    cmd.env("XDG_DATA_HOME", home.path().join(".local/share"));
    cmd.env("TERM", "xterm-256color");
    // A protocol fixture owns its palette; the invoking shell's preference
    // must not change the bytes or contrast the tests exercise.
    cmd.env("COLORTERM", "truecolor");
    cmd.env_remove("NO_COLOR");
    cmd.env_remove("VISUAL");
    if let Some(editor) = options.editor {
        cmd.env("EDITOR", editor);
    } else {
        cmd.env_remove("EDITOR");
    }
    if let Some(rust_log) = options.rust_log {
        cmd.env("RUST_LOG", rust_log);
    }
    if let Some(prefix) = options.path_prefix {
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let path =
            std::env::join_paths(std::iter::once(prefix).chain(std::env::split_paths(&inherited)))
                .expect("join PATH for TUI");
        cmd.env("PATH", path);
    }
    cmd.env_remove("OPENAI_API_KEY");
    cmd.env_remove("ANTHROPIC_API_KEY");
    cmd.env_remove("OPENROUTER_API_KEY");
    cmd.env_remove("GEMINI_API_KEY");
    cmd.env_remove("GOOGLE_API_KEY");
    cmd.env_remove("OLLAMA_BASE_URL");
    cmd.env_remove("OLLAMA_API_KEY");
    cmd.env_remove("CUSTOM_BASE_URL");
    cmd.env_remove("CUSTOM_API_KEY");
    cmd.env_remove("EVERRUNS_CLI_MODEL");
    cmd.env_remove("EVERRUNS_CLI_REASONING_EFFORT");

    let child = pair.slave.spawn_command(cmd).expect("spawn yolop TUI");
    drop(pair.slave);

    let writer = Arc::new(Mutex::new(
        pair.master.take_writer().expect("take pty writer"),
    ));
    let answer_cursor_queries = Arc::new(AtomicBool::new(true));

    // Real terminals answer every `CSI 6n` cursor-position query; ratatui's
    // inline viewport issues them at init, inside `insert_before` (via
    // `Terminal::clear`), and on resize. The reader thread plays terminal:
    // it tracks cursor-position writes and replies to queries with the
    // tracked row, unless paused or out of budget.
    let (output_tx, output_rx) = mpsc::channel();
    let mut reader = pair.master.try_clone_reader().expect("clone pty reader");
    let responder_writer = Arc::clone(&writer);
    let responder_enabled = Arc::clone(&answer_cursor_queries);
    let initial_cursor_row = options.cursor_row.clamp(1, options.rows.max(1));
    let tracked_cursor_row = Arc::new(AtomicUsize::new(initial_cursor_row as usize));
    let tracked_cursor_col = Arc::new(AtomicUsize::new(1));
    let reply_budget = AtomicUsize::new(options.cursor_reply_budget);
    thread::spawn(move || {
        const QUERY: &[u8] = b"\x1b[6n";
        let mut buf = [0_u8; 4096];
        // Carry the unmatched tail across reads so a query split between
        // chunks is still recognized.
        let mut pending: Vec<u8> = Vec::new();
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let chunk = &buf[..n];
            update_tracked_cursor_from_output(chunk, &tracked_cursor_row, &tracked_cursor_col);
            pending.extend_from_slice(chunk);
            let mut queries = 0;
            while let Some(at) = find_subsequence(&pending, QUERY) {
                pending.drain(..at + QUERY.len());
                queries += 1;
            }
            let keep = pending.len().min(QUERY.len() - 1);
            let tail: Vec<u8> = pending[pending.len() - keep..].to_vec();
            pending = tail;
            for _ in 0..queries {
                if !responder_enabled.load(Ordering::SeqCst) {
                    continue;
                }
                if reply_budget
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |budget| {
                        (budget > 0).then(|| budget.saturating_sub(1))
                    })
                    .is_err()
                {
                    continue;
                }
                let cursor_row = tracked_cursor_row.load(Ordering::SeqCst);
                let cursor_col = tracked_cursor_col.load(Ordering::SeqCst);
                let mut writer = responder_writer.lock().expect("lock pty writer");
                let _ = writer.write_all(format!("\x1b[{cursor_row};{cursor_col}R").as_bytes());
                let _ = writer.flush();
            }
            if output_tx.send(chunk.to_vec()).is_err() {
                break;
            }
        }
    });

    TuiHarness {
        child,
        master: pair.master,
        writer,
        output_rx,
        output: Vec::new(),
        rows,
        cols,
        answer_cursor_queries,
        _session_dir: session_dir,
        _home: home,
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn update_tracked_cursor_from_output(output: &[u8], row: &AtomicUsize, col: &AtomicUsize) {
    let mut i = 0;
    while i + 2 < output.len() {
        if output[i] != 0x1b || output[i + 1] != b'[' {
            i += 1;
            continue;
        }
        let start = i + 2;
        let mut end = start;
        while end < output.len() && !matches!(output[end], 0x40..=0x7e) {
            end += 1;
        }
        if end == output.len() {
            break;
        }
        let final_byte = output[end];
        if matches!(final_byte, b'H' | b'f') {
            let params = std::str::from_utf8(&output[start..end]).unwrap_or("");
            if !params.starts_with('?') {
                let mut parts = params.split(';');
                if let Some(row_value) = parts.next().filter(|value| !value.is_empty())
                    && let Ok(parsed_row) = row_value.parse::<usize>()
                {
                    row.store(parsed_row.max(1), Ordering::SeqCst);
                }
                if let Some(col_value) = parts.next().filter(|value| !value.is_empty())
                    && let Ok(parsed_col) = col_value.parse::<usize>()
                {
                    col.store(parsed_col.max(1), Ordering::SeqCst);
                }
            }
        }
        i = end + 1;
    }
}

pub fn wait_for_exit(child: &mut dyn Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().expect("poll child exit") {
            return Some(status);
        }
        thread::sleep(Duration::from_millis(20));
    }
    child.try_wait().expect("poll child exit")
}

pub fn assert_cursor_near_bottom(tui: &mut TuiHarness, rows: u16) {
    let minimum_row = rows.saturating_sub(2).max(1);
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let output = tui.output_text();
        if let Some((cursor_row, _)) = last_absolute_cursor_position(output.as_bytes())
            && cursor_row >= minimum_row
        {
            return;
        }
        if Instant::now() >= deadline {
            let output = tui.output_text();
            let cursor_row = last_absolute_cursor_position(output.as_bytes())
                .map(|(row, _)| row)
                .unwrap_or(0);
            panic!(
                "composer cursor should be near terminal bottom (row {cursor_row}, expected >= {minimum_row}): {output}"
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn max_absolute_cursor_position(output: &[u8]) -> Option<(u16, u16)> {
    let mut position = None;
    let mut i = 0;
    while i + 2 < output.len() {
        if output[i] != 0x1b || output[i + 1] != b'[' {
            i += 1;
            continue;
        }
        let start = i + 2;
        let mut end = start;
        while end < output.len() && !matches!(output[end], 0x40..=0x7e) {
            end += 1;
        }
        if end == output.len() {
            break;
        }
        let final_byte = output[end];
        if matches!(final_byte, b'H' | b'f') {
            let params = std::str::from_utf8(&output[start..end]).ok()?;
            if !params.starts_with('?') {
                let mut parts = params.split(';');
                let row = parts
                    .next()
                    .filter(|value| !value.is_empty())
                    .unwrap_or("1")
                    .parse::<u16>()
                    .ok();
                let col = parts
                    .next()
                    .filter(|value| !value.is_empty())
                    .unwrap_or("1")
                    .parse::<u16>()
                    .ok();
                if let (Some(row), Some(col)) = (row, col) {
                    position = Some((row, col));
                }
            }
        }
        i = end + 1;
    }
    position
}

pub fn last_absolute_cursor_position(output: &[u8]) -> Option<(u16, u16)> {
    max_absolute_cursor_position(output)
}
