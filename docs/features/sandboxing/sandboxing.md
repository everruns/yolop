# Shell isolation

Yolop does not contain the commands it runs. The model-facing `bash` tool,
background shell jobs, `/shell` and the TUI `!shell` shortcut all start a
normal shell on your machine, with your user account's permissions, network
access and environment.

Earlier versions shipped an optional native sandbox (Seatbelt on macOS,
Landlock plus seccomp on Linux, AppContainer on Windows) with `--sandbox`,
`sandbox` and `approval_policy` settings. It was removed: it was off by
default, it covered only some platforms, and a container or virtual machine
isolates an agent more completely. Yolop now ignores the old `sandbox` and
`approval_policy` keys in existing configuration files.

## Isolating Yolop

Decide how much of your machine the agent may touch, and enforce it outside
Yolop:

- Run Yolop inside a dev container, Docker container or virtual machine that
  mounts only the repository you are working on.
- Run it as a dedicated operating-system user that cannot read your personal
  files or credentials.
- Give it scoped credentials: a fine-grained token for one repository rather
  than your full GitHub login, and no production keys in the environment.

## What still applies

- [Approvals](../approvals.md): soft approval asks, in the conversation,
  before destructive, irreversible or outward-facing steps. Nothing is blocked
  behind a permission prompt.
- Process control: a command that tries to signal Yolop's own process is
  refused before it runs.
- An attached `yolop <subcommand> ...` call inside a shell command talks to
  the current session over a private local endpoint; see
  [Conversation control plane](../conversation-control-plane/conversation-control-plane.md).
