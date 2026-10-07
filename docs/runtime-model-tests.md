# Real-model Runtime authoring gate

Run `bun scripts/test-agent-runtime-model.mjs --base origin/main` before pushing
Runtime changes. The diff classifier skips model calls when no
`rust/openagent-runtime/` path changed. The ignored Rust tests exercise the
production structured Flash tasks, approval output and tool-free Chat compaction
with a real provider. The selected test binding exercises the production Chat
summary helper, its four ordered sections, exact identifiers and size budget;
Chat compaction stays tool-free; structured Flash and approval tasks use Rig's
typed extractor and `submit` output function.
Only the library's `local_test_model` tests are selected; unrelated integration
executables do not need to be compiled for this gate.

An explicit `OPENAGENT_TEST_MODEL` keeps the environment-based selection:
`OPENAGENT_TEST_PROVIDER` defaults to `openai`, with `OPENAGENT_TEST_API_KEY`,
`OPENAGENT_TEST_BASE_URL` and `OPENAGENT_TEST_OPENAI_API_MODE` as overrides.
The supported test dialects are OpenAI and Anthropic; OpenAI API mode is
`responses` (default) or `chat_completions`.

Without an explicit model, read `~/.openagent-dev/config.toml` using Bun's TOML
parser and select `defaults.flash_model`. Use `defaults.chat_model` only when no
Flash binding is configured. Resolve the matching enabled provider and its
listed model, credential, base URL and OpenAI API mode. A disabled, missing or
unsupported provider, missing credential, or invalid binding fails before
making a request; do not silently select an unrelated configured model.
`OPENAGENT_TEST_CONFIG` selects another dev configuration file. This discovery
ignores `OPENAGENT_HOME`, so an isolated native fixture cannot hide the dev model
and installed release state is never the automatic source. Explicit test key,
base URL and API mode override the selected dev values; a partial provider
override must match that dev provider.

Read the dev file without modifying it. Pass resolved values only in the Cargo
child environment; do not mutate the caller environment, write credentials to
fixtures, or print the key, URL or configuration. TOML parse failures report a
generic diagnostic because detailed parser errors may quote a credential line.
Logs identify only the selection source, model, provider and pass/fail status.
These requests use synthetic task inputs without submitting a conversation or
modifying dev/release configuration, memory, or conversation records.
