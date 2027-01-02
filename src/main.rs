// Entrypoint for the Yolop coding agent example.
// Decision: support both interactive TUI and a `--print` one-shot mode so the
// example is testable in CI and easy to demo against a real codebase.

mod auth;
mod capabilities;
mod config;
mod connectors;
mod control;
mod crash_report;
mod drivers;
mod editor;
mod event_usage;
mod exec;
mod extensions;
mod interaction;
mod models;
mod runtime;
mod session_state;
mod simulation;
mod tui;
mod utils;
mod version;
mod web;

#[cfg(test)]
mod testing;

use crate::capabilities::ClientUiContext;
use anyhow::{Context, Result};

// Force-link integration crates whose inventory registrations must survive
// LTO/dead-code elimination when we register capabilities explicitly.
extern crate everruns_integrations;
use clap::{ArgAction, Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use config::SettingsStore;
use config::mcp::{McpConfigScope, McpConfigStore};
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use crossterm::{execute, queue};
use everruns_contracts::typed_id::SessionId;
use everruns_core::{ContentPart, RuntimeMessageRole};
use runtime::{
    BuiltRuntime, DEFAULT_LOCAL_MODEL, ProviderChoice, ResolvedProviderChoice, resolve_for_settings,
};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tui::{App, COMPOSER_VIEWPORT_HEIGHT};
use tuika::term::capabilities::Capabilities;
use tuika::term::hyperlink::{HyperlinkBackend, LinkPolicy};
use tuika::term::terminal::{Terminal, TerminalOptions};

const MAX_INTERACTIVE_TRACE_LOGS: usize = 5;
const MAX_INTERACTIVE_TRACE_BYTES: u64 = 4 * 1024 * 1024;

struct BoundedTraceWriter {
    file: std::fs::File,
    remaining: u64,
}

impl BoundedTraceWriter {
    fn new(file: std::fs::File, max_bytes: u64) -> Self {
        Self {
            file,
            remaining: max_bytes,
        }
    }
}

impl Write for BoundedTraceWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let writable = bytes.len().min(self.remaining as usize);
        self.file.write_all(&bytes[..writable])?;
        self.remaining -= writable as u64;
        // Once capped, consume later trace events without growing the file or
        // surfacing write failures into the application being diagnosed.
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "yolop",
    version = version::VERSION_DETAILS,
    about = "Yolop coding agent, embedded terminal agent built on everruns-core"
)]
struct Cli {
    #[command(flatten)]
    simulation: simulation::Options,
    #[command(subcommand)]
    command: Option<Commands>,

    /// Internal one-shot control-plane child. The parent supplies anonymous
    /// pipes; this flag is never a public session-selection mechanism.
    #[arg(long = "__attached-control-child", hide = true)]
    attached_control_child: bool,

    /// Workspace root the agent operates inside (default: current dir)
    #[arg(short = 'C', long = "cwd")]
    cwd: Option<PathBuf>,

    /// Choose a base provider (auto-detected from env vars otherwise).
    /// A qualified --model reference selects its named provider.
    #[arg(long, value_enum)]
    provider: Option<ProviderArg>,

    /// Load a named profile from `profiles/<name>.toml` under the config
    /// directory (see `--config-dir`): an
    /// overlay of provider, model, approval, and worktree settings plus
    /// the profile's own capabilities, extensions, MCP servers, skills, and
    /// system-prompt instructions.
    #[arg(long, value_name = "NAME")]
    profile: Option<String>,

    /// Run as a coordinator: hand independent pieces of work to threads, each
    /// its own Yolop process in its own worktree, and follow them through.
    /// Uses the current settings and profile, models included. A session that
    /// already has threads resumes as a coordinator without the flag.
    #[arg(long, conflicts_with = "serve")]
    coordinator: bool,

    /// Select a provider-relative model id, menu label, or `provider/model`.
    /// Invalid explicit selections fail without substituting another model.
    #[arg(short, long)]
    model: Option<String>,

    /// Reasoning effort for model calls (validated against the model's
    /// supported values, e.g. minimal/low/medium/high). Applies to any
    /// provider whose selected model exposes a reasoning-effort setting.
    #[arg(long)]
    reasoning_effort: Option<String>,

    /// Stop waiting for cold MCP discovery after this many milliseconds.
    /// Pending servers keep connecting and expose tools on later turns.
    #[arg(long, value_name = "MS", conflicts_with = "acp", value_parser = clap::value_parser!(u64).range(0..=60000))]
    mcp_readiness_ms: Option<u64>,

    /// Print one answer. Use -p - to read the prompt from a pipe or redirected file.
    #[arg(short = 'p', long)]
    print: Option<String>,

    /// Attach one or more image files to the prompt. Separate multiple paths
    /// with commas or repeat the flag. Supported formats: png, jpeg, gif, webp.
    #[arg(
        long = "image",
        short = 'i',
        value_name = "FILE",
        value_delimiter = ',',
        num_args = 1..
    )]
    images: Vec<PathBuf>,

    /// Directory holding yolop's global configuration (settings, profiles,
    /// hooks, installed extensions). Defaults to `yolop` inside the platform
    /// config directory; `YOLOP_CONFIG_DIR` sets it for a whole shell. Point
    /// both this and `--data-dir` somewhere private to run an isolated yolop
    /// identity without moving `HOME`.
    #[arg(long = "config-dir", value_name = "PATH", global = true)]
    config_dir: Option<PathBuf>,

    /// Directory holding yolop's global data (sessions, logs, models, prompt
    /// history). Defaults to `yolop` inside the platform data directory;
    /// `YOLOP_DATA_DIR` sets it for a whole shell.
    #[arg(long = "data-dir", value_name = "PATH", global = true)]
    data_dir: Option<PathBuf>,

    /// Speak the Agent Client Protocol (ACP) over stdio instead of launching
    /// the TUI. Editors such as Zed spawn `yolop --acp` and drive it as an
    /// external agent. Builds one runtime per ACP session (cwd comes from the
    /// client); the `-C/--cwd`, `--print`, and `--session` flags are
    /// ignored in this mode. `--env-context` still applies as session
    /// defaults. See `knowledge/specs/acp.md`.
    #[arg(long, conflicts_with = "print")]
    acp: bool,

    /// Host an existing session headlessly: no terminal UI, only the messages
    /// that reach its inbox (`yolop sessions send`, a coordinator's brief) and
    /// its own background work. Coordinators start their threads this way.
    /// Requires `--session`; exits once idle for ten minutes, and is started
    /// again when new work arrives for a thread.
    #[arg(long, requires = "session", conflicts_with_all = ["print", "acp"])]
    serve: bool,

    /// Add an entry to the `<environment_context>` block of the system
    /// prompt, as `KEY=VALUE`. Repeatable; on duplicate keys the last
    /// occurrence wins. Keys must be 1-64 chars of `[A-Za-z0-9_.-]`
    /// starting with a letter or `_`, and must not collide with fixed
    /// capability fields (`cwd`, `shell`, `client_ui`, ...). Values appear
    /// in the prompt in cleartext, so do not pass secrets unless intended.
    /// Applies to interactive, `--print`, and `--acp` runs alike; in ACP
    /// sessions the protocol-detected `editor` entry wins over this flag.
    #[arg(long = "env-context", global = true, value_name = "KEY=VALUE")]
    env_context: Vec<String>,

    /// Do not offer the loopback provider setup page to ACP clients for this
    /// run. The page is on by default: an extra authentication method, plus a
    /// link posted when a session opens with no provider connected, because
    /// ACP has no secure way to ask for an API key. The `acp_setup_page = false`
    /// setting turns it off for every launch. See `knowledge/specs/acp.md`.
    #[arg(long = "no-acp-setup-page", requires = "acp")]
    no_acp_setup_page: bool,

    /// Resume a session by name or id, or start one under it when none exists.
    /// Without `--session`, a fresh id is generated each run.
    #[arg(long)]
    session: Option<String>,

    /// Directory where per-session folders are stored. Default: the
    /// platform-native user data directory (`$XDG_DATA_HOME/yolop/sessions/`
    /// on Linux, `~/Library/Application Support/yolop/sessions/` on macOS,
    /// `%APPDATA%\yolop\sessions\` on Windows).
    #[arg(long)]
    session_dir: Option<PathBuf>,

    /// Write the full session as an ATIF v1.7 trajectory JSON file to this
    /// path at end of run. Works interactively and with `-p/--print`; see
    /// `knowledge/specs/trajectory.md`.
    #[arg(long, value_name = "PATH")]
    trajectory_out: Option<PathBuf>,

    /// Render the interactive TUI as a split footer — a composer pinned to the
    /// bottom rows with the transcript above it — instead of using the default
    /// fullscreen alternate-screen renderer. Native terminal scrollback is
    /// available in this mode.
    #[arg(long)]
    inline: bool,

    /// Retain narration and tool output as ordinary transcript rows.
    ///
    /// Fullscreen only. By default Ctrl+O expands the latest work in fullscreen
    /// or opens its details in a temporary panel with --inline.
    #[arg(
        long = "no-compact-work",
        default_value_t = true,
        action = ArgAction::SetFalse,
        conflicts_with_all = ["inline", "print", "acp", "force_compact_work"]
    )]
    compact_work: bool,

    // Kept hidden because compact work is the default. Continuation commands
    // write it explicitly so their presentation remains stable across releases.
    #[arg(
        long = "compact-work",
        hide = true,
        conflicts_with_all = ["inline", "print", "acp", "compact_work"]
    )]
    force_compact_work: bool,

    /// Color theme for the interactive TUI. `yolop` (default) is yolop's own
    /// palette; other values select a bundled `tuika` preset (e.g.
    /// `solarized-dark`, `gruvbox-dark`, `dracula`, `light`). Persisted default
    /// comes from settings when unset.
    #[arg(long, value_name = "NAME")]
    theme: Option<String>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Connect a provider interactively, with hidden key entry or device sign-in.
    #[command(
        after_help = "Examples:\n  Choose a provider:\n    yolop login\n  Enter an Anthropic API key:\n    yolop login anthropic"
    )]
    Login { provider: Option<String> },
    /// Print version information.
    #[command(after_help = "Examples:\n  Print the version and build details:\n    yolop version")]
    Version,
    /// Add yolop into supported editors.
    Into(IntoCommand),
    /// Manage MCP servers in global settings or workspace `.mcp.json`.
    Mcp(McpArgs),
    /// Manage downloaded weights for the `local` provider.
    ///
    /// Named `weights` rather than `models` because `yolop models` is the
    /// user's model list (see `capabilities::model_list`); this command is
    /// about files on disk.
    Weights(WeightsArgs),
    /// Deterministic local helpers for scripts and agents (`utils rg` text
    /// search, more to come). Always installed, unlike external binaries.
    Utils(UtilsArgs),
}

#[derive(Args, Debug)]
struct McpArgs {
    #[command(subcommand)]
    command: Box<McpCommand>,
}

#[derive(Args, Debug)]
struct WeightsArgs {
    #[command(subcommand)]
    command: WeightsCommand,
}

#[derive(Args, Debug)]
struct UtilsArgs {
    #[command(subcommand)]
    command: UtilsCommand,
}

#[derive(Subcommand, Debug)]
enum UtilsCommand {
    /// Search text with an `rg` compatible subset of flags.
    ///
    /// Line oriented and UTF-8 only, using the same `ignore` walker and Rust
    /// regex engine as the agent search tool, so scripted results match
    /// interactive ones. Exit codes follow `rg`: 0 matches found, 1 no
    /// match, 2 error. Long help lists the supported flags; anything outside
    /// that subset (multiline, PCRE2, `--json`, `-t` types, binary search)
    /// needs a real `rg` install.
    #[command(
        after_help = "Examples:\n  Search with line numbers:\n    yolop utils rg -n hello src\n  List searched files:\n    yolop utils rg --files -g '*.rs'"
    )]
    Rg(Box<RgArgs>),
}

#[derive(Args, Debug)]
struct RgArgs {
    /// Pattern to search for (ORed with every `-e/--regexp` value).
    /// Required unless `--files` or `-e/--regexp` is given. With `--files`
    /// every positional is a PATH, so a lone positional is a path there.
    #[arg(
        value_name = "PATTERN",
        required_unless_present_any = ["files", "regexps"]
    )]
    pattern: Option<String>,

    /// Files or directories to search. Defaults to the current directory.
    #[arg(value_name = "PATH", default_value = ".")]
    paths: Vec<PathBuf>,

    /// Additional patterns to OR with the positional pattern.
    #[arg(short = 'e', long = "regexp", value_name = "PATTERN")]
    regexps: Vec<String>,

    /// List every file that would be searched instead of searching.
    #[arg(long = "files")]
    files: bool,

    /// Treat the pattern as a literal string, not a regex.
    #[arg(short = 'F', long = "fixed-strings")]
    fixed_strings: bool,

    /// Case insensitive search.
    #[arg(short = 'i', long = "ignore-case")]
    ignore_case: bool,

    /// Case insensitive only when the pattern is all lowercase.
    #[arg(short = 'S', long = "smart-case")]
    smart_case: bool,

    /// Force case sensitive search, overriding `-i` and `-S`.
    #[arg(short = 's', long = "case-sensitive")]
    case_sensitive: bool,

    /// Match whole words only.
    #[arg(short = 'w', long = "word-regexp")]
    word: bool,

    /// Match entire lines only.
    #[arg(short = 'x', long = "line-regexp")]
    line_regexp: bool,

    /// Report lines that do not match.
    #[arg(short = 'v', long = "invert-match")]
    invert_match: bool,

    /// Filter files with gitignore style globs. Repeatable.
    /// Globs without a slash match the file name.
    #[arg(short = 'g', long = "glob", value_name = "GLOB")]
    globs: Vec<String>,

    /// Search hidden files and directories.
    #[arg(long = "hidden")]
    hidden: bool,

    /// Ignore `.gitignore`, `.ignore`, and global excludes.
    #[arg(long = "no-ignore")]
    no_ignore: bool,

    /// Follow symbolic links.
    #[arg(short = 'L', long = "follow")]
    follow: bool,

    /// Descend at most NUM directories.
    #[arg(long = "max-depth", value_name = "NUM")]
    max_depth: Option<usize>,

    /// Repeat to search more: `-u` disables ignore files,
    /// `-uu` also shows hidden files.
    #[arg(short = 'u', long = "unrestricted", action = ArgAction::Count)]
    unrestricted: u8,

    /// Print only the paths of files with a match.
    #[arg(short = 'l', long = "files-with-matches")]
    files_with_matches: bool,

    /// Print per file match counts instead of matching lines.
    #[arg(short = 'c', long = "count")]
    count: bool,

    /// Print nothing, only report matches via the exit code.
    #[arg(short = 'q', long = "quiet")]
    quiet: bool,

    /// Stop each file after NUM matching lines.
    #[arg(short = 'm', long = "max-count", value_name = "NUM")]
    max_count: Option<u64>,

    /// Truncate printed content lines to NUM characters.
    #[arg(short = 'M', long = "max-columns", value_name = "NUM")]
    max_columns: Option<usize>,

    /// Show NUM lines before and after each match.
    #[arg(short = 'C', long = "context", value_name = "NUM")]
    context: Option<usize>,

    /// Show NUM lines before each match.
    #[arg(short = 'B', long = "before-context", value_name = "NUM")]
    before: Option<usize>,

    /// Show NUM lines after each match.
    #[arg(short = 'A', long = "after-context", value_name = "NUM")]
    after: Option<usize>,

    /// Show line numbers. Accepted for compatibility, on by default.
    #[arg(short = 'n', long = "line-number")]
    line_number: bool,

    /// Never show line numbers.
    #[arg(short = 'N', long = "no-line-number")]
    no_line_number: bool,

    /// Show the byte column of the first match on each line.
    #[arg(long = "column")]
    column: bool,

    /// `path:line:column:content` on every line. Implies line numbers.
    #[arg(long = "vimgrep")]
    vimgrep: bool,

    /// Always show the file path on each line.
    #[arg(short = 'H', long = "with-filename")]
    with_filename: bool,

    /// Never show the file path on each line.
    #[arg(short = 'I', long = "no-filename")]
    no_filename: bool,

    /// NUL separator for `--files`, `-l`, and `--count` output.
    #[arg(short = '0', long = "null")]
    null: bool,

    /// Accepted for compatibility with `rg` muscle memory, always plain
    /// output (this command never colors or paginates).
    #[arg(long = "color", value_name = "WHEN", default_value = "auto")]
    color: String,

    /// Accepted for compatibility, this command never prints headings.
    #[arg(long = "heading")]
    heading: bool,

    /// Accepted for compatibility, this command never prints headings.
    #[arg(long = "no-heading")]
    no_heading: bool,
}

