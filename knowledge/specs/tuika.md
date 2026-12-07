---
type: Architecture Specification
title: Tuika dependency
description: Defines Yolop's relationship to the tuika terminal-UI toolkit and how the host wires into its boundaries.
---

# Tuika dependency

## Why

Yolop's full-screen renderer needs layout, overlays, focus, a component set, and
a streaming markdown renderer. Those are toolkit concerns, not agent concerns.
They began life inside this repository, grew a clean host-agnostic boundary, and
now live in [`everruns/tuika`](https://github.com/everruns/tuika) as published
crates.

Keeping them out of this workspace is the point, not an accident of packaging.
A toolkit that ships from the host's repository accumulates host-shaped
shortcuts: a component that reads a yolop config value, a layout special case
for the transcript, an escape sequence gated on a `YOLOP_*` env var. The
repository split makes each of those a visible cross-repository change rather
than a one-line convenience.

## What

Yolop depends on four tuika crates:

- `tuika`, the toolkit. Normally version-pinned from crates.io like any other
  dependency, with no path override. See *Tracking tuika main* below for the
  one exception.
- `tuika-codeformatters`, the tree-sitter `Highlighter` implementation. Kept
  separate upstream so tuika core stays grammar-free.
- `tuika-mermaid`, the `MarkdownBlockRenderer` that turns ` ```mermaid ` fences
  into Unicode cell diagrams. Kept separate upstream so tuika core takes on no
  diagram engine.
- `tuika-html`, the safe block-HTML renderer. It maps supported semantic HTML
  to styled terminal text and ignores unsafe elements and attributes.

## Tracking tuika main

Between tuika releases the owner may point all four crates at tuika's `main`
branch (one git source, so the binary holds one `tuika`) to adopt a release
that is about to be cut. That state is for unreleased `main` only: `cargo
publish` refuses a git dependency, so a yolop release first moves the four
crates back to the published versions. Cargo.lock pins the exact revision.

## Custom loop, runner parts

Yolop drives its own event loop over `Terminal` rather than tuika's `Runner`,
because its loop awaits turns, capability commands, and background work
between frames. Runner features that have a custom-loop half are adopted
through that half, in `tui/terminal_reports.rs`:

- OSC 7501 program status through `StatusReporter`, with the OSC 9;4
  indicator mirrored from the same value. The exit rule clears `working` and
  `blocked` but leaves `done` and `error` for the user. A `working` record
  carries the status bar's activity line as `msg=` and todo-list completion as
  `progress=`; `blocked` names the action awaiting approval or the pending
  reply, and `error` the failure. Text is folded to one control-free line,
  since tuika drops a report whose text holds control characters.
- The task tree as OSC 7501 child records through `TaskReporter`: unfinished
  tasks under the ancestors that hold them.
- The window title through `WindowTitle`, restored at exit and around the
  external editor.
- OSC 7577 resume commands through `program_resume::Reporter`. The token is
  removed from the process environment first thing in `main`, so no child
  process inherits it; a deliberate quit clears the command.
- Desktop notifications through `attention::Notifier`, rate limited, with
  `Protocol::detect` behind the inbox's Auto setting.

Runner-only features wait for a runner migration or a custom-loop half
upstream: following the OS color scheme and in-app OSC 5522 clipboard reads
both need tuika's own input decoder in place of crossterm's, and
screen-reader mode needs the `AccessFrame` and `Narrator` wiring. The
blocking `clipboard_read::read` is not safe mid-session, because its reader
thread keeps consuming stdin when a terminal never answers.

## Screen modes

Both renderers are tuika screen modes rather than two hand-rolled hosts:
`ScreenMode::Alternate` for the fullscreen default, and
`ScreenMode::SplitFooter` for `--inline`. The mode decides the viewport, and the
toolkit owns the split-footer mechanics that yolop used to open-code, pinning
the footer to the terminal's last rows across resizes (`pin_footer`), publishing
a block above it (`publish_block`), and handing its rows back at exit
(`close_footer`), so the shell prompt resumes below the transcript.

What stays here is what yolop *publishes*: which transcript lines are final
enough to leave the frame, and the fact that a published block is never
repainted, so anything live, the composer, the status bar, the busy
indicator, belongs in the footer.

A line is shown in exactly one place. The footer paints what has not been
published yet, and the flush holds back exactly the rows those lines cover, a
row-level cut, splitting an entry when one straddles the edge, so the region is
neither doubled nor left half empty. The retained tail is published as it is
pushed out, and in full at exit: the footer's rows are handed back there, so an
unpublished line would be erased rather than left with the session.

## Where the boundary falls

tuika owns *presentation*; yolop owns *acquisition and meaning*. Concretely:

| Concern | tuika provides | Yolop supplies |
| --- | --- | --- |
| Code highlighting | `CodeBlock` framing, gutter, wrapping | the `Highlighter` (`tuika-codeformatters`) |
| Markdown images | block reservation and protocol emission | an `ImageResolver` that decodes bytes to RGBA |
| Mermaid fences | the `FencedBlockRenderer` boundary | the renderer (`tuika-mermaid`) and telling the model the TUI paints them ([system prompt](./system-prompt.md)) |
| Key bindings | the keymap engine (chords, sequences, gated layers, dispatch) | the binding table and what each command *means* |
| Input routing | `Router` stages, and the `FocusRegistry` ownership they read | which modal state owns input, and in what order |
| Links | OSC 8 encoding and the `LinkPolicy` sanitizer | which schemes are allowed, and the transcript's link runs |
| Program status | `StatusReporter`, `TaskReporter`, the OSC 9;4 mirror, `WindowTitle`, OSC 7577 `Reporter`, `Notifier` | the lifecycle values, the task tree, the title text, the resume argv, and notification consent and wording |
| Composer | `TextAreaState` (selection, undo, word motions, mouse) and text chips | when Enter submits, what a chip is labelled, and where a draft is saved |
| Prompt history | `InputHistory` recall and reverse search | the JSONL `HistoryStore` and when search may start |
| Status badges | `BadgeState` glyphs and styles | the mapping from task states to badges |
| Colors and images | color-depth downsampling, Kitty placeholder placement | the palette and when images show |
| Live data | reading shared state at render time | producing it and requesting redraws |

Yolop's keymap adoption is the clearest case of the split: tuika resolves a
translated key to a named command, and yolop decides that the resulting command
interrupts a turn, opens the activity rail, or starts a reverse search. The
engine's precedence is yolop's choice too, the global layer is ungated and runs
at the router's `Pre` stage, ahead of every surface, which reproduces the
precedence the former inline `match` had: global chords fire in any mode,
mid-turn, during setup, or with an overlay open. A key that no binding matches
falls through to whichever surface owns input.

Routing is the same split one layer down. tuika owns *how* an event reaches a
surface, and yolop owns *who* the surfaces are: one ordered table names them
(reverse search, sandbox approval, background panel, extension ask, a running
turn's Esc claim, setup, composer) and every event kind is delivered against it.
Two properties are load-bearing and neither is tuika's to enforce:

- **Ownership is derived once, not per event kind.** A key and a paste consult
  the same table. When they did not, only the key chain knew about the sandbox
  approval prompt, so pasted text landed in the composer behind an open dialog.
  A new surface is added in one place or it is wrong everywhere.
- **Reverse search outranks the global chords.** It owns the keyboard outright,
  Ctrl+C included, which cancels the search rather than arming exit. `Pre` is
  the router's first stage and no surface can outrank it, so this exception is
  written into the `Pre` handler rather than declared.

A running turn is a *partial* claim rather than a modal: it takes Esc and
nothing else, so every other key reaches the surface underneath. That is why
ownership is resolved against the event rather than once per frame.

Link activation is the other case worth stating, because it is a *negative*
requirement: OSC 8 targets are activated by the terminal emulator, using its
platform-native modifier. Yolop must not also open the URL from the mouse event
it receives, or a modifier-click opens the browser twice. See
[`presentation.md`](./presentation.md).

## Constraints

- **No path dependency, no fork, and no git dependency in a release.** If a
  change is needed in the toolkit, it lands and releases upstream first, then
  the version is bumped here. A git or path dependency is not a shortcut but a
  dead end for releases: `cargo publish` refuses a dependency without a version
  requirement, so it makes yolop unreleasable for as long as it stays. The only
  exception is *Tracking tuika main* above, on unreleased `main`.
- **A yolop-only feature does not belong upstream.** If a proposed tuika change
  only makes sense for yolop, the right shape is a new boundary (a trait, a state
  type, a callback) that yolop fills in.
- **The companion crates move with tuika.** `tuika-codeformatters`,
  `tuika-mermaid`, and `tuika-html` pin a compatible `tuika` range, so bumping
  one usually means bumping the full set.
- **Mermaid fences stay diagrams at every transcript width.** `tuika-mermaid`
  lays content out at its natural size and ignores the offered width. Yolop
  preserves that diagram output rather than replacing wide charts with source;
  viewport clipping is a presentation concern for tuika.
- **`ratatui` stays aligned.** Yolop and tuika must resolve to one shared
  `ratatui-core`, since the interoperability boundary is a raw `Buffer` from it. A
  `ratatui` major bump is a coordinated change across both repositories.

## Testing boundary

Terminal protocol verification lives upstream in tuika now that the local
gallery demo is gone: tuika's `gallery` example and its per-PR tmux gate prove
the alternate-screen, progress, hyperlink, and truecolor protocol there.
Yolop keeps composition-level tests over its own TUI state and CLI contract.
A toolkit regression surfaces in tuika's gates before a version bump lands
here; a composition regression surfaces in yolop's tests.

## Non-goals

- No vendoring, and no git dependency on tuika in a release.
- No yolop-specific fork of the toolkit.
- No duplication of tuika's own design rationale in this bundle: the toolkit's
  specs live in its repository.

## Related

- [`presentation.md`](./presentation.md)
- [`release.md`](./release.md)
