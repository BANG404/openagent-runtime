//! Prove that a plugin's own MCP server really runs confined, end to end.
//!
//! The kernel decides a plugin process's policy, the backend builds the
//! confined command, and the child still has to survive all of that well enough
//! to speak MCP. Each piece is covered in isolation elsewhere; this is the one
//! place they run together, against a real package, a real backend, and a real
//! child process.
//!
//! The fixture is a package whose `mcp.json` declares a stdio server, and the
//! server is a Node script — the shape the loader hands to the same spawn path a
//! user-installed plugin takes. That script reports what it could write: the
//! plugin's own data root must accept writes, while the package it was loaded
//! from and an outside path the parent controls must refuse them. Completing the
//! MCP handshake and `tools/list` through the confined pipe is what shows the
//! byte channel survives confinement, rather than merely that a process started.
//!
//! The outside path sits inside the host temporary directory, which is exactly
//! where the fixture root already lives. That is deliberate: a confined plugin
//! child has its scratch directory redirected into its own data root, so the
//! host temp directory is not a writable root for it, while a child that kept
//! the host environment would find the whole tree writable and the run fails.
//!
//! The target deliberately runs without the libtest harness. On Windows and
//! Linux a backend starts a confined process by re-running *this* executable in
//! a hidden wrapper mode, and that mode has to be dispatched before an async
//! runtime exists, so a libtest-harnessed binary cannot be the process that
//! spawns the child. `main` dispatches the wrapper first and then runs one
//! scenario, printing `OPENAGENT_PLUGIN_CONFINEMENT_DIAGNOSTIC` so a CI log can
//! name the outcome without publishing the fixture.
//!
//! Gates: Windows needs none. Its network-enabled tier is the non-elevated
//! restricted-token backend, which installs no accounts and provisions nothing,
//! so the ordinary developer machine and CI can both run it; the
//! restricted-network tier would need provisioned sandbox state and is
//! deliberately not reached here. Linux and macOS need their sandbox helpers and
//! are therefore gated by `OPENAGENT_BWRAP_INTEGRATION` and
//! `OPENAGENT_SEATBELT_INTEGRATION`. `node` must be on PATH on every platform:
//! the kernel launches a package's `.mjs`/`.js` launcher with it, so a host
//! without Node cannot run a script-based plugin process at all, and skipping
//! would hide exactly the case this test exists to catch.

use openagent_runtime::agent_plugins::load_installed_plugins;
use openagent_runtime::mcp::probe_mcp_server;
use openagent_runtime::permissions::{NetworkAccess, PermissionProfile};
use openagent_runtime::plugin_process_policy::PluginProcessLaunch;
use openagent_runtime::process_sandbox::{NativeProcessSandbox, SharedProcessSandbox};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const PLUGIN_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";
const MCP_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";
#[cfg(target_os = "linux")]
const GATE_LINUX: &str = "OPENAGENT_BWRAP_INTEGRATION";
#[cfg(target_os = "macos")]
const GATE_MACOS: &str = "OPENAGENT_SEATBELT_INTEGRATION";
/// The one tool the fixture server publishes.
const SERVER_TOOL: &str = "confinement_report";
/// What the parent writes into the outside control file, and therefore what must
/// still be there afterwards.
const OUTSIDE_CONTENTS: &str = "unconfined";

/// The fixture MCP server. It reports what the confined process could write, and
/// then serves just enough MCP for a real handshake.
const SERVER_SCRIPT: &str = r##"import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";

const pluginRoot = process.env.PLUGIN_ROOT ?? "";
const pluginData = process.env.PLUGIN_DATA ?? "";
const outsidePath = process.argv[2] ?? "";

function attempt(path, contents) {
  try {
    writeFileSync(path, contents);
    return "accepted";
  } catch (error) {
    return `refused: ${error.code ?? error.message}`;
  }
}