impl RgArgs {
    fn into_options(self) -> utils::RgOptions {
        let mut patterns = Vec::new();
        // With `--files` there is no pattern: clap still parks the first
        // positional in `pattern`, so move it back to the paths.
        let mut paths = self.paths;
        let mut positional = self.pattern;
        if self.files
            && let Some(first) = positional.take()
        {
            let single_default = paths.len() == 1 && paths[0].as_os_str() == ".";
            if single_default {
                paths = vec![PathBuf::from(first)];
            } else {
                paths.insert(0, PathBuf::from(first));
            }
        }
        if let Some(pattern) = positional {
            patterns.push(pattern);
        }
        patterns.extend(self.regexps);
        utils::RgOptions {
            patterns,
            paths,
            files: self.files,
            fixed_strings: self.fixed_strings,
            ignore_case: self.ignore_case,
            smart_case: self.smart_case,
            case_sensitive: self.case_sensitive,
            word: self.word,
            line_regexp: self.line_regexp,
            invert_match: self.invert_match,
            globs: self.globs,
            hidden: self.hidden,
            no_ignore: self.no_ignore,
            follow: self.follow,
            max_depth: self.max_depth,
            unrestricted: self.unrestricted,
            files_with_matches: self.files_with_matches,
            count: self.count,
            quiet: self.quiet,
            max_count: self.max_count,
            max_columns: self.max_columns,
            max_lines: None,
            max_bytes: None,
            before: self.before.or(self.context).unwrap_or(0),
            after: self.after.or(self.context).unwrap_or(0),
            line_number: self.line_number || !self.no_line_number,
            column: self.column,
            vimgrep: self.vimgrep,
            with_filename: self.with_filename,
            no_filename: self.no_filename,
            null: self.null,
        }
    }
}

#[derive(Subcommand, Debug)]
enum WeightsCommand {
    /// List downloaded models and the disk they use.
    #[command(
        after_help = "Examples:\n  See which local models are downloaded:\n    yolop weights list"
    )]
    List,
    /// Download a model into the store.
    ///
    /// Specs are Hugging Face repos (`Qwen/Qwen3-8B`) or a GGUF file inside one
    /// (`unsloth/Qwen3-8B-GGUF::Qwen3-8B-Q4_K_M.gguf`).
    #[command(
        after_help = "Examples:\n  Download one GGUF file from a repo:\n    yolop weights pull unsloth/Qwen3-8B-GGUF::Qwen3-8B-Q4_K_M.gguf"
    )]
    Pull {
        /// Model spec to download.
        spec: String,
    },
    /// Delete a downloaded model and reclaim its disk.
    #[command(
        after_help = "Examples:\n  Free the disk used by a downloaded repo:\n    yolop weights rm Qwen/Qwen3-8B"
    )]
    Rm {
        /// Hugging Face repo to remove.
        repo: String,
    },
}

#[derive(Subcommand, Debug)]
enum McpCommand {
    /// Verify a server connection and list the tools it actually exposes.
    #[command(
        after_help = "Examples:\n  Verify an installed server after signing in:\n    yolop mcp test cloudflare"
    )]
    Test {
        /// Server name.
        name: String,
        /// Workspace root for workspace/effective config.
        #[arg(short = 'C', long = "cwd")]
        cwd: Option<PathBuf>,
    },
    /// List configured MCP servers.
    #[command(
        after_help = "Examples:\n  See effective servers and workspace stdio entries blocked before loading:\n    yolop mcp list\n\n  See only global servers:\n    yolop mcp list --scope global"
    )]
    List {
        /// Scope to inspect (`global`, `workspace`, or `effective`).
        #[arg(long, default_value = "effective")]
        scope: McpScopeArg,
        /// Workspace root for workspace/effective config.
        #[arg(short = 'C', long = "cwd")]
        cwd: Option<PathBuf>,
    },
    /// Show one configured MCP server.
    #[command(
        after_help = "Examples:\n  Inspect the effective entry for a server:\n    yolop mcp show github"
    )]
    Show {
        /// Server name.
        name: String,
        /// Scope to inspect (`global`, `workspace`, or `effective`).
        #[arg(long, default_value = "effective")]
        scope: McpScopeArg,
        /// Workspace root for workspace/effective config.
        #[arg(short = 'C', long = "cwd")]
        cwd: Option<PathBuf>,
    },
    /// Log in to a remote MCP server with the OAuth browser flow.
    #[command(
        after_help = "Examples:\n  Sign in to an OAuth-protected server:\n    yolop mcp login linear"
    )]
    Login {
        /// Server name.
        name: String,
        /// Workspace root for workspace/effective config.
        #[arg(short = 'C', long = "cwd")]
        cwd: Option<PathBuf>,
    },
    /// Add or replace an MCP server.
    #[command(
        after_help = "Examples:\n  Add a local stdio server:\n    yolop mcp add git --type stdio --command uvx --args mcp-server-git\n\n  Add a remote server for this workspace and sign in:\n    yolop mcp add linear --type http --url https://mcp.linear.app/mcp --scope workspace --login"
    )]
    Add {
        /// Scope to write (`global` or `workspace`).
        #[arg(long, default_value = "global")]
        scope: McpScopeArg,
        /// Server name.
        name: String,
        /// Transport type (`stdio`, `http`, or `sse`).
        #[arg(long = "type")]
        transport_type: String,
        /// Command for stdio servers.
        #[arg(long)]
        command: Option<String>,
        /// Command arguments for stdio servers. Repeat or comma-separate.
        #[arg(long, value_delimiter = ',', num_args = 0..)]
        args: Vec<String>,
        /// URL for http/sse servers.
        #[arg(long)]
        url: Option<String>,
        /// Header as KEY=VALUE. Repeat for multiple headers.
        #[arg(long = "header", value_parser = parse_key_value)]
        headers: Vec<(String, String)>,

        /// Environment variable as KEY=VALUE. Repeat for multiple entries.
        #[arg(long = "env", value_parser = parse_key_value)]
        env: Vec<(String, String)>,

        /// After saving, immediately start the OAuth browser login for the server.
        #[arg(long = "login")]
        login: bool,
        /// Auth mode (`bearer`, `oauth`, or `none`).
        #[arg(long)]
        auth_mode: Option<String>,
        /// OAuth provider id for auth-mode=oauth.
        #[arg(long)]
        oauth_provider_id: Option<String>,
        /// Disable the server immediately after adding it.
        #[arg(long, default_value_t = false)]
        disabled: bool,
        /// Workspace root when writing workspace config.
        #[arg(short = 'C', long = "cwd")]
        cwd: Option<PathBuf>,
    },
    /// Remove an MCP server.
    #[command(after_help = "Examples:\n  Delete a global server entry:\n    yolop mcp remove git")]
    Remove {
        /// Scope to write (`global` or `workspace`).
        #[arg(long, default_value = "global")]
        scope: McpScopeArg,
        /// Server name.
        name: String,
        /// Workspace root when writing workspace config.
        #[arg(short = 'C', long = "cwd")]
        cwd: Option<PathBuf>,
    },
    /// Enable an MCP server.
    #[command(
        after_help = "Examples:\n  Turn a disabled server back on:\n    yolop mcp enable git"
    )]
    Enable {
        /// Scope to write (`global` or `workspace`).
        #[arg(long, default_value = "global")]
        scope: McpScopeArg,
        /// Server name.
        name: String,
        /// Workspace root when writing workspace config.
        #[arg(short = 'C', long = "cwd")]
        cwd: Option<PathBuf>,
    },
    /// Disable an MCP server without deleting it.
    #[command(
        after_help = "Examples:\n  Stop loading a server but keep its entry:\n    yolop mcp disable git"
    )]
    Disable {
        /// Scope to write (`global` or `workspace`).
        #[arg(long, default_value = "global")]
        scope: McpScopeArg,
        /// Server name.
        name: String,
        /// Workspace root when writing workspace config.
        #[arg(short = 'C', long = "cwd")]
        cwd: Option<PathBuf>,
    },
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum McpScopeArg {
    Global,
    Workspace,
    Effective,
}

fn parse_key_value(value: &str) -> Result<(String, String), String> {
    let (key, val) = value
        .split_once('=')
        .ok_or_else(|| "expected KEY=VALUE".to_string())?;
    if key.trim().is_empty() {
        return Err("header key cannot be empty".to_string());
    }
    Ok((key.trim().to_string(), val.to_string()))
}

#[derive(Args, Debug)]
struct IntoCommand {
    #[command(subcommand)]
    target: IntoTarget,
}

#[derive(Subcommand, Debug)]
enum IntoTarget {
    /// Configure Buzz Desktop to launch yolop as a custom ACP harness.
    #[command(after_help = "Examples:\n  Register yolop in Buzz Desktop:\n    yolop into buzz")]
    Buzz(BuzzIntoArgs),
    /// Configure Paseo to launch yolop as a custom ACP provider.
    #[command(
        after_help = "Examples:\n  Register yolop in Paseo:\n    yolop into paseo\n\n  Overwrite an existing entry:\n    yolop into paseo --force"
    )]
    Paseo(PaseoIntoArgs),
    /// Configure Zed to launch yolop as a custom ACP agent.
    #[command(
        after_help = "Examples:\n  Register yolop as a Zed agent server:\n    yolop into zed"
    )]
    Zed(ZedIntoArgs),
}

#[derive(Args, Debug)]
struct BuzzIntoArgs {
    /// Replace the custom harness instead of preserving its env/extra fields.
    #[arg(long)]
    force: bool,
}

#[derive(Args, Debug)]
struct PaseoIntoArgs {
    /// Replace an existing `agents.providers.yolop` entry instead of preserving its env/extra fields.
    #[arg(long)]
    force: bool,
}

#[derive(Args, Debug)]
struct ZedIntoArgs {
    /// Replace an existing `agent_servers.yolop` entry instead of preserving its env/extra fields.
    #[arg(long)]
    force: bool,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
enum ProviderArg {
    Anthropic,
    Meta,
    Codex,
    Openai,
    Google,
    Openrouter,
    Mistral,
    Fireworks,
    Vercel,
    Cloudflare,
    Mai,
    Ollama,
    /// In-process inference, no external server. Requires a build with the
    /// `local-inference` feature: the accelerated release binaries
    /// (`yolop-<target>-metal` / `-cuda`), not the default one or Homebrew.
    Local,
    /// Generic OpenAI-compatible endpoint (CUSTOM_BASE_URL / saved base URL).
    Custom,
    #[value(name = "llmsim", alias = "sim")]
    Sim,
}

fn provider_name_for_arg(arg: ProviderArg) -> &'static str {
    match arg {
        ProviderArg::Anthropic => "anthropic",
        ProviderArg::Meta => "meta",
        ProviderArg::Codex => "codex",
        ProviderArg::Openai => "openai",
        ProviderArg::Google => "google",
        ProviderArg::Openrouter => "openrouter",
        ProviderArg::Mistral => "mistral",
        ProviderArg::Fireworks => "fireworks",
        ProviderArg::Vercel => "vercel",
        ProviderArg::Cloudflare => "cloudflare",
        ProviderArg::Mai => "mai",
        ProviderArg::Ollama => "ollama",
        ProviderArg::Local => "local",
        ProviderArg::Custom => "custom",
        ProviderArg::Sim => "llmsim",
    }
}

/// Resolution order: explicit `--provider` flag > persisted settings >
/// env-var auto-detection. Model and reasoning-effort flags layer on top
/// of whichever base was chosen.
/// Reject a provider this build cannot serve, before the runtime starts.
///
/// `local` resolves in every build so the picker and settings stay
/// feature-independent. The inference engine is temporarily removed in all
/// builds (see src/drivers/local.rs), so fail fast here instead of mid-turn
/// with the driver registry's "No driver registered for provider type".
fn ensure_provider_is_built_in(provider: &ProviderChoice) -> Result<()> {
    if matches!(provider, ProviderChoice::Local { .. }) {
        anyhow::bail!(
            "local inference is temporarily disabled for security in this build, so \
             `--provider local` cannot run. The engine returns once upstream ships a \
             fixed mistralrs release (candle-core 0.11.1+ / zip 9.0.5+)."
        );
    }
    Ok(())
}

fn pick_provider(cli: &Cli, settings: &SettingsStore) -> Result<(ProviderChoice, Vec<String>)> {
    let snapshot = settings.snapshot();
    let cli_reasoning_effort = runtime::normalize_reasoning_effort(cli.reasoning_effort.clone());
    let mut notes = Vec::new();

    let resolved = if let Some(arg) = cli.provider {
        resolve_for_settings(provider_name_for_arg(arg), &snapshot)
            .expect("ProviderArg names are always valid")
    } else if snapshot.default_provider.as_deref() == Some("local")
        && cli.model.is_none()
        && (cli.acp || uses_interactive_renderer(cli))
    {
        // Keep setup reachable without sending work to a different paid account.
        notes.push(
            "Local inference is suspended. Using offline mode until you choose /provider.".into(),
        );
        resolve_for_settings("llmsim", &snapshot)?
    } else if let Some(saved) = snapshot.default_provider.as_deref() {
        match resolve_for_settings(saved, &snapshot) {
            Ok(resolved) => resolved,
            Err(err) => {
                eprintln!("yolop: ignoring saved provider `{saved}`: {err}");
                let auto = ProviderChoice::from_env_or_settings(&snapshot);
                resolve_for_settings(auto.provider_name(), &snapshot).unwrap_or(
                    ResolvedProviderChoice {
                        choice: auto,
                        source: runtime::ModelResolutionSource::ProviderDefault,
                        notes: vec![],
                    },
                )
            }
        }
    } else {
        let auto = ProviderChoice::from_env_or_settings(&snapshot);
        resolve_for_settings(auto.provider_name(), &snapshot).unwrap_or(ResolvedProviderChoice {
            choice: auto,
            source: runtime::ModelResolutionSource::ProviderDefault,
            notes: vec![],
        })
    };

    let base = resolved.choice;
    let selected = if let Some(model) = &cli.model {
        capabilities::model_list::resolve_reference(
            model,
            &snapshot,
            Some(&base),
            cli_reasoning_effort.as_deref(),
        )?
    } else {
        notes.extend(resolved.notes);
        base
    };
    let selected = match (selected, cli_reasoning_effort) {
        (
            ProviderChoice::Anthropic {
                model,
                reasoning_effort,
            },
            effort,
        ) => ProviderChoice::Anthropic {
            model,
            reasoning_effort: effort.or(reasoning_effort),
        },
        (
            ProviderChoice::Meta {
                model,
                reasoning_effort,
            },
            effort,
        ) => ProviderChoice::Meta {
            model,
            reasoning_effort: effort.or(reasoning_effort),
        },
        (
            ProviderChoice::OpenAi {
                model,
                reasoning_effort,
            },
            effort,
        ) => ProviderChoice::OpenAi {
            model,
            reasoning_effort: effort.or(reasoning_effort),
        },
        (
            ProviderChoice::Codex {
                model,
                reasoning_effort,
            },
            effort,
        ) => ProviderChoice::Codex {
            model,
            reasoning_effort: effort.or(reasoning_effort),
        },
        (
            ProviderChoice::Google {
                model,
                base_url,
                reasoning_effort,
            },
            effort,
        ) => ProviderChoice::Google {
            model,
            base_url,
            reasoning_effort: effort.or(reasoning_effort),
        },
        (
            ProviderChoice::OpenRouter {
                model,
                base_url,
                reasoning_effort,
            },
            effort,
        ) => ProviderChoice::OpenRouter {
            model,
            base_url,
            reasoning_effort: effort.or(reasoning_effort),
        },
        (
            ProviderChoice::Ollama {
                model,
                base_url,
                reasoning_effort,
            },
            effort,
        ) => ProviderChoice::Ollama {
            model,
            base_url,
            reasoning_effort: effort.or(reasoning_effort),
        },
        (
            ProviderChoice::Custom {
                model,
                reasoning_effort,
            },
            effort,
        ) => ProviderChoice::Custom {
            model,
            reasoning_effort: effort.or(reasoning_effort),
        },
        (other, _) => other,
    };
    Ok((selected, notes))
}

