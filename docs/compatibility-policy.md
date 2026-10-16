# Product compatibility admission

The public App crate owns signed compatibility-policy parsing, delivery, cache
and decisions. `openagent-server/src/bootstrap.rs` supplies the Runtime's actual
package version, SDK protocol and engine-owned read-only conversation schema;
public configuration supplies its persisted version. The server does not infer
formats from application versions. Missing data has version zero and invalid
data stays unknown. The native shell injects its own actual package version.

`--desktop-bootstrap inspect` evaluates the policy before preparing persisted
launch inputs. `OPENAGENT_POLICY_OPERATION=online_activation` distinguishes a
candidate replacement, with `OPENAGENT_POLICY_PREVIOUS_RUNTIME` naming its source
version. Absent operation means startup; unknown operations fail explicitly.
The public host overwrites inherited operation/source values for each command.
`apply-transition` evaluates admission before any backup/reset. Ordinary server
startup separately checks startup policy before configuration normalization,
plugin synchronization or opening the writable conversation store.

The existing bootstrap schema remains version 1 and adds a
`compatibility_policy` decision containing revision, matching IDs and reasons.
Blocked policy returns an error without launching or changing user data.
`require_restart` produces the existing restart status only for online
activation; cold startup satisfies it. Local configuration, database and protocol
checks still apply, including supported migration backups and transition consent.
Never implement a policy-owned SQL/script executor or change `RuntimeBuilder` to
discover product policy or inspect process environment.

Only explicit debug bootstrap fixtures may set `OPENAGENT_POLICY_TEST_URL` and
`OPENAGENT_POLICY_TEST_KEY`, guarded by `OPENAGENT_BOOTSTRAP_TEST=1`. Production
always uses the public App production URL and trust root. The test key variable
names a public-key file, never private signing material. Bootstrap integration
tests provide signed documents over loopback HTTP, assert the decision revision
and source-to-target matching, and compare original data bytes after rejection.
No fixture uses installed release or developer application data.
