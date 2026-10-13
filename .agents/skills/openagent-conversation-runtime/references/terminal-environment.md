# Terminal launch environment

All ordinary, resumed-approval and delegated terminal tools use the Runtime's
shell command builder. `exec_command`, `terminal_exec` and `terminal_start`
accept `login` and `refresh_environment`, both defaulting to `true`. Explicit
`refresh_environment: true` refreshes before that launch; `false` selects the
ambient Runtime process environment. There is no shared mutable shell session
or environment snapshot to invalidate when a conversation changes.

## Windows

Product bootstrap captures an immutable launch baseline before any agent runs.
Each new local terminal command reads a fresh environment block for the current
Windows user token through `CreateEnvironmentBlock` without inheriting the host
environment. Windows owns machine/user precedence and expanded registry values.
Compare the fresh block with the baseline: unchanged inherited variables follow
system additions, changes and removals; process-only variables and explicit
launch overrides survive. PATH removes baseline system entries and combines
the latest Windows PATH with process-only entries, preserving those extras
first and deduplicating Windows path spellings. A host launched with an already
stale PATH cannot reliably distinguish obsolete entries from deliberate launch
extras; explicit `env.PATH` supplies a deterministic override in that case.

Apply the resulting per-key environment deltas before sandbox preparation, and
resolve the shell executable against the effective PATH. Sandbox backends can
replace the command and must receive its updated environment. Never mutate the
long-lived host environment, clear it after confinement, relax permissions, or
retry a refresh failure using stale values. OS failures are actionable tool
errors; failed baseline reads are retryable. Rust embedders can call
`terminal::initialize_terminal_environment` before agents run; otherwise the
first local terminal launch captures their baseline lazily.

PowerShell `login: true` loads the user's profiles. `false` passes `-NoProfile`.
Commands remain hidden and noninteractive. Native version probes and automation
retain non-login startup; their WSL counterparts retain distribution login
startup. Version parsing must not inject profile output or invent a version.
Cmd has no login mode; Windows refresh still applies.

## POSIX and WSL

POSIX shells use `-lc` for login startup and `-c` otherwise. WSL commands keep
the named distribution and Linux working directory; Windows environment refresh
must not replace their distribution's environment. Explicit WSL `env` entries
are passed through `env` inside the distribution. POSIX has no Windows-style
system environment store: startup files supply persisted changes. Login shells
read the configuration selected by that shell; Bash login is not a guarantee
that every interactive `.bashrc` runs. No shell snapshot is cached.

## Lifetime, overrides and approval

`env` overrides refreshed values for one command. Startup scripts may further
change variables as part of normal login behavior; use `login: false` when an
exact environment is needed. An `export`, `$env:` assignment or venv activation
inside a child affects that process and its descendants only. It never changes
another command or conversation. Existing background processes retain their
launch environment; `write_stdin` does not restart or refresh them.

Approval grants normalize the complete typed arguments, including startup,
refresh and `env` options, and bind them to the conversation and tool. Initial
classification receives the same arguments as execution; omitted defaults and
explicit defaults produce the same grant identity. Resume executes the stored
arguments once, then reads the current system environment under the same
permission profile.

## Verification

Run `terminal::environment::tests` for environment merge, removal, precedence
and native Windows block coverage (including updates to one UUID-named temporary
user variable with guaranteed removal), then `terminal::environment_tests` and
`terminal::tests` for real shell
execution, defaults, login mode, explicit environment, cross-conversation new
tool discovery, existing-process stability and approval identity. Native PATH
fixtures use task-local environment sources and temporary executables, never
modify the user's persisted PATH, and still execute through ordinary tools.
Qualify the SDK workspace only after these cases pass. Inspect the affected
fixture conversation's checkpoint and renderability through the existing
conversation verification workflow. The integration case
`embedded_backend::terminal_environment::terminal_environment_options_survive_approval_and_persist_linked_results`
checks both approve and deny through the ordinary input and interrupt-resume
routes. Set `OPENAGENT_RETAIN_TERMINAL_FIXTURE=1` to retain its approved SQLite
fixture for the read-only checkpoint collector; the test prints the exact path.