fn main() -> Result<()> {
    // Before anything else, while the process is single-threaded: take the
    // terminal's OSC 7577 resume token out of the environment so no child
    // process inherits it.
    tui::terminal_reports::take_resume_token();
    // First: the crash reporter below, and the CLI registry that builds the
    // command line, both resolve global paths, so the directory overrides have
    // to be known before either runs.
    config::paths::init_from_args(std::env::args_os());

    // Windows caps the main-thread stack at 1 MiB. The entry future (settings
    // load → runtime build → TUI/print loop) is large enough to overflow that,
    // though it fits comfortably in the 8 MiB default Linux and macOS give the
    // main thread. Run the whole program on a thread with an explicit large
    // stack so every platform behaves like the generous default, and give the
    // tokio worker threads a matching stack for deep async work spawned onto
    // them.
    let crash_reporter = crash_report::CrashReporter::install();
    let worker_crash_reporter = crash_reporter.clone();
    let worker = std::thread::Builder::new()
        .name("yolop-main".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .thread_stack_size(8 * 1024 * 1024)
                .enable_all()
                .build()
                .expect("build tokio runtime")
                .block_on(async_main(&worker_crash_reporter))
        })
        .expect("spawn yolop main thread");
    join_worker(worker, &crash_reporter)
}

fn join_worker<T>(
    worker: std::thread::JoinHandle<T>,
    crash_reporter: &crash_report::CrashReporter,
) -> T {
    match worker.join() {
        Ok(result) => result,
        Err(payload) => {
            if let Some(session_id) = crash_reporter.session_id() {
                // Session IDs are opaque local locators, not credentials; emitting
                // one here is intentional so users can recover a crashed session.
                eprintln!("yolop: crashed session id: {session_id}");
            }
            if let Some(path) = crash_reporter.report_path() {
                eprintln!("yolop: crash report written to {}", path.display());
            }
            std::panic::resume_unwind(payload)
        }
    }
}

/// Render a clap parse failure, listing the valid subcommands when the user
/// named one that does not exist.
///
/// Clap's own message is `unrecognized subcommand '<x>'` followed by a usage
/// line whose `[COMMAND]` is a placeholder, so it never says what the real
/// commands are. A caller that guesses wrong learns nothing and has to fetch
/// `--help` separately, which is a wasted round trip for a human and several
/// for an agent. Every other error keeps clap's own rendering and exit code.
fn exit_with_cli_error(err: clap::Error, root: &clap::Command) -> ! {
    if err.kind() == clap::error::ErrorKind::InvalidSubcommand
        && let Some((path, names)) = unknown_subcommand_context(root)
        && !names.is_empty()
    {
        eprint!("{err}");
        eprintln!("Available `{path}` commands:");
        for name in names {
            eprintln!("  {name}");
        }
        std::process::exit(2);
    }
    err.exit()
}

/// Walk the real argv down the command tree to the group that owns the
/// unrecognized name, and return that group's path and its subcommand names.
/// Flags and their values are skipped: only positionals can name a subcommand.
fn unknown_subcommand_context(root: &clap::Command) -> Option<(String, Vec<String>)> {
    let mut command = root;
    let mut path = vec![root.get_name().to_string()];
    for arg in std::env::args().skip(1) {
        if arg.starts_with('-') {
            continue;
        }
        match command
            .get_subcommands()
            .find(|sub| sub.get_name() == arg || sub.get_all_aliases().any(|alias| alias == arg))
        {
            // A known subcommand: descend and keep looking.
            Some(sub) => {
                path.push(sub.get_name().to_string());
                command = sub;
            }
            // The first name that does not match is the failure; `command` owns it.
            None => {
                let names = command
                    .get_subcommands()
                    .filter(|sub| !sub.is_hide_set())
                    .map(|sub| sub.get_name().to_string())
                    .collect();
                return Some((path.join(" "), names));
            }
        }
    }
    None
}

async fn async_main(crash_reporter: &crash_report::CrashReporter) -> Result<()> {
    if let Some(args) = control::endpoint_client_args()? {
        let exit_code = control::run_endpoint_client(args).await?;
        if exit_code != 0 {
            std::process::exit(exit_code);
        }
        return Ok(());
    }
    let cli_registry = detached_cli_registry(None)?;
    let root = cli_registry.augment(Cli::command())?;
    let mut matches = match root.clone().try_get_matches() {
        Ok(matches) => matches,
        Err(err) => exit_with_cli_error(err, &root),
    };
    let cli_registry = match matches.get_one::<PathBuf>("session_dir") {
        Some(directory) => detached_cli_registry(Some(directory.clone()))?,
        None => cli_registry,
    };
    if let Some(invocation) = cli_registry.invocation(&matches)? {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("error")),
            )
            .with_ansi(true)
            .with_writer(trace_writer(false))
            .init();
        if matches.get_flag("attached_control_child") {
            return control::run_control_child(invocation.request).await;
        }
        return invocation.execute().await;
    }
    let mut cli = Cli::from_arg_matches_mut(&mut matches)?;
    if cli.simulation.enabled() {
        cli.provider = Some(ProviderArg::Sim);
    }
    let interactive = uses_interactive_renderer(&cli);
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("error")),
        )
        .with_ansi(trace_ansi_enabled(&cli))
        .with_writer(trace_writer(interactive))
        .init();

    if cli.attached_control_child {
        anyhow::bail!("attached control accepts only a contributed CLI capability command");
    }

    if let Some(command) = cli.command {
        if matches!(command, Commands::Login { .. }) {
            anyhow::ensure!(!cli.simulation.enabled(), "login is disabled in simulation");
        }
        return run_command(command, cli.profile.as_deref()).await;
    }

    // Fall back to an unwritable scratch path when no platform config dir
    // is resolvable (minimal containers, CI without HOME). `SettingsStore`
    // loads to defaults when the file does not exist, and writes will
    // error visibly via `/setup` rather than killing
    // startup — keeps `--print` usable in stripped-down environments.
    let settings_path = config::default_settings_path().unwrap_or_else(|| {
        eprintln!(
            "yolop: no platform config dir resolvable — settings will not persist across runs"
        );
        std::path::PathBuf::from("/dev/null/yolop/settings.toml")
    });
    let settings = Arc::new(match cli.profile.as_deref() {
        Some(profile) => SettingsStore::open_with_profile(settings_path, profile)?,
        None => SettingsStore::open(settings_path),
    });
    for warning in settings.profile_warnings() {
        eprintln!("yolop: {warning}");
    }
    if let (Some(name), Some(path)) = (
        settings.active_profile_name(),
        settings.active_profile_path(),
    ) {
        eprintln!("yolop: profile `{name}` loaded from {}", path.display());
    }
    let provider_was_explicit = cli.provider.is_some() || cli.model.is_some();
    let (provider, notes) = pick_provider(&cli, &settings)?;
    ensure_provider_is_built_in(&provider)?;
    // Startup must leave local recovery controls reachable, even offline.
    // Only an explicit print request needs validation before session creation.
    if !cli.acp && cli.print.is_some() && cli.model.is_some() {
        capabilities::model_discovery::check_print_model(
            &provider,
            &settings.snapshot(),
            &settings,
        )
        .await?;
    }
    for note in notes {
        eprintln!("yolop: {note}");
    }
    // Operator environment context: repeatable KEY=VALUE, last wins on
    // duplicate keys. Parse failures are hard errors in every mode.
    let extra_environment_context = capabilities::host::merge_env_context_pairs(&cli.env_context)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let resume_session_id = match cli.session.as_deref() {
        Some(raw) => Some(
            raw.parse()
                .map_err(|e| anyhow::anyhow!("invalid --session id `{raw}`: {e}"))?,
        ),
        None => None,
    };
    let sessions_dir = match cli.session_dir.clone() {
        Some(p) => p,
        None => runtime::session_log::default_sessions_dir()?,
    };
    let cwd = resolve_workspace_root(cli.cwd.clone(), resume_session_id, &sessions_dir)?;

    // ACP mode builds runtimes per session (cwd arrives via `session/new`), so
    // it bypasses the up-front runtime build and the TUI.
    if cli.acp {
        if cli.trajectory_out.is_some() {
            eprintln!("yolop: --trajectory-out is ignored in --acp mode");
        }
        // On by default: an editor user with no key in the agent's environment
        // has no other way to connect an API-key provider. The flag turns it off
        // for one run; the setting turns it off for every editor launch, which
        // is what matters when the editor owns the spawn arguments.
        let setup_page = !cli.simulation.enabled()
            && !cli.no_acp_setup_page
            && settings.snapshot().acp_setup_page_enabled();
        return editor::acp::run_stdio(
            provider,
            provider_was_explicit,
            settings,
            sessions_dir,
            setup_page,
            extra_environment_context,
            cli.coordinator,
            cli.simulation,
        )
        .await;
    }

    if let Some(prompt) = &mut cli.print {
        if prompt == "-" {
            if io::stdin().is_terminal() {
                anyhow::bail!("pipe a prompt into yolop -p - or pass the prompt after -p");
            }
            *prompt = io::read_to_string(io::stdin().lock()).context("read prompt from stdin")?;
        }
        if prompt.trim().is_empty() && cli.images.is_empty() {
            anyhow::bail!("empty prompt. Pass text after -p or pipe it into yolop -p -");
        }
    }

    // Only the interactive TUI can apply terminal-side commands (overlays,
    // transcript clear, quit), so only it enables `ClientCommandsCapability`.
    // `--print` is one-shot and never dispatches them.
    let interactive = cli.print.is_none() && !cli.serve;
    // Captured before `settings` is moved into the runtime build below; used to
    // resolve the TUI theme once the runtime is ready.
    let saved_theme = settings.snapshot().theme().map(str::to_string);
    // A person opening a thread that a headless host holds takes it over: the
    // host yields between turns, since only one process may write a session log.
    if let (Some(session_id), false) = (resume_session_id, cli.serve) {
        let store = capabilities::CoordinationStore::open(&sessions_dir)?;
        if store.request_release(session_id)? {
            eprintln!("yolop: waiting for the background host to hand this session over");
            if !store.take_over(session_id, SERVE_HANDOVER_TIMEOUT).await? {
                // Opened from a coordinator's board: go back to it rather than
                // leaving the person at a shell.
                if let Ok(coordinator) = std::env::var(RETURN_SESSION_ENV) {
                    eprintln!(
                        "yolop: the thread is still busy in a background host; returning to its coordinator"
                    );
                    return switch_session(&coordinator, None);
                }
                anyhow::bail!(
                    "session {session_id} is still busy in a background host; try again once its turn ends"
                );
            }
        }
    }
    let serve_release = cli.serve.then(|| Arc::new(tokio::sync::Notify::new()));
    if cli.serve {
        // A headless host is restarted automatically, so it records the
        // command groups it starts, and stops those its predecessor left.
        exec::group_ledger::reap_dead_hosts(&sessions_dir);
        exec::group_ledger::enable(&sessions_dir)?;
    }
    let runtime = runtime::build_with_options(
        cwd,
        provider,
        resume_session_id,
        sessions_dir,
        settings,
        runtime::BuildOptions {
            simulation: cli.simulation.clone(),
            client_commands: interactive,
            mcp_readiness_budget: cli.mcp_readiness_ms.map(std::time::Duration::from_millis),
            client_ui: if interactive {
                ClientUiContext::Tui
            } else {
                ClientUiContext::Print
            },
            session_kind: if cli.serve {
                runtime::session_log::SessionKind::Automated
            } else if interactive {
                runtime::session_log::SessionKind::Interactive
            } else {
                runtime::session_log::SessionKind::Print
            },
            initial_prompt: cli.print.clone(),
            extra_environment_context,
            serve_release: serve_release.clone(),
            coordinator: cli.coordinator,
            ..Default::default()
        },
    )
    .await?;
    crash_reporter.set_session_id(runtime.handles.session_id.to_string());

    // Resolve the interactive TUI theme: the `--theme` flag wins, else the
    // persisted `theme` setting. Done before the print-mode branch so a bad
    // `--theme` is rejected in every mode; the override only affects the TUI
    // (print/ACP never read it), so setting it here is otherwise harmless.
    if let Some(name) = cli.theme.as_deref() {
        // An explicit flag is a hard error when unknown.
        let theme = tui::fullscreen::resolve_theme(name).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown --theme `{name}`; expected one of: {}",
                tui::fullscreen::theme_names().join(", ")
            )
        })?;
        tui::fullscreen::set_theme_override(theme);
    } else if let Some(name) = saved_theme.as_deref() {
        // A persisted value is best-effort: warn and fall back rather than
        // refusing to start (e.g. a theme from a newer version).
        match tui::fullscreen::resolve_theme(name) {
            Some(theme) => tui::fullscreen::set_theme_override(theme),
            None => eprintln!("yolop: ignoring unknown saved theme `{name}`"),
        }
    }

    if let Some(release) = serve_release {
        return run_serve_mode(runtime, release).await;
    }
    if let Some(prompt) = cli.print {
        let image_parts = tui::input::image_input::load_image_parts(&cli.images)?;
        return run_print_mode(runtime, prompt, image_parts, cli.trajectory_out).await;
    }
    let mut runtime = runtime;
    // An explicit offline launch is already configured for its intended use.
    if matches!(cli.provider, Some(ProviderArg::Sim)) && runtime.model.provider_name() == "llmsim" {
        runtime.startup.setup_recommended = false;
    }
    let pending_images = tui::input::image_input::load_image_parts(&cli.images)?;
    run_tui(
        runtime,
        pending_images,
        cli.trajectory_out,
        !cli.inline,
        cli.compact_work || cli.force_compact_work,
    )
    .await
}

fn uses_interactive_renderer(cli: &Cli) -> bool {
    cli.command.is_none() && cli.print.is_none() && !cli.acp
}

fn trace_ansi_enabled(cli: &Cli) -> bool {
    !uses_interactive_renderer(cli) && !cli.acp
}

fn trace_writer(interactive: bool) -> BoxMakeWriter {
    if !interactive {
        return BoxMakeWriter::new(io::stderr);
    }
    let Some(data_dir) = config::paths::data_dir() else {
        eprintln!("yolop: no platform data dir resolvable — interactive tracing is disabled");
        return BoxMakeWriter::new(io::sink);
    };
    let trace_dir = data_dir.join("logs");
    match open_interactive_trace_log(&trace_dir) {
        Ok((file, _path)) => BoxMakeWriter::new(Mutex::new(BoundedTraceWriter::new(
            file,
            MAX_INTERACTIVE_TRACE_BYTES,
        ))),
        Err(err) => {
            eprintln!(
                "yolop: cannot open interactive trace log in {}: {err}",
                trace_dir.display()
            );
            BoxMakeWriter::new(io::sink)
        }
    }
}

fn open_interactive_trace_log(dir: &Path) -> io::Result<(std::fs::File, PathBuf)> {
    let timestamp = chrono::Utc::now().format("%Y-%m-%dT%H-%M-%S%.6fZ");
    open_interactive_trace_log_at(dir, &timestamp.to_string(), std::process::id())
}

fn open_interactive_trace_log_at(
    dir: &Path,
    timestamp: &str,
    process_id: u32,
) -> io::Result<(std::fs::File, PathBuf)> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }

    let path = dir.join(format!("{timestamp}-{process_id}-trace.log"));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&path)?;
    prune_interactive_trace_logs(dir, MAX_INTERACTIVE_TRACE_LOGS);
    Ok((file, path))
}

