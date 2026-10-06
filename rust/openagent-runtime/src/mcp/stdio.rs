//! stdio responsibilities for MCP connections and tool composition.

use super::*;

/// Whether this entry belongs to a plugin capability surface.
pub(super) fn is_plugin_owned_server(cfg: &McpServerConfig) -> bool {
    cfg.plugin_owned || cfg.id.starts_with("plugin:")
}

/// Decide how a plugin-owned stdio server may start.
///
/// The identity is stamped only by the trusted package loader, so a plugin-owned
/// entry without one did not come from a package walk and there is no policy to
/// enforce; refusing it is what keeps "no plugin process starts unconfined by
/// omission" true rather than aspirational. User-authored entries and recorded
/// exemptions still spawn exactly as before.
pub(super) fn resolve_stdio_confinement<'a>(
    cfg: &'a McpServerConfig,
    launch: Option<&PluginProcessLaunch>,
) -> Result<Option<StdioConfinement<'a>>, String> {
    if let Some(reason) = reserved_plugin_process_exemption(&cfg.id) {
        tracing::info!(
            "[MCP] '{}' launches outside the process sandbox: {}",
            cfg.id,
            reason
        );
        return Ok(None);
    }

    let Some(identity) = cfg.plugin_process.as_ref() else {
        if is_plugin_owned_server(cfg) {
            return Err(format!(
                "plugin-owned MCP server '{}' carries no kernel process identity, \
                 so its confinement policy cannot be resolved",
                cfg.id
            ));
        }
        return Ok(None);
    };

    let Some(launch) = launch else {
        return Err(format!(
            "MCP server '{}' from plugin '{}' cannot start: this runtime exposes no process sandbox",
            cfg.id,
            identity.plugin_id()
        ));
    };

    match launch.resolve(identity) {
        PluginProcessPolicy::Unmanaged { reason, .. } => {
            tracing::warn!(
                "[MCP] '{}' from plugin '{}' launches outside the process sandbox: {}",
                cfg.id,
                identity.plugin_id(),
                reason
            );
            Ok(None)
        }
        PluginProcessPolicy::Managed(policy) => {
            let Some(sandbox) = launch.sandbox() else {
                return Err(format!(
                    "plugin '{}' MCP server '{}' cannot be confined: this runtime exposes no process sandbox",
                    identity.plugin_id(),
                    cfg.id
                ));
            };
            Ok(Some(StdioConfinement {
                identity,
                policy,
                sandbox: sandbox.clone(),
            }))
        }
    }
}

pub(super) async fn build_stdio_transport(
    cfg: &McpServerConfig,
    launch: Option<&PluginProcessLaunch>,
    cleanup: &StdioCleanup,
) -> Result<ReapedStdioTransport, String> {
    if cfg.command.trim().is_empty() {
        return Err("command is empty".to_string());
    }

    let confinement = resolve_stdio_confinement(cfg, launch)?;

    // Resolve the executable via PATH so Windows .cmd shims work correctly.
    let mut cmd = rmcp::transport::which_command(&cfg.command)
        .map_err(|e| format!("command '{}' not found: {e}", cfg.command))?;

    cmd.args(&cfg.args);
    for (k, v) in &cfg.env {
        cmd.env(k, v);
    }
    let cwd = resolve_stdio_cwd(cfg, confinement.as_ref());
    if let Some(cwd) = &cwd {
        cmd.current_dir(cwd);
    }

    if let Some(confinement) = &confinement {
        let policy = &confinement.policy;
        let confinement_cwd = cwd
            .clone()
            .unwrap_or_else(|| policy.policy_root().to_path_buf());
        cmd = policy
            .confine_command(cmd, confinement_cwd, &confinement.sandbox)
            .await
            .map_err(|error| {
                format!(
                    "plugin '{}' MCP server '{}' could not be confined: {error}",
                    policy.plugin_id(),
                    cfg.id
                )
            })?;
    }

    // The backends replace the command, so this must follow the preparation.
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let inner = TokioChildProcess::new(cmd)
        .map_err(|e| format!("Failed to spawn '{}': {e}", cfg.command))?;
    cleanup.0.send_replace(None);
    Ok(ReapedStdioTransport {
        inner: Some(inner),
        cleanup: cleanup.clone(),
    })
}

/// Working directory for a stdio server.
///
/// Portable manifests declare `cwd` relative to the package, so the package
/// root is the consistent default for a confined entry: confining a process
/// that would otherwise inherit the application's working directory, which no
/// permission entry needs to cover, would make the launch depend on where the
/// app happened to start. User-authored entries keep inheriting it.
pub(super) fn resolve_stdio_cwd(
    cfg: &McpServerConfig,
    confinement: Option<&StdioConfinement<'_>>,
) -> Option<PathBuf> {
    if !cfg.cwd.trim().is_empty() {
        return Some(Path::new(&cfg.cwd).to_path_buf());
    }
    confinement.map(|confinement| confinement.identity.package_root().to_path_buf())
}

impl Default for StdioCleanup {
    fn default() -> Self {
        Self(tokio::sync::watch::channel(Some(Ok(()))).0)
    }
}

impl StdioCleanup {
    pub(super) async fn wait(&self) -> Result<(), String> {
        let mut result = self.0.subscribe();
        loop {
            if let Some(result) = result.borrow_and_update().clone() {
                return result;
            }
            result.changed().await.map_err(|error| error.to_string())?;
        }
    }
}

impl ReapedStdioTransport {
    fn start_cleanup(&mut self) {
        let Some(transport) = self.inner.take() else {
            return;
        };
        // Taking the child drops its pipes immediately, signalling stdin EOF.
        // The independent task survives cancellation of rmcp's close future.
        let child = transport.into_inner();
        let cleanup = self.cleanup.clone();
        tokio::spawn(async move {
            let result = if let Some(mut child) = child {
                match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
                    Ok(result) => result.map(|_| ()),
                    Err(_) => Box::into_pin(child.kill()).await,
                }
                .map_err(|error| format!("failed to reap MCP process: {error}"))
            } else {
                Ok(())
            };
            cleanup.0.send_replace(Some(result));
        });
    }
}

impl Drop for ReapedStdioTransport {
    fn drop(&mut self) {
        self.start_cleanup();
    }
}

impl Transport<RoleClient> for ReapedStdioTransport {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: rmcp::service::TxJsonRpcMessage<RoleClient>,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.as_mut().expect("open MCP transport").send(item)
    }

    async fn receive(&mut self) -> Option<rmcp::service::RxJsonRpcMessage<RoleClient>> {
        self.inner.as_mut()?.receive().await
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.start_cleanup();
        self.cleanup.wait().await.map_err(std::io::Error::other)
    }
}
