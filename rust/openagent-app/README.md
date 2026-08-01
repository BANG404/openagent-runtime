# OpenAgent product composition

This crate applies OpenAgent's product defaults to the reusable
`openagent-runtime` execution engine. It resolves the conventional application
data directory, loads and persists product configuration, installs bundled
skills, opens the SQLite conversation store, and selects the launch workspace.

Other Rust applications should depend on `openagent-runtime` directly and use
`RuntimeBuilder` so they can provide their own configuration, storage,
workspace, event bus, transport, and host capabilities.