fn prune_interactive_trace_logs(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut logs = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with("-trace.log"))
        })
        .collect::<Vec<_>>();
    logs.sort();
    let remove_count = logs.len().saturating_sub(keep);
    for path in logs.into_iter().take(remove_count) {
        let _ = std::fs::remove_file(path);
    }
}

fn resolve_workspace_root(
    cli_cwd: Option<PathBuf>,
    resume_session_id: Option<SessionId>,
    sessions_dir: &Path,
) -> Result<PathBuf> {
    if let Some(cwd) = cli_cwd {
        return Ok(cwd);
    }
    if let Some(session_id) = resume_session_id {
        let session_dir = runtime::session_log::session_dir_path(sessions_dir, session_id);
        if let Some(saved) = runtime::session_log::read_session_workspace(&session_dir)? {
            return Ok(saved);
        }
    }
    std::env::current_dir().context("resolve current workspace directory")
}

/// What to tell someone whose weights store is empty.
///
/// `list` and `rm` compile into every build, so one that dropped the engine can
/// still clean up after one that had it. Pulling does not, and the default
/// release binary is now the engine-less one, so the obvious hint would
/// dead-end most of the people who read it.
fn empty_weights_store_hint() -> String {
    if cfg!(feature = "local-inference") {
        format!(
            "Pull one with `yolop weights pull {DEFAULT_LOCAL_MODEL}` (note: inference is \
             temporarily disabled for security, so weights cannot run until the engine returns)."
        )
    } else {
        "Local inference is temporarily disabled for security, so there is nothing here to run weights. \
         Listing and removal still work to clean up earlier downloads."
            .to_string()
    }
}

/// Pure local helper: no config, network, or sandbox involved. Exits with
/// `rg` style codes (0 match, 1 no match, 2 error) instead of returning, so
/// scripts can use it exactly like `rg`. A broken stdout pipe (for example
/// `| head`) is not an error.
fn run_utils_command(args: UtilsArgs) -> Result<()> {
    let UtilsCommand::Rg(rg_args) = args.command;
    let opts = (*rg_args).into_options();
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    let code = match utils::run_rg(&opts, &mut out) {
        Ok(stats) => {
            if stats.matched() {
                utils::EXIT_MATCH
            } else {
                utils::EXIT_NO_MATCH
            }
        }
        Err(err) => {
            let _ = out.flush();
            eprintln!("yolop utils rg: {err:#}");
            utils::EXIT_ERROR
        }
    };
    if let Err(err) = out.flush()
        && err.kind() != std::io::ErrorKind::BrokenPipe
    {
        eprintln!("yolop utils rg: {err:#}");
        std::process::exit(utils::EXIT_ERROR);
    }
    std::process::exit(code);
}

async fn run_weights_command(command: WeightsCommand) -> Result<()> {
    match command {
        WeightsCommand::List => {
            let models = models::installed()?;
            if models.is_empty() {
                let location = models::store_root()
                    .map(|root| root.display().to_string())
                    .unwrap_or_else(|| "<no data directory>".to_string());
                println!("No models downloaded. Store: {location}");
                println!("{}", empty_weights_store_hint());
                return Ok(());
            }
            let total: u64 = models.iter().map(|model| model.bytes).sum();
            for model in &models {
                println!("{:<44} {}", model.repo, models::human_bytes(model.bytes));
            }
            println!("{:<44} {}", "total", models::human_bytes(total));
            Ok(())
        }
        WeightsCommand::Rm { repo } => {
            let reclaimed = models::remove(&repo)?;
            println!(
                "Removed {repo} ({} reclaimed)",
                models::human_bytes(reclaimed)
            );
            Ok(())
        }
        WeightsCommand::Pull { spec } => run_models_pull(&spec).await,
    }
}

/// Download `spec`, awaiting on the caller's runtime.
///
/// This must not build a runtime of its own. `run_command` is reached from
/// `#[tokio::main]`, so a nested `Runtime::new().block_on(..)` panics with
/// "Cannot start a runtime from within a runtime" before a single byte is
/// fetched — which is exactly what shipped in 0.16.0.
#[cfg(feature = "local-inference")]
async fn run_models_pull(spec: &str) -> Result<()> {
    use std::sync::{Arc, Mutex};

    if models::is_installed(spec) {
        println!("{spec} is already downloaded.");
        return Ok(());
    }

    println!("Pulling {spec}…");
    let sink: Arc<Mutex<dyn models::download::ProgressSink>> =
        Arc::new(Mutex::new(models::download::StderrProgress::new()));
    let summary = models::download::pull(spec, sink).await?;

    if summary.files.is_empty() {
        println!("Nothing to fetch — {spec} was already complete.");
    } else {
        println!(
            "Downloaded {} file(s), {}",
            summary.files.len(),
            models::human_bytes(summary.bytes)
        );
    }
    Ok(())
}

/// Without the engine there is nothing to run the weights, so pulling gigabytes
/// would only waste the disk. List and remove still work, so a build that drops
/// the feature can still clean up what an earlier build downloaded.
#[cfg(not(feature = "local-inference"))]
async fn run_models_pull(_spec: &str) -> Result<()> {
    Err(anyhow::anyhow!(
        "local inference is temporarily disabled for security, so downloaded weights could not be run. \
         Listing and removal still work; pulls return with the engine."
    ))
}

async fn run_mcp_command(command: McpCommand) -> Result<()> {
    use crate::config::mcp::{McpServerEntry, McpServerSummary};
    use everruns_core::{McpServerTransportType, ScopedMcpServer};
    use std::collections::HashMap;

    fn store(cwd: Option<PathBuf>) -> Result<McpConfigStore> {
        let workspace_root = match cwd {
            Some(path) => path,
            None => std::env::current_dir().context("resolve current workspace directory")?,
        };
        Ok(McpConfigStore::default_for_workspace(&workspace_root))
    }

    async fn login_mcp_server(cwd: Option<PathBuf>, name: &str) -> anyhow::Result<()> {
        let servers = store(cwd)?
            .effective()
            .map_err(anyhow::Error::msg)?
            .servers
            .into_iter()
            .find(|server| server.name == *name && server.effective)
            .with_context(|| format!("MCP server `{name}` was not found in effective scope"))?;
        let scoped = &servers.server.server;
        if scoped.transport_type != McpServerTransportType::Http {
            return Err(anyhow::Error::msg(format!(
                "MCP server `{name}` is a stdio server; OAuth login only applies to remote HTTP servers"
            )));
        }
        let provider_key = scoped
            .oauth_provider_id
            .clone()
            .unwrap_or_else(|| name.to_string());
        println!("Opening the browser to log in to MCP server `{name}` ...");
        let prepared = auth::mcp_oauth_login::prepare_login(&scoped.url, None, None).await?;
        println!(
            "If the browser did not open, visit this URL:\n{}\n",
            prepared.authorize_url
        );
        if let Err(error) = auth::oauth_flow::open_browser(prepared.authorize_url.as_str()) {
            eprintln!("warning: could not open the browser: {error:#}");
        }
        println!("Waiting for the browser login to complete ...");
        let tokens = auth::mcp_oauth_login::complete_login(prepared).await?;
        let fallback = PathBuf::from("/dev/null/yolop");
        let connections_path = connectors::default_connections_path()
            .unwrap_or_else(|| fallback.join("connections.toml"));
        let connections = connectors::ConnectionStore::open(connections_path);
        auth::mcp_oauth::save_tokens(&connections, &provider_key, tokens)?;
        println!("Logged in to MCP server `{name}`.");
        Ok(())
    }

    fn write_scope(scope: McpScopeArg) -> Result<McpConfigScope> {
        match scope {
            McpScopeArg::Global => Ok(McpConfigScope::Global),
            McpScopeArg::Workspace => Ok(McpConfigScope::Workspace),
            McpScopeArg::Effective => anyhow::bail!(
                "effective scope is read-only; use --scope global or --scope workspace"
            ),
        }
    }

    match command {
        McpCommand::Test { name, cwd } => {
            let server = store(cwd)?
                .effective()
                .map_err(anyhow::Error::msg)?
                .servers
                .into_iter()
                .find(|server| server.name == name && server.effective)
                .with_context(|| {
                    format!(
                        "MCP server `{name}` was not found in effective scope (missing or disabled)"
                    )
                })?;
            let path =
                connectors::default_connections_path().context("resolve MCP connection store")?;
            let connections = Arc::new(connectors::ConnectionStore::open(path));
            let tools = runtime::verify_mcp_server(&connections, &name, &server.server.server)
                .await
                .with_context(|| format!("MCP server `{name}` connection failed; if it requires OAuth, run `yolop mcp login {name}` and authorize in the browser, then test again"))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "server": name,
                    "connected": true,
                    "tools": tools,
                }))?
            );
            Ok(())
        }
        McpCommand::List { scope, cwd } => {
            let store = store(cwd)?;
            let servers: Vec<McpServerSummary> = match scope {
                McpScopeArg::Global => store
                    .effective()
                    .map_err(anyhow::Error::msg)?
                    .servers
                    .into_iter()
                    .filter(|server| server.scope == McpConfigScope::Global)
                    .collect(),
                McpScopeArg::Workspace => store
                    .effective()
                    .map_err(anyhow::Error::msg)?
                    .servers
                    .into_iter()
                    .filter(|server| server.scope == McpConfigScope::Workspace)
                    .collect(),
                McpScopeArg::Effective => store
                    .effective()
                    .map_err(anyhow::Error::msg)?
                    .servers
                    .into_iter()
                    .filter(|server| server.effective || server.workspace_stdio_blocked())
                    .collect(),
            };
            if servers.is_empty() {
                println!("no MCP servers configured");
            } else {
                for server in servers {
                    if server.workspace_stdio_blocked() {
                        println!("{}", config::mcp::workspace_stdio_diagnostic(&server.name));
                        continue;
                    }
                    let enabled = if server.enabled {
                        "enabled"
                    } else {
                        "disabled"
                    };
                    println!(
                        "{}	{}	{}",
                        server.name,
                        mcp_scope_label(server.scope),
                        enabled
                    );
                }
            }
            Ok(())
        }
        McpCommand::Login { name, cwd } => login_mcp_server(cwd, &name).await,
        McpCommand::Show { name, scope, cwd } => {
            let store = store(cwd)?;
            let server = store
                .effective()
                .map_err(anyhow::Error::msg)?
                .servers
                .into_iter()
                .find(|server| {
                    server.name == name
                        && match scope {
                            McpScopeArg::Global => server.scope == McpConfigScope::Global,
                            McpScopeArg::Workspace => server.scope == McpConfigScope::Workspace,
                            McpScopeArg::Effective => server.effective,
                        }
                })
                .with_context(|| format!("MCP server `{name}` was not found in {scope:?} scope"))?;
            println!("{}", serde_json::to_string_pretty(&server)?);
            Ok(())
        }
        McpCommand::Add {
            scope,
            name,
            transport_type,
            command,
            args,
            url,
            headers,
            env,
            login,
            auth_mode,
            oauth_provider_id,
            disabled,
            cwd,
        } => {
            let env: HashMap<String, String> = env.into_iter().collect();
            let transport_type = crate::config::mcp::parse_mcp_transport(&transport_type)
                .map_err(anyhow::Error::msg)?;
            let server = match transport_type {
                McpServerTransportType::Stdio => ScopedMcpServer {
                    transport_type: McpServerTransportType::Stdio,
                    command: Some(command.context("--command is required for stdio MCP servers")?),
                    args,
                    env,
                    ..ScopedMcpServer::default()
                },
                McpServerTransportType::Http => ScopedMcpServer {
                    transport_type: McpServerTransportType::Http,
                    url: url.context("--url is required for remote MCP servers")?,
                    headers: headers.into_iter().collect(),
                    env,
                    auth_mode: auth_mode
                        .as_deref()
                        .map(parse_mcp_auth_mode)
                        .transpose()?
                        .unwrap_or_default(),
                    oauth_provider_id,
                    ..ScopedMcpServer::default()
                },
            };
            let store = store(cwd.clone())?;
            let _summary = store
                .upsert(
                    write_scope(scope)?,
                    &name,
                    McpServerEntry {
                        enabled: !disabled,
                        server,
                    },
                )
                .map_err(anyhow::Error::msg)?;
            let action = "saved";
            println!(
                "{action} MCP server `{name}` in {} scope",
                mcp_scope_label(write_scope(scope)?)
            );
            println!(
                "MCP configuration refreshes after tool execution in running Yolop sessions; no restart is required"
            );
            println!(
                "Verify setup with `yolop mcp test {name}`. OAuth is not automatic: if needed, run `yolop mcp login {name}` in a background Bash task, show its URL, wait for browser consent, then test again before reporting setup complete."
            );
            if login {
                login_mcp_server(cwd, &name).await?;
            }
            Ok(())
        }
        McpCommand::Remove { scope, name, cwd } => {
            let store = store(cwd)?;
            let removed = store
                .remove(write_scope(scope)?, &name)
                .map_err(anyhow::Error::msg)?;
            if removed {
                println!(
                    "removed MCP server `{name}` from {} scope",
                    mcp_scope_label(write_scope(scope)?)
                );
                println!(
                    "MCP configuration refreshes after tool execution in running Yolop sessions; no restart is required"
                );
            } else {
                println!(
                    "MCP server `{name}` was not configured in {} scope",
                    mcp_scope_label(write_scope(scope)?)
                );
            }
            Ok(())
        }
        McpCommand::Enable { scope, name, cwd } => {
            let store = store(cwd)?;
            store
                .set_enabled(write_scope(scope)?, &name, true)
                .map_err(anyhow::Error::msg)?;
            println!(
                "enabled MCP server `{name}` in {} scope",
                mcp_scope_label(write_scope(scope)?)
            );
            println!(
                "MCP configuration refreshes after tool execution in running Yolop sessions; no restart is required"
            );
            Ok(())
        }
        McpCommand::Disable { scope, name, cwd } => {
            let store = store(cwd)?;
            store
                .set_enabled(write_scope(scope)?, &name, false)
                .map_err(anyhow::Error::msg)?;
            println!(
                "disabled MCP server `{name}` in {} scope",
                mcp_scope_label(write_scope(scope)?)
            );
            println!(
                "MCP configuration refreshes after tool execution in running Yolop sessions; no restart is required"
            );
            Ok(())
        }
    }
}

fn mcp_scope_label(scope: McpConfigScope) -> &'static str {
    match scope {
        McpConfigScope::Global => "global",
        McpConfigScope::Workspace => "workspace",
    }
}

fn parse_mcp_auth_mode(value: &str) -> Result<everruns_core::McpServerAuthMode> {
    crate::config::mcp::parse_mcp_auth(value).map_err(anyhow::Error::msg)
}

