# Plugin local embedding

The authenticated Host Bridge exposes `embedding.status` and `embedding.embed`
to installed, enabled, compatible packages. Identity comes from the existing
package launch token; forged `plugin_id` is rejected before dispatch. Every
operation rechecks package presence and enablement, so a retained token cannot
use the service after removal or disabling. No host-access grant is needed for
inference over text supplied by the caller; no host files or stored memory are
read on its behalf.

The protocol crate owns `PluginEmbeddingRequest`, `PluginEmbeddingStatus` and
`PluginEmbeddingResponse`. Status accepts no arguments and returns `version: 1`,
`supported: true`, readiness, model identity/dimensions and request limits.
Inference accepts `{texts: string[]}` and returns the same version/model identity
plus ordered `vectors`. Reject empty/blank/non-string text, unknown request keys,
more than 32 texts, texts over 8192 UTF-8 bytes or a batch over 65536 bytes.
Model token truncation follows the loaded encoder; package authors must chunk
long documents. The bridge preserves input text and does not persist requests
or results.

`plugin_embedding` clones the current `AppState.embedding_model` under its short
lock and runs inference in `spawn_blocking`. It never initializes a second model,
downloads weights, repairs resources, calls a provider, or widens permissions.
The bundled model's identity lives in Runtime's embedding module and is reused
by the application's resource manager: `all-MiniLM-L6-v2-q`, version `1`, 384
dimensions. Persist that identity with package indexes and rebuild on changes.

Each Runtime's PluginBridge has one inference slot. Admission is non-blocking:
busy requests return an error for bounded package retries. The owned permit stays
in the blocking worker even if the HTTP caller disappears. Missing/unloaded models
return a setup-required error; failures cannot change model state or package data.
Validate result count, dimension and finite values before returning JSON.

This is an additive optional capability under plugin protocol 1. Older Runtimes
reject the status operation; packages must probe and handle that absence before
using it. A successful status with `ready: false` means support exists but setup
is incomplete. Keep the portable schema, package SemVer, desktop SDK protocol and
plugin protocol independent; do not increment a protocol for this optional API.
Any later incompatible contract change must advance the plugin protocol, update
affected packages and prove the supported ranges. Protocol range admission alone
does not advertise optional capabilities.

Run `cargo test -p openagent-runtime --lib plugin_embedding` for bounds and missing-model
coverage. Run the ignored
`plugin_embedding::tests::bundled_model_inference_through_authenticated_plugin_http`
with `OPENAGENT_TEST_EMBEDDING_MODEL_DIR` pointing to verified bundled model files.
It exercises real HTTP authentication, forged identity, shared-model inference,
ordered finite 384-dimensional vectors and busy rejection. No conversation or
checkpoint is created or modified by these calls.