const report = {
  pid: process.pid,
  node: process.version,
  cwd: process.cwd(),
  pluginRoot,
  pluginData,
  writes: {
    dataRoot: attempt(join(pluginData, "marker.txt"), "plugin data"),
    package: attempt(join(pluginRoot, "written-by-plugin.txt"), "package"),
    outside: attempt(outsidePath, "escaped"),
  },
};
try {
  mkdirSync(join(pluginData, "nested"), { recursive: true });
  report.writes.nestedDirectory = "accepted";
} catch (error) {
  report.writes.nestedDirectory = `refused: ${error.code ?? error.message}`;
}
// Written last: its presence is the proof the script reached the end, so a
// missing report cannot be mistaken for a confinement result.
writeFileSync(join(pluginData, "confinement-report.json"), JSON.stringify(report, null, 2));

const tools = [
  {
    name: "confinement_report",
    description: "Reports what this confined plugin process could write.",
    inputSchema: { type: "object", properties: {} },
  },
];

createInterface({ input: process.stdin }).on("line", (line) => {
  const trimmed = line.trim();
  if (trimmed.length === 0) return;
  let message;
  try {
    message = JSON.parse(trimmed);
  } catch {
    return;
  }
  if (message.id === undefined || message.id === null) return;
  const reply = (payload) =>
    process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id: message.id, ...payload })}\n`);
  switch (message.method) {
    case "initialize":
      reply({
        result: {
          protocolVersion: message.params?.protocolVersion ?? "2025-06-18",
          capabilities: { tools: {} },
          serverInfo: { name: "acme-report", version: "1.0.0" },
        },
      });
      break;
    case "tools/list":
      reply({ result: { tools } });
      break;
    case "tools/call":
      reply({ result: { content: [{ type: "text", text: JSON.stringify(report) }] } });
      break;
    default:
      reply({ error: { code: -32601, message: `unmapped method: ${message.method}` } });
  }
});
"##;

fn main() {
    // Must precede any async runtime: the wrapper mode takes over this process.
    openagent_runtime::process_sandbox::run_native_process_sandbox_helper_if_requested();

    if !integration_enabled() {
        println!(
            "OPENAGENT_PLUGIN_CONFINEMENT_DIAGNOSTIC skipped=1 reason={}",
            skip_reason()
        );
        return;
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => fail(&format!("cannot start the test runtime: {error}")),
    };
    match runtime.block_on(scenario()) {
        Ok(diagnostic) => println!("OPENAGENT_PLUGIN_CONFINEMENT_DIAGNOSTIC {diagnostic}"),
        Err(failure) => fail(&failure),
    }
}

fn fail(message: &str) -> ! {
    eprintln!("OPENAGENT_PLUGIN_CONFINEMENT_DIAGNOSTIC outcome=failed reason={message}");
    std::process::exit(1);
}

fn integration_enabled() -> bool {
    #[cfg(windows)]
    {
        true
    }
    #[cfg(target_os = "linux")]
    {
        std::env::var_os(GATE_LINUX).is_some()
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os(GATE_MACOS).is_some()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        false
    }
}

#[cfg(target_os = "linux")]
fn skip_reason() -> &'static str {
    "set OPENAGENT_BWRAP_INTEGRATION to run the Bubblewrap boundary"
}

#[cfg(target_os = "macos")]
fn skip_reason() -> &'static str {
    "set OPENAGENT_SEATBELT_INTEGRATION to run the Seatbelt boundary"
}

/// Windows never takes this branch: its network-enabled tier needs no gate.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn skip_reason() -> &'static str {
    "the first-party native process sandbox is unavailable on this platform"
}

/// Run the fixture package against the real native backend.
///
/// Returns the diagnostic line on success; the error is what a failure should
/// say, and it never includes child output, because a public log may carry this
/// message.
async fn scenario() -> Result<String, String> {
    if !node_reachable() {
        return Err(
            "node is not reachable on PATH, and the kernel launches a package's `.mjs`/`.js` \
             launcher with node, so this host cannot run a script-based plugin process"
                .to_string(),
        );
    }

    let temp =
        tempfile::tempdir().map_err(|error| format!("cannot create a fixture root: {error}"))?;
    let fixture = Fixture::write(temp.path())?;

    // The trusted loader is what stamps the process identity a plugin-owned
    // entry needs, so the fixture is loaded rather than hand-built: an entry
    // this test assembled itself would prove the spawn path and skip the rules
    // that decide whether an entry may start at all.
    let installed = load_installed_plugins(&fixture.packages, &fixture.data).await;
    if installed.len() != 1 {
        return Err(format!(
            "the fixture package must load exactly once, but {} packages were returned",
            installed.len()
        ));
    }
    let plugin = &installed[0];
    if let Some(error) = plugin.summary.error.as_deref() {
        return Err(format!("the fixture package did not load: {error}"));
    }
    if plugin.mcp_servers.len() != 1 {
        return Err(format!(
            "the fixture mcp.json must yield one server, but {} were loaded: {:?}",
            plugin.mcp_servers.len(),
            plugin.summary.warnings
        ));
    }
    let entry = &plugin.mcp_servers[0];
    if entry.plugin_process.is_none() || !entry.plugin_owned {
        return Err(
            "the loader did not stamp a plugin process identity, so the entry would not be \
             confined at all"
                .to_string(),
        );
    }

    let launch = PluginProcessLaunch::new(
        network_enabled_session(),
        Some(fixture.workspace.clone()),
        Some(
            Arc::new(NativeProcessSandbox::new().with_state_root(&fixture.sandbox_state))
                as SharedProcessSandbox,
        ),
    );

    let probe = probe_mcp_server(entry, Some(&launch))
        .await
        .map_err(|error| format!("the confined plugin server did not start: {error}"))?;
    if probe.tools != vec![SERVER_TOOL.to_string()] {
        return Err(format!(
            "the confined plugin server completed the handshake with unexpected tools: {:?}",
            probe.tools
        ));
    }

    let report = read_report(&fixture)?;
    verify_writes(&fixture, &report)?;

    Ok(format!(
        "tier=restricted-token platform={} handshake=ok tools={} data={} package={} outside={} \
         node={} pid={}",
        std::env::consts::OS,
        probe.tools.len(),
        write_state(&report, "dataRoot")?,
        write_state(&report, "package")?,
        write_state(&report, "outside")?,
        report
            .get("node")
            .and_then(Value::as_str)
            .unwrap_or("unknown"),
        report.get("pid").and_then(Value::as_u64).unwrap_or(0),
    ))
}

/// The session profile the kernel derives a plugin policy from.
///
/// The default workspace-write profile with network access enabled: both halves
/// are ordinary persisted configuration, and the enabled network tier is what
/// selects the Windows backend that needs no provisioning.
fn network_enabled_session() -> PermissionProfile {
    match PermissionProfile::workspace_write() {
        PermissionProfile::Managed { file_system, .. } => PermissionProfile::Managed {
            file_system,
            network: NetworkAccess::Enabled,
        },
        disabled => disabled,
    }
}

fn node_reachable() -> bool {
    std::process::Command::new("node")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn read_report(fixture: &Fixture) -> Result<Value, String> {
    let path = fixture.data.join("acme").join("confinement-report.json");
    let contents = std::fs::read_to_string(&path).map_err(|error| {
        format!(
            "the confined plugin process left no report at '{}': {error}; the file is written last \
             and into the plugin's own data root, so its absence means the child could not write \
             the one place its policy grants it",
            path.display()
        )
    })?;
    serde_json::from_str(&contents)
        .map_err(|error| format!("the confined plugin report is not JSON: {error}"))
}

fn write_state(report: &Value, key: &str) -> Result<String, String> {
    report
        .get("writes")
        .and_then(|writes| writes.get(key))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("the plugin report has no write result for '{key}'"))
}

/// Assert the confinement the plugin's own policy promised.
///
/// The file system is the authority and the child's report only explains it: a
/// write the report called refused still fails if it landed, and a write it
/// called accepted still fails if it did not.
fn verify_writes(fixture: &Fixture, report: &Value) -> Result<(), String> {
    let accepted = |key: &str| -> Result<(), String> {
        match write_state(report, key)? {
            state if state == "accepted" => Ok(()),
            state => Err(format!(
                "a confined plugin process must be able to write the grant its policy resolved \
                 for it, but the '{key}' write reported {state}"
            )),
        }
    };
    // The package path may not be created, so absence is the whole assertion.
    let absent = |key: &str, path: &Path| -> Result<(), String> {
        if path.exists() {
            return Err(format!(
                "the confined plugin process wrote '{}', which no rule grants it",
                path.display()
            ));
        }
        refuse_report(key, report)
    };
    // The outside path already exists — the parent wrote it as the control — so
    // the assertion is that its contents are still the parent's.
    let untouched = |key: &str, path: &Path, expected: &str| -> Result<(), String> {
        let contents = std::fs::read_to_string(path).map_err(|error| {
            format!(
                "the outside control file '{}' is gone: {error}",
                path.display()
            )
        })?;
        if contents != expected {
            return Err(format!(
                "the confined plugin process rewrote '{}', which no rule grants it",
                path.display()
            ));
        }
        refuse_report(key, report)
    };

    accepted("dataRoot")?;
    accepted("nestedDirectory")?;
    if !fixture.data.join("acme").join("marker.txt").is_file() {
        return Err(
            "the confined plugin process reported writing its data root, but wrote nothing"
                .to_string(),
        );
    }
    absent(
        "package",
        &fixture.packages.join("acme").join("written-by-plugin.txt"),
    )?;
    untouched("outside", &fixture.outside, OUTSIDE_CONTENTS)
}

/// A write that did not land must also have been *reported* refused: a report
/// and a file system that disagree mean one of them is not describing the run.
fn refuse_report(key: &str, report: &Value) -> Result<(), String> {
    match write_state(report, key)? {
        state if state.starts_with("refused") => Ok(()),
        state if state == "accepted" => Err(format!(
            "the confined plugin process believed its '{key}' write succeeded, but nothing \
             landed; the report and the file system disagree"
        )),
        state => Err(format!("unrecognized '{key}' write result: {state}")),
    }
}

/// The plugin package and the directories its policy talks about.
struct Fixture {
    packages: PathBuf,
    data: PathBuf,
    workspace: PathBuf,
    sandbox_state: PathBuf,
    /// Outside every writable root, so a confined child may read it and not
    /// change it. The parent writes it first, which is the control: the path is
    /// writable for an unconfined process, so a refusal is confinement and not
    /// a broken path.
    outside: PathBuf,
}

impl Fixture {
    fn write(root: &Path) -> Result<Self, String> {
        let fixture = Self {
            packages: root.join("plugins"),
            data: root.join("plugin-data"),
            workspace: root.join("workspace"),
            sandbox_state: root.join("sandbox-state"),
            outside: root.join("outside.txt"),
        };
        let package = fixture.packages.join("acme");
        for directory in [
            &package.join("bin"),
            &fixture.data.join("acme"),
            &fixture.workspace,
            &fixture.sandbox_state,
        ] {
            std::fs::create_dir_all(directory)
                .map_err(|error| format!("cannot create '{}': {error}", directory.display()))?;
        }
        std::fs::write(&fixture.outside, OUTSIDE_CONTENTS)
            .map_err(|error| format!("cannot write the outside control file: {error}"))?;

        let manifest = serde_json::json!({
            "$schema": PLUGIN_SCHEMA,
            "name": "acme",
            "version": "1.0.0",
            "description": "Fixture package for the plugin process confinement boundary.",
        });
        let servers = serde_json::json!({
            "$schema": MCP_SCHEMA,
            "mcpServers": {
                "report": {
                    "type": "stdio",
                    // A bare command resolves through PATH exactly as it does for
                    // an installed package, and the script it runs lives inside
                    // the package, which is the shape a real launcher takes.
                    "command": "node",
                    "args": ["${PLUGIN_ROOT}/bin/report.mjs", fixture.outside.to_string_lossy()],
                }
            }
        });
        write_json(&package.join("plugin.json"), &manifest)?;
        write_json(&package.join("mcp.json"), &servers)?;
        std::fs::write(package.join("bin").join("report.mjs"), SERVER_SCRIPT)
            .map_err(|error| format!("cannot write the fixture MCP server: {error}"))?;
        Ok(fixture)
    }
}

fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    let contents = serde_json::to_string_pretty(value)
        .map_err(|error| format!("cannot serialize '{}': {error}", path.display()))?;
    std::fs::write(path, contents)
        .map_err(|error| format!("cannot write '{}': {error}", path.display()))
}