async fn run_command(command: Commands, profile: Option<&str>) -> Result<()> {
    match command {
        Commands::Login { provider } => {
            let path = config::default_settings_path()
                .ok_or_else(|| anyhow::anyhow!("No settings directory available"))?;
            let settings = match profile {
                Some(name) => SettingsStore::open_with_profile(path, name)?,
                None => SettingsStore::open(path),
            };
            capabilities::setup_cli::SetupCliCapability::detached(Arc::new(settings))
                .terminal_login(provider)
                .await
        }
        Commands::Version => {
            println!("{}", version::VERSION_LINE);
            Ok(())
        }
        Commands::Mcp(args) => run_mcp_command(*args.command).await,
        Commands::Weights(args) => run_weights_command(args.command).await,
        Commands::Utils(args) => run_utils_command(args),
        Commands::Into(into) => match into.target {
            IntoTarget::Buzz(args) => {
                let command = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("yolop"));
                let result = editor::into::into_buzz(editor::into::BuzzIntoOptions {
                    harness_path: None,
                    agent_name: "yolop".to_string(),
                    command,
                    force: args.force,
                })?;
                match result.status {
                    editor::into::IntoStatus::Unchanged => println!(
                        "yolop: Buzz already has `{}` configured at {}",
                        result.agent_name,
                        result.harness_path.display()
                    ),
                    editor::into::IntoStatus::Created => println!(
                        "yolop: added `{}` custom harness to {}",
                        result.agent_name,
                        result.harness_path.display()
                    ),
                    editor::into::IntoStatus::Updated => println!(
                        "yolop: updated `{}` custom harness in {}",
                        result.agent_name,
                        result.harness_path.display()
                    ),
                }
                println!("yolop: Buzz command: {} --acp", result.command);
                println!("yolop: restart Buzz Desktop to reload this configuration");
                Ok(())
            }
            IntoTarget::Paseo(args) => {
                let command = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("yolop"));
                let result = editor::into::into_paseo(editor::into::PaseoIntoOptions {
                    settings_path: None,
                    agent_name: "yolop".to_string(),
                    command,
                    force: args.force,
                })?;
                match result.status {
                    editor::into::IntoStatus::Unchanged => {
                        println!(
                            "yolop: Paseo already has `{}` ACP provider configured at {}",
                            result.agent_name,
                            result.settings_path.display()
                        );
                    }
                    editor::into::IntoStatus::Created => {
                        println!(
                            "yolop: added `{}` ACP provider to {}",
                            result.agent_name,
                            result.settings_path.display()
                        );
                    }
                    editor::into::IntoStatus::Updated => {
                        println!(
                            "yolop: updated `{}` ACP provider in {}",
                            result.agent_name,
                            result.settings_path.display()
                        );
                    }
                }
                println!("yolop: Paseo command: {} --acp", result.command);
                println!("yolop: restart the Paseo daemon to reload this configuration");
                Ok(())
            }
            IntoTarget::Zed(args) => {
                let command = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("yolop"));
                let result = editor::into::into_zed(editor::into::ZedIntoOptions {
                    settings_path: None,
                    agent_name: "yolop".to_string(),
                    command,
                    force: args.force,
                })?;
                match result.status {
                    editor::into::IntoStatus::Unchanged => {
                        println!(
                            "yolop: Zed already has `{}` configured at {}",
                            result.agent_name,
                            result.settings_path.display()
                        );
                    }
                    editor::into::IntoStatus::Created => {
                        println!(
                            "yolop: added `{}` ACP agent to {}",
                            result.agent_name,
                            result.settings_path.display()
                        );
                    }
                    editor::into::IntoStatus::Updated => {
                        println!(
                            "yolop: updated `{}` ACP agent in {}",
                            result.agent_name,
                            result.settings_path.display()
                        );
                    }
                }
                println!("yolop: Zed command: {} --acp", result.command);
                Ok(())
            }
        },
    }
}

fn detached_cli_registry(sessions_dir: Option<PathBuf>) -> Result<control::CliRegistry> {
    // CLI metadata must remain available even in stripped-down environments
    // with no platform config directory. Operations against these fallbacks
    // still fail visibly if they need to persist state.
    let fallback = PathBuf::from("/dev/null/yolop");
    let settings_path =
        config::default_settings_path().unwrap_or_else(|| fallback.join("settings.toml"));
    let extensions_dir =
        extensions::extensions_dir().unwrap_or_else(|| fallback.join("extensions"));
    let connections_path =
        connectors::default_connections_path().unwrap_or_else(|| fallback.join("connections.toml"));
    let settings = Arc::new(SettingsStore::open(settings_path));
    let secrets = extensions::ExtensionSecrets::new(Arc::new(connectors::ConnectionStore::open(
        connections_path.clone(),
    )));
    let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let sessions_dir = sessions_dir
        .or_else(|| runtime::session_log::default_sessions_dir().ok())
        .unwrap_or_else(|| workspace.join(".yolop").join("sessions"));
    let coordination_store = match capabilities::CoordinationStore::open(&sessions_dir) {
        Ok(store) => store,
        Err(_) => capabilities::CoordinationStore::ephemeral()?,
    };
    let extensions = Arc::new(
        extensions::ExtensionsCapability::new(
            extensions_dir.clone(),
            workspace.clone(),
            settings.clone(),
            extensions::LiveProcessRegistry::default(),
            None,
        )
        .with_secrets(secrets)
        .with_ask_sink(Some(terminal_extension_ask_sink())),
    );
    let profiles = Arc::new(capabilities::ProfilesCapability::new(settings.clone()));
    let model_cli = Arc::new(capabilities::ModelCliCapability::detached(settings.clone()));
    let setup_cli = Arc::new(capabilities::SetupCliCapability::detached(settings.clone()));
    let worktree = Arc::new(capabilities::WorktreeCapability::detached());
    let sessions = Arc::new(capabilities::SessionsCapability::detached(
        sessions_dir,
        coordination_store,
    ));
    let connectors = Arc::new(connectors::ConnectorsCapability::new(
        Arc::new(connectors::ConnectionCatalog::with_defaults()),
        Arc::new(connectors::ConnectionStore::open(connections_path)),
    ));
    let catalog = runtime::catalog::detached_catalog(
        &settings,
        &workspace,
        &extensions_dir,
        vec![
            extensions.clone(),
            profiles.clone(),
            model_cli.clone(),
            setup_cli.clone(),
            worktree.clone(),
            sessions.clone(),
            connectors.clone(),
        ],
    );

    let mut registry = control::CliRegistry::default();
    registry.register(extensions)?;
    registry.register(Arc::new(capabilities::ConfigCapability {
        settings: settings.clone(),
        catalog: Arc::new(catalog),
        model_list: Arc::new(capabilities::ModelListCapability::new(
            settings.clone(),
            None,
        )),
        hooks_store: Arc::new(config::hooks::HooksStore::beside_settings(
            &settings,
            workspace.clone(),
        )),
    }))?;
    registry.register(profiles)?;
    registry.register(model_cli)?;
    registry.register(setup_cli)?;
    registry.register(worktree)?;
    registry.register(Arc::new(capabilities::SkillManagementCapability::new(
        capabilities::SkillDirs::resolve(&workspace, None),
    )))?;
    registry.register(sessions)?;
    registry.register(connectors)?;
    Ok(registry)
}

fn terminal_extension_ask_sink() -> extensions::AskSink {
    Arc::new(|params| {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || terminal_extension_ask(params))
                .await
                .unwrap_or_else(|_| extensions::protocol::UiAskResult {
                    answer: String::new(),
                    cancelled: true,
                })
        })
    })
}

fn terminal_extension_ask(
    params: extensions::protocol::UiAskParams,
) -> extensions::protocol::UiAskResult {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, read};

    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        eprintln!("yolop: interactive extension setup requires a terminal");
        return extensions::protocol::UiAskResult {
            answer: String::new(),
            cancelled: true,
        };
    }
    eprint!("{}", params.prompt);
    if !params.options.is_empty() {
        eprint!(" [{}]", params.options.join("/"));
    }
    eprint!(": ");
    let _ = io::stderr().flush();

    if !params.secret {
        let mut answer = String::new();
        let cancelled = io::stdin().read_line(&mut answer).is_err();
        return extensions::protocol::UiAskResult {
            answer: answer.trim().to_string(),
            cancelled,
        };
    }

    struct RawModeGuard;
    impl Drop for RawModeGuard {
        fn drop(&mut self) {
            let _ = disable_raw_mode();
        }
    }
    if enable_raw_mode().is_err() {
        eprintln!("could not enable masked terminal input");
        return extensions::protocol::UiAskResult {
            answer: String::new(),
            cancelled: true,
        };
    }
    let _guard = RawModeGuard;
    let mut answer = String::new();
    loop {
        let Ok(Event::Key(key)) = read() else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match key.code {
            KeyCode::Enter => {
                eprintln!();
                return extensions::protocol::UiAskResult {
                    answer,
                    cancelled: false,
                };
            }
            KeyCode::Esc => {
                eprintln!();
                return extensions::protocol::UiAskResult {
                    answer: String::new(),
                    cancelled: true,
                };
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                eprintln!();
                return extensions::protocol::UiAskResult {
                    answer: String::new(),
                    cancelled: true,
                };
            }
            KeyCode::Backspace => {
                if answer.pop().is_some() {
                    eprint!("\u{8} \u{8}");
                    let _ = io::stderr().flush();
                }
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                answer.push(ch);
                eprint!("*");
                let _ = io::stderr().flush();
            }
            _ => {}
        }
    }
}

/// The OSC 8 hyperlink policy from the environment.
///
/// - `YOLOP_HYPERLINKS=0` / `false` / `off` — force off
/// - `YOLOP_HYPERLINKS=1` / `true` / `on` — force on (`http(s)`)
/// - unset — **auto**: on when [`Capabilities`] reports hyperlink support
///   (Ghostty, Kitty, WezTerm, iTerm2, …), off otherwise
///
/// When on, `YOLOP_HYPERLINK_MAILTO=1` also opts `mailto:` links in.
pub(crate) fn hyperlink_policy() -> LinkPolicy {
    let raw = std::env::var("YOLOP_HYPERLINKS").ok();
    let enabled = match raw.as_deref().map(str::trim) {
        Some("0") | Some("false") | Some("off") => false,
        Some("1") | Some("true") | Some("on") => true,
        // Auto: trust capability detection so Ghostty/etc. get clickable links
        // without a manual env knob — the third-time regression was leaving this
        // off by default while the UI still *looked* linked.
        None | Some("") | Some("auto") => Capabilities::from_env().hyperlinks,
        Some(_) => Capabilities::from_env().hyperlinks,
    };
    if !enabled {
        return LinkPolicy::NONE;
    }
    let mut policy = LinkPolicy::WEB;
    let mailto = std::env::var("YOLOP_HYPERLINK_MAILTO")
        .map(|v| matches!(v.as_str(), "1" | "true" | "on"))
        .unwrap_or(false);
    if mailto {
        policy = policy.with_mailto();
    }
    policy
}

async fn run_tui(
    runtime: BuiltRuntime,
    pending_images: Vec<ContentPart>,
    trajectory_out: Option<PathBuf>,
    fullscreen: bool,
    compact_work: bool,
) -> Result<()> {
    // Cheap Arc clones taken before `App` consumes the runtime, so the
    // trajectory can be exported after the TUI loop ends.
    let trajectory_handles = runtime.handles.clone();
    let trajectory_model = runtime.model.clone();
    let mut app = if compact_work {
        App::new_with_work_display(runtime, pending_images, tui::WorkDisplayMode::Compact)
    } else {
        App::new(runtime, pending_images)
    };
    app.enable_native_progress();
    app.configure_images(tuika::term::capabilities::ColorDepth::from_env());
    app.set_resume_command(tui::terminal_reports::ResumeCommand {
        argv: continuation_argv(std::env::args_os(), &app.session_id().to_string()),
        cwd: std::env::current_dir().ok(),
    });
    if fullscreen {
        app.set_render_mode(tui::RenderMode::Fullscreen);
    }
    let result = loop {
        let result = run_terminal_session(&mut app, fullscreen).await;
        if result.is_err() || !app.take_editor_request() {
            break result;
        }
        app.edit_prompt().await;
    };
    if result.is_ok() {
        // The user ended the session on purpose: a pane-restoring terminal
        // must not bring it back.
        app.clear_resume_command();
    }
    let open_session = app.open_session();
    let show_resume_hint = app.should_show_resume_hint();
    let session_id = app.session_id().to_string();
    let last_assistant_message = app.last_assistant_message().map(str::to_owned);

    write_trajectory_if_requested(
        &trajectory_handles,
        &trajectory_model,
        trajectory_out.as_deref(),
    )
    .await;
    // Same teardown contract as `--print`: let the trace extensions export the
    // session's final events before their servers are killed.
    trajectory_handles.flush_trace_exporters().await;

    // Opening a thread from the board hands the terminal to that session, and
    // quitting the thread comes back to the coordinator it was opened from.
    if result.is_ok() {
        let switch = match open_session {
            Some(thread) => Some((thread.to_string(), Some(session_id.clone()))),
            None => std::env::var(RETURN_SESSION_ENV)
                .ok()
                .filter(|coordinator| *coordinator != session_id)
                .map(|coordinator| (coordinator, None)),
        };
        if let Some((target, return_to)) = switch {
            drop(app);
            return switch_session(&target, return_to.as_deref());
        }
    }

    if show_resume_hint {
        println!();
        if fullscreen && let Some(message) = last_assistant_message {
            println!("{message}\n");
        }
        print_resume_divider();
        println!(
            "Continue with {}",
            continuation_command(std::env::args_os(), &session_id)
        );
        println!();
        print_centered_ukraine_banner();
    }
    result
}

/// Each external-editor handoff uses the same complete terminal teardown and
/// entry as a normal session, preserving the App and its unfinished work.
async fn run_terminal_session(app: &mut App, fullscreen: bool) -> Result<()> {
    let mut raw_mode = RawModeGuard::new()?;
    // Which part of the terminal the renderer owns, in tuika's terms: the whole
    // alternate screen, or a footer pinned to the bottom of the main screen with
    // the transcript published above it as ordinary scrollback. `ScreenMode`
    // then decides the viewport, the pinning, and the teardown below, so the
    // two renderers differ in one value rather than in scattered `if fullscreen`
    // branches.
    let screen_mode = if fullscreen {
        tuika::ScreenMode::Alternate
    } else {
        // Mouse capture stays off (the `ScreenMode::split_footer` default): on
        // the main screen it would take the wheel and drag-selection away from
        // the terminal, which is the scrollback interaction this mode exists to
        // preserve.
        tuika::ScreenMode::split_footer(COMPOSER_VIEWPORT_HEIGHT)
    };
    // In full-screen mode `tuika` owns the alternate screen + mouse capture via
    // an RAII guard that restores them on drop.
    let mut alt_screen = if screen_mode.is_alternate() {
        Some(tuika::host::AltScreen::enter_with_mouse_capture()?)
    } else {
        None
    };
    // Kitty keyboard modes are screen-local, so enable them only after entering
    // the alternate screen and restore them before leaving it.
    let mut keyboard_enhancements = KeyboardEnhancementGuard::new();
    let mut bracketed_paste = BracketedPasteGuard::new();
    let stdout = io::stdout();
    // Opt-in OSC 8 hyperlinks: wrap the crossterm backend so http(s) (and, with
    // YOLOP_HYPERLINK_MAILTO, mailto) URLs in rendered output become clickable.
    // OSC 8 hyperlinks via HyperlinkBackend — see `hyperlink_policy` (auto-on
    // for Ghostty and other known OSC 8 terminals; override with YOLOP_HYPERLINKS).
    // Truecolor themes are downsampled to what the terminal can show (256 or
    // 16 colors), so yolop's palette stays legible on the Linux console and
    // `TERM=xterm-256color` hosts without truecolor.
    let backend = HyperlinkBackend::with_policy(stdout, hyperlink_policy())
        .with_color_depth(tuika::term::capabilities::ColorDepth::from_env());
    let mut terminal = Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: screen_mode.viewport(),
        },
    )?;
    // Pinning is cosmetic and split-footer-only. Since ratatui 0.30.1
    // `insert_before` snapshots the cursor (via `Terminal::clear`) with a
    // blocking `CSI 6n` query that slow emulators (ttyd / xterm.js) may not
    // answer before crossterm's ~2s timeout. Start unpinned rather than dying.
    if !screen_mode.is_alternate()
        && let Err(err) = tuika::screen::pin_footer(&mut terminal)
    {
        tracing::warn!("footer pinning failed, starting unpinned: {err:#}");
    }

    app.resume_attention_reporting();
    let result = app.run(&mut terminal).await;
    app.suspend_attention_reporting();

    // Hand the footer's rows back to the terminal so the shell prompt resumes
    // directly below the published transcript instead of after — or on top of —
    // the last frame. Against the full-screen viewport this degrades to a plain
    // clear, which is what that mode wants anyway.
    //
    // Cosmetic cleanup must not turn a successful session into an error exit:
    // since tuika 0.12 `Terminal::clear` (which `close_footer` performs)
    // clears the owned grid without the blocking cursor query pinning above
    // needs. The two steps stay independent anyway — restoring the cursor is
    // a plain escape write that should still happen if the clear ever fails.
    // Raw-mode restore below still fails hard — leaving the terminal
    // unusable is worth a nonzero exit.
    if let Err(err) = tuika::screen::close_footer(&mut terminal) {
        tracing::warn!("footer teardown failed: {err:#}");
    }
    if let Err(err) = terminal.show_cursor() {
        tracing::warn!("cursor restore failed: {err:#}");
    }
    drop(terminal);
    bracketed_paste.disable();
    keyboard_enhancements.disable();
    // Leave the alternate screen before any post-loop stdout (resume hint) so
    // it lands on the user's normal screen, not the one about to be torn down.
    if let Some(alt) = alt_screen.as_mut() {
        alt.leave();
    }
    raw_mode.disable()?;
    result
}

/// Names the session a thread opened from the coordination board returns to.
const RETURN_SESSION_ENV: &str = "YOLOP_RETURN_SESSION";

/// Replace this process with the same command line resuming `session_id`.
/// `return_to` is the session to come back to when that one quits.
fn switch_session(session_id: &str, return_to: Option<&str>) -> Result<()> {
    let executable = std::env::current_exe().context("locate the yolop executable")?;
    let mut command = std::process::Command::new(executable);
    command
        .args(switch_session_args(std::env::args_os(), session_id))
        .env_remove(RETURN_SESSION_ENV);
    if let Some(return_to) = return_to {
        command.env(RETURN_SESSION_ENV, return_to);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(anyhow::Error::new(command.exec()).context("open the session"))
    }
    #[cfg(not(unix))]
    {
        let status = command.status().context("open the session")?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

/// Resume the target with its saved workspace, not this run's explicit cwd or
/// one-shot inputs. Other run flags remain available to the target session.
fn switch_session_args(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    session_id: &str,
) -> Vec<std::ffi::OsString> {
    let mut args = args.into_iter();
    let _executable = args.next();
    let mut kept = Vec::new();
    let mut skip_value = false;
    let mut skip_images = false;
    for arg in args {
        if skip_value {
            skip_value = false;
            continue;
        }
        let value = arg.to_string_lossy();
        if skip_images {
            if !value.starts_with('-') {
                continue;
            }
            skip_images = false;
        }
        if matches!(value.as_ref(), "-i" | "--image")
            || value.starts_with("--image=")
            || (value.starts_with("-i") && value.len() > 2)
        {
            skip_images = true;
            continue;
        }
        if matches!(
            value.as_ref(),
            "-p" | "--print" | "--session" | "--trajectory-out" | "-C" | "--cwd"
        ) {
            skip_value = true;
            continue;
        }
        if ["--print=", "--session=", "--trajectory-out=", "--cwd="]
            .iter()
            .any(|prefix| value.starts_with(prefix))
            || (value.starts_with("-C") && value.len() > 2)
            || (value.starts_with("-p") && value.len() > 2 && !value.starts_with("--"))
        {
            continue;
        }
        kept.push(arg);
    }
    kept.push("--session".into());
    kept.push(session_id.into());
    kept
}

fn continuation_command(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    session_id: &str,
) -> String {
    continuation_argv(args, session_id)
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The argv that continues this session: the same flags, minus one-shot ones,
/// plus `--session <id>`. Unquoted, for OSC 7577 resume reports; the printed
/// hint quotes it with [`continuation_command`].
fn continuation_argv(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    session_id: &str,
) -> Vec<String> {
    let mut args = args.into_iter();
    let _executable = args.next();
    let mut preserved = Vec::new();
    let mut skip_value = false;
    let mut compact_work = true;
    let mut compact_work_available = true;

    for arg in args {
        if skip_value {
            skip_value = false;
            continue;
        }
        let value = arg.to_string_lossy();
        if matches!(
            value.as_ref(),
            "-p" | "--print" | "-i" | "--image" | "--session" | "--trajectory-out"
        ) {
            skip_value = true;
            continue;
        }
        if matches!(value.as_ref(), "--compact-work" | "--no-compact-work") {
            compact_work = value == "--compact-work";
            continue;
        }
        if matches!(value.as_ref(), "--inline" | "--print" | "--acp") {
            compact_work_available = false;
        }
        if value.starts_with("--print=")
            || value.starts_with("--image=")
            || value.starts_with("--session=")
            || value.starts_with("--trajectory-out=")
        {
            continue;
        }
        preserved.push(value.into_owned());
    }

    if compact_work_available {
        preserved.push(if compact_work {
            "--compact-work".to_string()
        } else {
            "--no-compact-work".to_string()
        });
    }
    preserved.push("--session".to_string());
    preserved.push(session_id.to_string());
    preserved.insert(0, "yolop".to_string());
    preserved
}

fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&byte))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

struct RawModeGuard {
    active: bool,
}

impl RawModeGuard {
    fn new() -> Result<Self> {
        enable_raw_mode()?;
        Ok(Self { active: true })
    }

    fn disable(&mut self) -> Result<()> {
        if self.active {
            disable_raw_mode()?;
            self.active = false;
        }
        Ok(())
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = disable_raw_mode();
            self.active = false;
        }
    }
}

struct KeyboardEnhancementGuard {
    active: bool,
}

impl KeyboardEnhancementGuard {
    fn new() -> Self {
        let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES;
        let mut stdout = io::stdout();
        let active = execute!(stdout, PushKeyboardEnhancementFlags(flags)).is_ok();
        Self { active }
    }

    fn disable(&mut self) {
        if self.active {
            let mut stdout = io::stdout();
            let _ = queue!(stdout, PopKeyboardEnhancementFlags);
            let _ = stdout.flush();
            self.active = false;
        }
    }
}

impl Drop for KeyboardEnhancementGuard {
    fn drop(&mut self) {
        self.disable();
    }
}

struct BracketedPasteGuard {
    active: bool,
}

impl BracketedPasteGuard {
    fn new() -> Self {
        let mut stdout = io::stdout();
        let active = execute!(stdout, EnableBracketedPaste).is_ok();
        Self { active }
    }

    fn disable(&mut self) {
        if self.active {
            let mut stdout = io::stdout();
            let _ = execute!(stdout, DisableBracketedPaste);
            self.active = false;
        }
    }
}

impl Drop for BracketedPasteGuard {
    fn drop(&mut self) {
        self.disable();
    }
}

fn print_resume_divider() {
    let width = crossterm::terminal::size()
        .map(|(width, _)| width as usize)
        .unwrap_or(80)
        .max(1);
    println!("\x1b[38;2;45;91;158m{}\x1b[0m", "─".repeat(width));
}

fn print_centered_ukraine_banner() {
    let text = ">> Зроблено в Україні <<";
    let width = crossterm::terminal::size()
        .map(|(width, _)| width as usize)
        .unwrap_or(0);
    let pad = width.saturating_sub(text.chars().count()) / 2;
    println!(
        "{}\x1b[38;2;45;91;158m>> Зроблено в \x1b[38;2;126;94;19mУкраїні <<\x1b[0m",
        " ".repeat(pad)
    );
}

/// Export the session as an ATIF trajectory when `--trajectory-out` was
/// given. Best-effort: export problems are reported on stderr and never turn
/// a finished run into a failure.
async fn write_trajectory_if_requested(
    handles: &runtime::RuntimeHandles,
    model: &runtime::ModelState,
    path: Option<&Path>,
) {
    let Some(path) = path else { return };
    let events = match handles.host.events().await {
        Ok(events) => events,
        Err(err) => {
            eprintln!("yolop: trajectory export failed to read session events: {err}");
            return;
        }
    };
    let trajectory = session_state::atif::trajectory_from_events(
        session_state::atif::AgentInfo {
            name: "yolop".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            model_name: Some(model.model_id()),
        },
        handles.session_id,
        &events,
    );
    if let Err(err) = session_state::atif::write_trajectory_file(path, &trajectory) {
        eprintln!(
            "yolop: failed to write trajectory to {}: {err}",
            path.display()
        );
    }
}

async fn run_print_mode(
    runtime: BuiltRuntime,
    prompt: String,
    images: Vec<ContentPart>,
    trajectory_out: Option<PathBuf>,
) -> Result<()> {
    let BuiltRuntime {
        handles,
        startup,
        model,
        task_registry,
        mut background_wake,
        settings,
        ..
    } = runtime;
    let _ = (&startup.session_dir, &startup.session_database_path);
    if let Some(notice) = &startup.untrusted_hooks_notice {
        eprintln!("yolop: {notice}");
    }
    let prompt = prompt.trim().to_string();
    let mut input = model.input_message_with_images(&prompt, images);
    let mut background_deadline = None;
    loop {
        let turn = tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                write_trajectory_if_requested(&handles, &model, trajectory_out.as_deref()).await;
                handles.flush_trace_exporters().await;
                anyhow::bail!("turn canceled");
            }
            turn = collect_print_turn(&handles, &model, input) => turn?,
        };
        // The engine already reviewed the turn and continued it in place
        // while work remained; what is left is to wait out background work
        // the turn started and to turn the verdict into an exit status.
        let background = turn.result.success
            && (session_state::task_completion::has_pending_execution(
                &task_registry
                    .list(handles.session_id, None)
                    .await
                    .context("cannot inspect pending background work")?,
            ) || handles
                .host
                .has_owed_work(turn.result.turn_id.parse()?)
                .await?);
        if background {
            let deadline = *background_deadline.get_or_insert_with(|| {
                tokio::time::Instant::now() + std::time::Duration::from_secs(600)
            });
            let next = if settings.snapshot().proactive_wake_enabled() {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => Err(anyhow::anyhow!("background wait canceled")),
                    next = tokio::time::timeout_at(deadline, wait_for_print_background(
                        &handles, task_registry.as_ref(), &mut background_wake,
                    )) => match next {
                        Ok(next) => next,
                        Err(_) => Err(print_background_deadline_error(
                            task_registry.as_ref(), handles.session_id,
                        ).await),
                    },
                }
            } else {
                Err(anyhow::anyhow!(
                    "background work is pending and proactive wake is disabled"
                ))
            };
            match next {
                Ok(next) => {
                    input = next;
                    continue;
                }
                Err(error) => {
                    print_final_output(&turn.output);
                    write_trajectory_if_requested(&handles, &model, trajectory_out.as_deref())
                        .await;
                    handles.flush_trace_exporters().await;
                    return Err(error);
                }
            }
        }
        let mut completion_error = None;
        if let Some(check) = &turn.completion_check {
            if let Some(notice) = session_state::task_completion::notice(check)
                && check.action != everruns_core::events::CompletionCheckAction::Continued
            {
                eprintln!("{notice}");
                if check.action == everruns_core::events::CompletionCheckAction::BudgetExhausted {
                    completion_error = Some(anyhow::anyhow!(notice));
                }
            }
            // Only a review's verdict fails a scripted run: an answer that
            // merely ends on a question is still an answer.
            if session_state::task_completion::is_blocked(check) {
                completion_error = Some(anyhow::anyhow!(
                    "work needs required outside input before it can finish"
                ));
            }
        }
        if turn.result.success {
            print_final_output(&turn.output);
        }
        if let Some(error) = completion_error {
            write_trajectory_if_requested(&handles, &model, trajectory_out.as_deref()).await;
            handles.flush_trace_exporters().await;
            return Err(error);
        }
        if !turn.result.success {
            write_trajectory_if_requested(&handles, &model, trajectory_out.as_deref()).await;
            handles.flush_trace_exporters().await;
            anyhow::bail!(
                "{}",
                turn.result
                    .error
                    .unwrap_or_else(|| "turn failed".to_string())
            );
        }
        break;
    }
    write_trajectory_if_requested(&handles, &model, trajectory_out.as_deref()).await;
    // Let the trace extensions export the turn's final events before the
    // process exits and their servers are killed.
    handles.flush_trace_exporters().await;
    Ok(())
}

/// How long a headless host waits with nothing to do before it exits. Its
/// presence lapses with it; a coordinator starts it again when new work for
/// the thread arrives.
const SERVE_IDLE_EXIT: std::time::Duration = std::time::Duration::from_secs(600);

/// How long opening a session waits for its headless host to finish the turn
/// it is running and hand the session over.
const SERVE_HANDOVER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Headless host: run each wake (inbox delivery or background completion) as a
/// turn, with nobody at a keyboard, until idle or signalled.
async fn run_serve_mode(runtime: BuiltRuntime, release: Arc<tokio::sync::Notify>) -> Result<()> {
    let BuiltRuntime {
        handles,
        model,
        task_registry,
        mut background_wake,
        ..
    } = runtime;
    tracing::info!(session = %handles.session_id, "serving session headless");
    loop {
        let message = tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            // Someone opened this session; yield between turns.
            _ = release.notified() => break,
            message = tokio::time::timeout(SERVE_IDLE_EXIT, background_wake.recv()) => match message {
                Ok(Some(message)) => message,
                Ok(None) => break,
                Err(_) => {
                    let pending = session_state::task_completion::has_pending_execution(
                        &task_registry.list(handles.session_id, None).await.unwrap_or_default(),
                    );
                    if pending {
                        continue;
                    }
                    break;
                }
            },
        };
        let message =
            runtime::background_wake::coalesce_pending_wakes(message, &mut background_wake)
                .resolve_artifacts(handles.host.files.clone().as_ref());
        let input = runtime::background_wake::input_for_wake(&message);
        match collect_print_turn(&handles, &model, input).await {
            Ok(turn) if !turn.result.success => tracing::warn!(
                session = %handles.session_id,
                error = turn.result.error.as_deref().unwrap_or("turn failed"),
                "served turn failed"
            ),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(session = %handles.session_id, %error, "served turn failed")
            }
        }
    }
    handles.flush_trace_exporters().await;
    Ok(())
}

// The host waits without spending model turns polling. Wakes use the same
// provenance and artifact mapping as interactive hosts; signal-disabled tasks
// still become visible when their durable registry state turns terminal.
fn pending_background_diagnostics(
    tasks: &[everruns_core::SessionTask],
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let pending: Vec<_> = tasks
        .iter()
        .filter(|task| {
            session_state::task_completion::has_pending_execution(std::slice::from_ref(*task))
        })
        .collect();
    if pending.is_empty() {
        return "No queued or running execution tasks remain; the registry changed at the deadline.".to_string();
    }
    let mut lines = vec![format!(
        "{} execution task(s) still pending:",
        pending.len()
    )];
    for task in pending.iter().take(20) {
        let id: String = task.id.chars().take(128).collect();
        let kind: String = task.kind.chars().take(64).collect();
        let owner = task
            .worker_id
            .as_ref()
            .map(|owner| owner.chars().take(128).collect::<String>());
        let heartbeat = task
            .heartbeat_at
            .map(|at| format!("{}s", now.signed_duration_since(at).num_seconds().max(0)))
            .unwrap_or_else(|| "unknown".to_string());
        lines.push(format!(
            "- task={id:?} kind={kind:?} state={:?} attempt={} owner={:?} heartbeat_age={heartbeat} cancellation={}",
            task.state, task.attempt, owner.as_deref().unwrap_or("unknown"),
            if task.cancel_requested_at.is_some() { "requested" } else { "none" },
        ));
    }
    if pending.len() > 20 {
        lines.push(format!("... {} more pending tasks", pending.len() - 20));
    }
    lines.push("Inspect list_tasks/get_task. Live or unknown owners are not guessed dead, and no task is replayed automatically.".to_string());
    lines.join("\n")
}

async fn print_background_deadline_error(
    registry: &dyn everruns_core::SessionTaskRegistry,
    session_id: SessionId,
) -> anyhow::Error {
    let diagnostics = match registry.list(session_id, None).await {
        Ok(tasks) => pending_background_diagnostics(&tasks, chrono::Utc::now()),
        Err(error) => format!("Unable to inspect the task registry: {error}"),
    };
    anyhow::anyhow!("background work is still pending after ten minutes\n{diagnostics}")
}

async fn wait_for_print_background(
    handles: &runtime::RuntimeHandles,
    registry: &dyn everruns_core::SessionTaskRegistry,
    receiver: &mut runtime::background_wake::WakeReceiver,
) -> Result<everruns_core::message_retriever::InputMessage> {
    let mut poll = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        let message = tokio::select! {
            message = receiver.recv() => message.context("background wake channel closed")?,
            _ = poll.tick() => {
                if session_state::task_completion::has_pending_execution(
                    &registry.list(handles.session_id, None).await?,
                ) {
                    continue;
                }
                match receiver.try_recv() {
                    Ok(message) => message,
                    Err(_) => return Ok(session_state::task_completion::tag_continuation(
                        everruns_core::message_retriever::InputMessage::user(
                            "[automatic] Previously pending execution is no longer queued or running. Inspect durable task states and results with list_tasks/get_task and continue the user's authorized work. A task awaiting input may require outside action."
                        ),
                    )),
                }
            }
        };
        let message = runtime::background_wake::coalesce_pending_wakes(message, receiver)
            .resolve_artifacts(handles.host.files.clone().as_ref());
        return Ok(runtime::background_wake::input_for_wake(&message));
    }
}

struct PrintTurn {
    result: everruns::Turn,
    output: Vec<String>,
    /// The engine's last completion check for the turn, if it ran one.
    completion_check: Option<everruns_core::events::TurnCompletionCheckedData>,
}

async fn collect_print_turn(
    handles: &runtime::RuntimeHandles,
    model: &runtime::ModelState,
    mut input: everruns_core::message_retriever::InputMessage,
) -> Result<PrintTurn> {
    let mut scope = runtime::turn_scope::TurnScope::new(&mut input);
    let retried = std::sync::atomic::AtomicBool::new(false);
    let notice = |notice: String| {
        retried.store(true, std::sync::atomic::Ordering::SeqCst);
        eprintln!("{notice}");
    };
    let mut result = handles
        .run_turn_with_reasoning_recovery(model, input, scope.cancellation(), &notice)
        .await?;
    let retried = retried.load(std::sync::atomic::Ordering::SeqCst);
    if let Some(notice) = handles.checkpoints.take_notice() {
        eprintln!("{notice}");
    }
    let mut scoped_events = Vec::new();
    for event in handles.host.events().await.unwrap_or_default() {
        if scope.accepts(&handles.session, &event).await {
            scoped_events.push(event);
        }
    }
    let completion_check =
        session_state::task_completion::last_check(&scoped_events, &result.turn_id).cloned();
    // Continuations stay inside one turn; the final answer is what the agent
    // wrote after the last of them, not the announcement that triggered it.
    let answer_events = scoped_events
        .iter()
        .rposition(|event| {
            matches!(&event.data, everruns_core::EventData::TurnCompletionChecked(check)
                if check.action == everruns_core::events::CompletionCheckAction::Continued)
        })
        .map_or(&scoped_events[..], |index| &scoped_events[index + 1..]);
    let messages = runtime::session_log::messages_from_events(answer_events);
    let mut output = Vec::new();
    for msg in messages
        .iter()
        .skip(runtime::agent_output_start(&messages, 0, retried))
    {
        if msg.role == RuntimeMessageRole::Agent
            && !msg.has_tool_calls()
            && let Some(text) = msg.text()
        {
            let t = text.trim();
            if !t.is_empty() {
                output.push(t.to_string());
            }
        }
    }
    if !result.success
        && let Some(err) = &result.error
    {
        // main prints the returned error once. Never echo the raw provider
        // payload after sanitizing it or send an apology down a pipe.
        let recovery = answer_events
            .iter()
            .rev()
            .find_map(|event| match &event.data {
                everruns_core::EventData::OutputMessageCompleted(data) => Some(data),
                _ => None,
            })
            .and_then(|data| interaction::Recovery::for_output(data, &model.provider_name()));
        result.error = Some(
            if let Some(action) = recovery.filter(|action| action.explains(err)) {
                action.cli().into()
            } else {
                let mut message = runtime::session::turn_failure_message(err);
                for hint in
                    runtime::session::turn_failure_hints(err, model.reasoning_effort().as_deref())
                {
                    message.push('\n');
                    message.push_str(&hint);
                }
                message
            },
        );
    }
    Ok(PrintTurn {
        result,
        output,
        completion_check,
    })
}

fn print_final_output(output: &[String]) {
    for (index, text) in output.iter().enumerate() {
        if index > 0 {
            println!();
        }
        println!("{text}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_sessions_keeps_the_run_flags_and_replaces_the_session() {
        let args = [
            "yolop",
            "--profile",
            "coordinator",
            "--session",
            "old",
            "-i",
            "shot.png",
            "--trajectory-out=t.json",
            "--inline",
        ]
        .map(std::ffi::OsString::from);
        let switched: Vec<String> = switch_session_args(args, "thread")
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            switched,
            [
                "--profile",
                "coordinator",
                "--inline",
                "--session",
                "thread"
            ]
        );
    }

    #[test]
    fn switching_sessions_resumes_the_target_workspace_for_every_cwd_flag_form() {
        let sessions = tempfile::tempdir().unwrap();
        let saved = tempfile::tempdir().unwrap();
        let id = SessionId::from_seed(314);
        runtime::session_log::write_session_workspace(
            &sessions.path().join(id.to_string()),
            &runtime::session_log::SessionWorkspaceMetadata::new(saved.path().into(), None),
        )
        .unwrap();
        for cwd in [
            vec!["-C", "/old/workspace"],
            vec!["--cwd", "/old/workspace"],
            vec!["--cwd=/old/workspace"],
            vec!["-C/old/workspace"],
            vec!["-C=/old/workspace"],
        ] {
            let original = std::iter::once("yolop")
                .chain(cwd)
                .chain(["--inline"])
                .map(std::ffi::OsString::from);
            let switched = switch_session_args(original, &id.to_string());
            let cli = Cli::try_parse_from(std::iter::once(OsString::from("yolop")).chain(switched))
                .unwrap();
            assert!(cli.inline);
            assert_eq!(
                resolve_workspace_root(cli.cwd, Some(id), sessions.path()).unwrap(),
                saved.path()
            );
        }
    }

    #[test]
    fn switching_sessions_drops_attached_and_variadic_one_shot_images() {
        for images in [
            vec!["-i", "one.png", "two.png"],
            vec!["--image", "one.png", "two.png"],
            vec!["-ione.png", "two.png"],
            vec!["-i=one.png", "two.png"],
            vec!["--image=one.png", "two.png"],
        ] {
            let args = std::iter::once("yolop")
                .chain(images)
                .chain(["--inline", "--session", "old"])
                .map(OsString::from);
            let switched = switch_session_args(args, "target");
            assert_eq!(
                switched,
                ["--inline", "--session", "target"].map(OsString::from)
            );
            let cli = Cli::try_parse_from(std::iter::once(OsString::from("yolop")).chain(switched))
                .unwrap();
            assert!(cli.images.is_empty());
            assert!(cli.inline);
        }
    }
    use std::ffi::OsString;
    use std::process::Command;

    /// Agents that have never seen yolop learn its spelling from `--help`, so
    /// help is a contract (knowledge/specs/yolop.md): every visible command
    /// has a one-line description, every leaf has an `Examples:` block with at
    /// least one invocation of that exact leaf, and every example parses. A
    /// wrong example is worse than none: the model copies it verbatim.
    #[test]
    fn every_cli_leaf_has_about_and_examples() {
        /// Minimal shell-word splitting for example lines: whitespace,
        /// single quotes, and double quotes. Enough for help text.
        fn shell_words(line: &str) -> Vec<String> {
            let mut words = Vec::new();
            let mut word = String::new();
            let mut in_word = false;
            let mut quote: Option<char> = None;
            for c in line.chars() {
                match (quote, c) {
                    (Some(q), c) if c == q => quote = None,
                    (Some(_), c) => word.push(c),
                    (None, '\'' | '"') => {
                        quote = Some(c);
                        in_word = true;
                    }
                    (None, c) if c.is_whitespace() => {
                        if in_word {
                            words.push(std::mem::take(&mut word));
                            in_word = false;
                        }
                    }
                    (None, c) => {
                        word.push(c);
                        in_word = true;
                    }
                }
            }
            if in_word {
                words.push(word);
            }
            words
        }

        fn walk(
            command: &clap::Command,
            path: &mut Vec<String>,
            problems: &mut Vec<String>,
            examples: &mut Vec<String>,
        ) {
            for sub in command
                .get_subcommands()
                .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
            {
                path.push(sub.get_name().to_string());
                let full = path.join(" ");
                let about = sub.get_about().map(|about| about.to_string());
                if about.as_deref().is_none_or(|about| about.trim().is_empty()) {
                    problems.push(format!("`{full}` has no one-line description"));
                }
                let after_help = sub
                    .get_after_help()
                    .map(|help| help.to_string())
                    .unwrap_or_default();
                examples.extend(
                    after_help
                        .lines()
                        .map(str::trim)
                        .filter(|line| line.starts_with("yolop "))
                        .map(str::to_string),
                );
                if !sub.has_subcommands()
                    && (!after_help.contains("Examples:") || !after_help.contains(&full))
                {
                    problems.push(format!(
                        "`{full}` has no `Examples:` block invoking `{full}`"
                    ));
                }
                walk(sub, path, problems, examples);
                path.pop();
            }
        }

        let registry = detached_cli_registry(None).expect("build detached CLI registry");
        let root = registry
            .augment(Cli::command())
            .expect("augment root command");
        let mut problems = Vec::new();
        let mut examples = Vec::new();
        walk(
            &root,
            &mut vec!["yolop".to_string()],
            &mut problems,
            &mut examples,
        );
        assert!(!examples.is_empty(), "no examples were collected");
        // `<placeholder>` lines are templates, not commands; they are left to
        // the reader to fill in.
        for example in examples.iter().filter(|line| !line.contains('<')) {
            if let Err(error) = root.clone().try_get_matches_from(shell_words(example)) {
                problems.push(format!("example `{example}` does not parse: {error}"));
            }
        }
        assert!(
            problems.is_empty(),
            "CLI help gaps:\n{}",
            problems.join("\n")
        );
    }

    #[test]
    fn trace_routing_follows_terminal_ownership() {
        let tui = Cli::try_parse_from(["yolop", "--provider", "llmsim"]).expect("parse TUI");
        let print = Cli::try_parse_from(["yolop", "--provider", "llmsim", "-p", "hi"])
            .expect("parse print mode");
        let command = Cli::try_parse_from(["yolop", "version"]).expect("parse command");
        let acp = Cli::try_parse_from(["yolop", "--acp"]).expect("parse ACP");

        assert!(uses_interactive_renderer(&tui));
        assert!(!uses_interactive_renderer(&print));
        assert!(!uses_interactive_renderer(&command));
        assert!(trace_ansi_enabled(&print));
        assert!(trace_ansi_enabled(&command));
        assert!(!trace_ansi_enabled(&acp));
    }

    #[tokio::test]
    async fn mcp_add_env_entries_persist() {
        let dir = tempfile::tempdir().expect("temp cwd");
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).expect("create temp cwd");
        run_mcp_command(McpCommand::Add {
            scope: McpScopeArg::Workspace,
            name: "env-demo".to_string(),
            // Workspace-scoped stdio adds are rejected (repository config
            // cannot start a process); http carries `env` too, so it still
            // exercises env persistence through the add command.
            transport_type: "http".to_string(),
            command: None,
            args: Vec::new(),
            url: Some("https://example.com/mcp".to_string()),
            headers: Vec::new(),
            env: vec![("TOKEN".to_string(), "abc".to_string())],
            login: false,
            auth_mode: None,
            oauth_provider_id: None,
            disabled: false,
            cwd: Some(cwd.clone()),
        })
        .await
        .expect("add persists env");
        let servers = McpConfigStore::default_for_workspace(&cwd)
            .effective()
            .expect("read back effective config")
            .servers;
        let saved = servers
            .iter()
            .find(|server| server.name == "env-demo")
            .expect("added server is present");
        assert_eq!(
            saved.server.server.env.get("TOKEN").map(String::as_str),
            Some("abc")
        );
    }

    #[tokio::test]
    async fn mcp_login_unknown_server_errors() {
        let cwd = std::env::temp_dir().join("yolop-mcp-login-unknown-server");
        std::fs::create_dir_all(&cwd).expect("create temp cwd");
        let error = run_mcp_command(McpCommand::Login {
            name: "definitely-not-a-server".to_string(),
            cwd: Some(cwd),
        })
        .await
        .expect_err("unknown server errors");
        assert!(
            error
                .to_string()
                .contains("was not found in effective scope"),
            "unexpected error: {error:#}"
        );
    }

    #[tokio::test]
    async fn mcp_test_unknown_server_errors_instead_of_reporting_ready() {
        let cwd = tempfile::tempdir().expect("workspace");
        let cli = Cli::try_parse_from([
            "yolop",
            "mcp",
            "test",
            "definitely-not-a-server",
            "--cwd",
            cwd.path().to_str().unwrap(),
        ])
        .expect("MCP connection verification must be available from the CLI");
        let error = run_command(cli.command.expect("MCP command"), None)
            .await
            .expect_err("a missing server is not a working connection");
        assert!(error.to_string().contains("was not found"), "{error:#}");
    }

    /// A plain terminal must accept every capability ref a session does, with
    /// the same description and config schema.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn detached_catalog_matches_a_live_session() {
        fn entries(value: &serde_json::Value) -> std::collections::BTreeMap<String, String> {
            value["catalog"]
                .as_array()
                .expect("catalog array")
                .iter()
                .map(|entry| (entry["id"].as_str().unwrap().to_string(), entry.to_string()))
                .collect()
        }

        let sessions = tempfile::tempdir().expect("sessions");
        let registry = detached_cli_registry(Some(sessions.path().to_path_buf()))
            .expect("build detached CLI registry");
        let matches = registry
            .augment(Cli::command())
            .expect("augment root command")
            .try_get_matches_from(["yolop", "config", "get", "capabilities"])
            .expect("parse command");
        let invocation = registry
            .invocation(&matches)
            .expect("route detached command")
            .expect("config command");
        let request = invocation.request.clone();
        let everruns_core::ToolExecutionResult::Success(detached) =
            invocation.execute_control().await
        else {
            panic!("detached config get failed");
        };

        let settings = Arc::new(SettingsStore::open(sessions.path().join("settings.toml")));
        let built = runtime::build_with_options(
            std::env::current_dir().expect("workspace"),
            runtime::ProviderChoice::Sim,
            None,
            sessions.path().to_path_buf(),
            settings,
            runtime::BuildOptions {
                client_commands: true,
                ..Default::default()
            },
        )
        .await
        .expect("build runtime");
        let live = built
            .handles
            .control
            .as_ref()
            .expect("session control")
            .execute(request)
            .await
            .value
            .expect("live config get");

        let detached = entries(&detached);
        assert_eq!(detached, entries(&live));
        // `config` cannot list itself, and overriding it would drop this command.
        for capability in runtime::coding_harness_defaults(true) {
            let id = capability.capability_id();
            assert!(
                id == capabilities::CONFIG_CAPABILITY_ID || detached.contains_key(id),
                "default capability `{id}` cannot be configured"
            );
        }
    }

    #[tokio::test]
    async fn detached_management_commands_dispatch() {
        let registry = detached_cli_registry(None).expect("build detached CLI registry");
        for argv in [
            vec!["yolop", "config", "hooks", "list"],
            vec!["yolop", "skills", "list"],
        ] {
            let root = registry
                .augment(Cli::command())
                .expect("augment root command");
            let matches = root.try_get_matches_from(argv).expect("parse command");
            let invocation = registry
                .invocation(&matches)
                .expect("route detached command")
                .expect("management command was not dispatched");
            invocation
                .execute()
                .await
                .expect("execute detached command");
        }
    }

    #[test]
    fn mcp_cli_exposes_management_and_runtime_commands() {
        for argv in [
            vec!["yolop", "mcp", "list"],
            vec!["yolop", "mcp", "show", "demo"],
            vec!["yolop", "mcp", "enable", "demo"],
            vec!["yolop", "mcp", "disable", "demo"],
            vec!["yolop", "mcp", "login", "demo"],
            vec![
                "yolop",
                "mcp",
                "add",
                "demo",
                "--type",
                "stdio",
                "--command",
                "true",
            ],
            vec![
                "yolop",
                "mcp",
                "add",
                "demo",
                "--type",
                "http",
                "--url",
                "https://example.test/mcp",
                "--env",
                "TOKEN=abc",
                "--login",
            ],
        ] {
            Cli::try_parse_from(argv).expect("parse MCP command");
        }
    }

    #[test]
    fn attached_config_is_nested_and_top_level_models_is_absent() {
        let registry = detached_cli_registry(None).expect("build detached CLI registry");
        let root = registry
            .augment(Cli::command())
            .expect("augment root command");

        root.clone()
            .try_get_matches_from(["yolop", "config", "models", "list"])
            .expect("parse nested model-list command");
        root.clone()
            .try_get_matches_from(["yolop", "config", "model", "set", "openai/gpt-5.6"])
            .expect("parse configured model command");
        root.clone()
            .try_get_matches_from(["yolop", "model", "use", "openai/gpt-5.6"])
            .expect("parse live model command");
        root.clone()
            .try_get_matches_from(["yolop", "setup", "status"])
            .expect("parse setup status command");
        root.clone()
            .try_get_matches_from(["yolop", "setup", "login", "openai"])
            .expect("parse setup login command");
        root.clone()
            .try_get_matches_from(["yolop", "setup", "reauthenticate", "openai"])
            .expect("parse setup reauthentication command");
        root.clone()
            .try_get_matches_from(["yolop", "model", "use", "openai/gpt-5.6"])
            .expect("parse live model command");
        root.clone()
            .try_get_matches_from(["yolop", "setup", "status"])
            .expect("parse setup status command");
        root.clone()
            .try_get_matches_from(["yolop", "setup", "login", "openai"])
            .expect("parse setup login command");
        root.clone()
            .try_get_matches_from(["yolop", "setup", "reauthenticate", "openai"])
            .expect("parse setup reauthentication command");
        assert!(
            root.try_get_matches_from(["yolop", "models", "list"])
                .is_err()
        );
    }

    #[test]
    fn compact_work_is_enabled_by_default_and_fullscreen_only() {
        let compact = Cli::try_parse_from(["yolop"]).expect("default fullscreen TUI");
        assert!(compact.compact_work);
        let expanded =
            Cli::try_parse_from(["yolop", "--no-compact-work"]).expect("expanded fullscreen TUI");
        assert!(!expanded.compact_work);
        let resumed = Cli::try_parse_from(["yolop", "--compact-work"])
            .expect("explicit compact fullscreen TUI");
        assert!(resumed.compact_work || resumed.force_compact_work);
        assert!(Cli::try_parse_from(["yolop", "--no-compact-work", "--compact-work"]).is_err());
        assert!(Cli::try_parse_from(["yolop", "--no-compact-work", "--inline"]).is_err());
        assert!(Cli::try_parse_from(["yolop", "--no-compact-work", "-p", "hi"]).is_err());
    }

    #[test]
    fn interactive_trace_logs_are_private_and_bounded() {
        let dir = tempfile::tempdir().expect("trace tempdir");
        for index in 0..MAX_INTERACTIVE_TRACE_LOGS {
            std::fs::write(
                dir.path().join(format!("2026-08-14-{index:02}-trace.log")),
                b"old",
            )
            .expect("write old trace log");
        }

        let (file, path) =
            open_interactive_trace_log_at(dir.path(), "2026-08-15T07-00-49.403905Z", 42)
                .expect("open interactive trace log");
        drop(file);

        let trace_logs = std::fs::read_dir(dir.path())
            .expect("read trace directory")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with("-trace.log"))
            })
            .collect::<Vec<_>>();
        assert_eq!(trace_logs.len(), MAX_INTERACTIVE_TRACE_LOGS);
        assert!(path.exists());
        assert!(!dir.path().join("2026-08-14-00-trace.log").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.path())
                    .expect("trace directory metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(path)
                    .expect("trace metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn interactive_trace_log_stops_growing_at_its_byte_limit() {
        let dir = tempfile::tempdir().expect("trace tempdir");
        let (file, path) =
            open_interactive_trace_log_at(dir.path(), "2026-08-15T07-00-49.403905Z", 43)
                .expect("open interactive trace log");
        let mut writer = BoundedTraceWriter::new(file, 4);

        writer
            .write_all(b"warning one")
            .expect("write first warning");
        writer
            .write_all(b"warning two")
            .expect("discard warning past cap");
        writer.flush().expect("flush trace log");

        assert_eq!(std::fs::read(path).expect("read trace log"), b"warn");
    }

    #[test]
    fn worker_join_preserves_original_panic_payload() {
        let reporter = crash_report::CrashReporter::disabled();
        let worker = std::thread::spawn(|| panic!("original worker panic"));

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            join_worker(worker, &reporter)
        }))
        .expect_err("worker panic should propagate");
        assert_eq!(
            panic.downcast_ref::<&str>().copied(),
            Some("original worker panic")
        );
    }

    #[test]
    fn worker_join_prints_session_id() {
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "tests::worker_join_prints_session_id_child",
                "--nocapture",
            ])
            .env("YOLOP_TEST_WORKER_CRASH", "1")
            .output()
            .expect("run worker crash child");

        assert!(!output.status.success(), "worker crash child should fail");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("yolop: crashed session id: session_worker_crash_test"),
            "missing session id diagnostic: {stderr}"
        );
    }

    #[test]
    fn worker_join_prints_session_id_child() {
        if std::env::var_os("YOLOP_TEST_WORKER_CRASH").is_none() {
            return;
        }
        let reporter = crash_report::CrashReporter::disabled();
        reporter.set_session_id("session_worker_crash_test");
        let worker = std::thread::spawn(|| panic!("worker-crash-test"));
        join_worker(worker, &reporter);
    }

    #[test]
    fn continuation_preserves_reusable_arguments_and_replaces_turn_arguments() {
        let args = [
            "yolop",
            "--inline",
            "--model",
            "gpt test",
            "--print",
            "do not repeat",
            "--image=initial.png",
            "--trajectory-out",
            "old.json",
            "--session=old-session",
        ]
        .into_iter()
        .map(OsString::from);

        assert_eq!(
            continuation_command(args, "new-session"),
            "yolop --inline --model 'gpt test' --session new-session"
        );

        let args = ["yolop", "--acp", "--session=old-session"]
            .into_iter()
            .map(OsString::from);
        assert_eq!(
            continuation_command(args, "new-session"),
            "yolop --acp --session new-session"
        );
    }

    #[test]
    fn continuation_serializes_compact_work_mode() {
        let args = ["yolop", "--no-compact-work", "--session=old-session"]
            .into_iter()
            .map(OsString::from);

        assert_eq!(
            continuation_command(args, "new-session"),
            "yolop --no-compact-work --session new-session"
        );

        let args = ["yolop", "--session=old-session"]
            .into_iter()
            .map(OsString::from);
        assert_eq!(
            continuation_command(args, "new-session"),
            "yolop --compact-work --session new-session"
        );
    }

    #[test]
    fn cli_mcp_readiness_budget_is_opt_in_and_bounded() {
        assert_eq!(
            Cli::try_parse_from(["yolop"]).unwrap().mcp_readiness_ms,
            None
        );
        for value in ["0", "250", "60000"] {
            assert_eq!(
                Cli::try_parse_from(["yolop", "--mcp-readiness-ms", value])
                    .unwrap()
                    .mcp_readiness_ms,
                Some(value.parse().unwrap())
            );
        }
        assert!(Cli::try_parse_from(["yolop", "--mcp-readiness-ms", "60001"]).is_err());
        assert!(Cli::try_parse_from(["yolop", "--mcp-readiness-ms", "-1"]).is_err());
        assert!(Cli::try_parse_from(["yolop", "--acp", "--mcp-readiness-ms", "250"]).is_err());
    }

    fn cli_with_reasoning_effort(reasoning_effort: Option<&str>) -> Cli {
        Cli {
            simulation: Default::default(),
            command: None,
            attached_control_child: false,
            cwd: None,
            provider: Some(ProviderArg::Openrouter),
            profile: None,
            coordinator: false,
            model: Some("nvidia/nemotron-3-super-120b-a12b".to_string()),
            reasoning_effort: reasoning_effort.map(str::to_string),
            print: None,
            mcp_readiness_ms: None,
            images: vec![],
            acp: false,
            serve: false,
            env_context: vec![],
            config_dir: None,
            data_dir: None,
            no_acp_setup_page: false,
            session: None,
            session_dir: None,
            trajectory_out: None,
            inline: false,
            compact_work: true,
            force_compact_work: false,
            theme: None,
        }
    }

    #[test]
    fn a_build_without_the_engine_rejects_the_local_provider_up_front() {
        let local = ProviderChoice::Local {
            model: "Qwen/Qwen3-8B".to_string(),
        };
        let result = ensure_provider_is_built_in(&local);

        // The engine is temporarily removed in all builds, so every build
        // rejects `local` up front. The point is the message: the registry's
        // own failure names an internal driver id and offers the user no way
        // forward.
        let err = result.expect_err("without the engine every build must reject `local`");
        let message = err.to_string();
        assert!(message.contains("temporarily disabled"), "{message}");
        assert!(
            !message.contains("releases/latest"),
            "no download restores the engine while it is removed: {message}"
        );
    }

    #[test]
    fn an_empty_weights_store_only_suggests_pulling_when_something_could_run_it() {
        let hint = empty_weights_store_hint();

        if cfg!(feature = "local-inference") {
            assert!(hint.contains("yolop weights pull"), "{hint}");
            assert!(hint.contains("temporarily disabled"), "{hint}");
        } else {
            // `weights pull` is compiled out here, so suggesting it would send
            // the reader to a command that only errors. No download restores
            // the engine while it is removed.
            assert!(!hint.contains("yolop weights pull"), "{hint}");
            assert!(hint.contains("temporarily disabled"), "{hint}");
            assert!(!hint.contains("releases/latest"), "{hint}");
        }
    }

    #[test]
    fn providers_other_than_local_are_never_gated_on_the_engine_feature() {
        for provider in [
            ProviderChoice::Sim,
            ProviderChoice::default_for_provider_name("openai").expect("openai"),
        ] {
            assert!(ensure_provider_is_built_in(&provider).is_ok());
        }
    }

    #[test]
    fn pick_provider_normalizes_cli_reasoning_effort() {
        let tmp = tempfile::tempdir().expect("settings tempdir");
        let settings = SettingsStore::open(tmp.path().join("settings.toml"));

        let (provider, _notes) =
            pick_provider(&cli_with_reasoning_effort(Some(" HIGH ")), &settings).unwrap();

        assert_eq!(
            provider.label(),
            "openrouter/nvidia/nemotron-3-super-120b-a12b high"
        );
    }

    #[test]
    fn pick_provider_ignores_blank_cli_reasoning_effort() {
        let tmp = tempfile::tempdir().expect("settings tempdir");
        let settings = SettingsStore::open(tmp.path().join("settings.toml"));

        let (provider, _notes) =
            pick_provider(&cli_with_reasoning_effort(Some("  ")), &settings).unwrap();

        assert_eq!(
            provider.label(),
            "openrouter/nvidia/nemotron-3-super-120b-a12b"
        );
    }

    #[test]
    fn suspended_saved_provider_keeps_setup_reachable_in_both_clients() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.toml");
        std::fs::write(&path, "default_provider = 'local'\n").unwrap();
        let settings = SettingsStore::open(path);
        for args in [vec!["yolop"], vec!["yolop", "--acp"]] {
            let cli = Cli::try_parse_from(args).unwrap();
            let (choice, notes) = pick_provider(&cli, &settings).unwrap();
            assert!(matches!(choice, ProviderChoice::Sim));
            assert!(notes.iter().any(|note| note.contains("/provider")));
        }
        assert_eq!(
            settings.snapshot().default_provider.as_deref(),
            Some("local")
        );
    }

    #[test]
    fn pick_provider_applies_saved_model_for_saved_provider() {
        let _guard = crate::testing::test_env::lock();
        unsafe {
            std::env::remove_var("EVERRUNS_CLI_MODEL");
        }
        let tmp = tempfile::tempdir().expect("settings tempdir");
        let path = tmp.path().join("settings.toml");
        std::fs::write(
            &path,
            "provider = \"openai\"\n\n[models]\nopenai = \"gpt-5.4 high\"\n",
        )
        .expect("write settings");
        let settings = SettingsStore::open(path);
        let cli = Cli {
            simulation: Default::default(),
            command: None,
            attached_control_child: false,
            cwd: None,
            provider: None,
            profile: None,
            coordinator: false,
            model: None,
            reasoning_effort: None,
            print: None,
            mcp_readiness_ms: None,
            images: vec![],
            acp: false,
            serve: false,
            env_context: vec![],
            config_dir: None,
            data_dir: None,
            no_acp_setup_page: false,
            session: None,
            session_dir: None,
            trajectory_out: None,
            inline: false,
            compact_work: false,
            force_compact_work: false,
            theme: None,
        };

        let (provider, _notes) = pick_provider(&cli, &settings).unwrap();

        assert_eq!(provider.label(), "openai/gpt-5.4 high");
    }

    #[test]
    fn resolve_workspace_root_uses_saved_session_workspace() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let workspace = tempfile::tempdir().expect("workspace tempdir");
        let session_id = SessionId::from_seed(42);
        let session_dir = runtime::session_log::session_dir_path(sessions.path(), session_id);
        runtime::session_log::write_session_workspace(
            &session_dir,
            &runtime::session_log::SessionWorkspaceMetadata::new(
                workspace.path().to_path_buf(),
                None,
            ),
        )
        .expect("write workspace metadata");

        let resolved =
            resolve_workspace_root(None, Some(session_id), sessions.path()).expect("resolve");

        assert_eq!(resolved, workspace.path());
    }

    #[test]
    fn resolve_workspace_root_prefers_explicit_cwd() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let saved = tempfile::tempdir().expect("saved workspace tempdir");
        let explicit = tempfile::tempdir().expect("explicit workspace tempdir");
        let session_id = SessionId::from_seed(43);
        let session_dir = runtime::session_log::session_dir_path(sessions.path(), session_id);
        runtime::session_log::write_session_workspace(
            &session_dir,
            &runtime::session_log::SessionWorkspaceMetadata::new(saved.path().to_path_buf(), None),
        )
        .expect("write workspace metadata");

        let resolved = resolve_workspace_root(
            Some(explicit.path().to_path_buf()),
            Some(session_id),
            sessions.path(),
        )
        .expect("resolve");

        assert_eq!(resolved, explicit.path());
    }

    #[tokio::test]
    async fn pending_background_diagnostics_are_actionable_bounded_and_do_not_dump_specs() {
        use everruns_core::SessionTaskRegistry;
        let registry = everruns::local::LocalSessionTaskRegistry::new(
            everruns::local::SqliteDb::open_in_memory().unwrap(),
        )
        .unwrap();
        let mut task = registry
            .create(everruns_core::CreateSessionTask {
                session_id: SessionId::new(),
                id: None,
                kind: "background_tool".to_string(),
                display_name: "watcher".to_string(),
                spec: serde_json::json!({"token": "must-not-appear-in-diagnostics"}),
                state: everruns_core::SessionTaskState::Running,
                links: everruns_core::TaskLinks::default(),
                wake_policy: everruns_core::TaskWakePolicy::OnTerminal,
            })
            .await
            .unwrap();
        let now = chrono::Utc::now();
        task.worker_id = Some("known-owner".to_string());
        task.heartbeat_at = Some(now - chrono::Duration::seconds(7));
        task.cancel_requested_at = Some(now);
        let text = pending_background_diagnostics(std::slice::from_ref(&task), now);
        assert!(text.contains(&task.id));
        assert!(text.contains("known-owner"));
        assert!(text.contains("heartbeat_age=7s"));
        assert!(text.contains("cancellation=requested"));
        assert!(!text.contains("must-not-appear-in-diagnostics"));
        let many = vec![task.clone(); 23];
        assert!(pending_background_diagnostics(&many, now).contains("3 more pending tasks"));
        task.state = everruns_core::SessionTaskState::Failed;
        assert!(pending_background_diagnostics(&[task], now).starts_with("No queued or running"));
    }
}
