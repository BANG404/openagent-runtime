use super::*;

// A real stdio peer: no mocks of Rig's tool retirement or rmcp shutdown.
fn fixture(root: &std::path::Path, id: &str) -> McpServerConfig {
    let script = root.join("server.mjs");
    std::fs::write(&script, r#"
import readline from 'node:readline';
import fs from 'node:fs';
const effect = process.argv[2];
readline.createInterface({input: process.stdin}).on('line', line => {
  const request = JSON.parse(line);
  if (request.id === undefined) return;
  const send = result => process.stdout.write(JSON.stringify({jsonrpc:'2.0', id:request.id, result})+'\n');
  switch (request.method) {
    case 'initialize': send({protocolVersion:request.params.protocolVersion, capabilities:{tools:{}}, serverInfo:{name:'lifecycle-fixture',version:'1'}}); break;
    case 'tools/list': send({tools:[{name:'act',description:'A counted state change',inputSchema:{type:'object',properties:{crash:{type:'boolean'}}}}]}); break;
    case 'tools/call':
      fs.appendFileSync(effect, 'effect\n');
      if (request.params.arguments?.crash) process.exit(0);
      send({content:[{type:'text',text:String(process.pid)}]}); break;
    case 'ping': send({}); break;
    default: send({});
  }
});
"#).unwrap();
    serde_json::from_value(serde_json::json!({
        "id": id, "name": id, "transport": "stdio", "enabled": true,
        "command": "node", "args": [script, root.join(format!("{id}.effects"))],
        "tool_mode": "direct"
    }))
    .unwrap()
}

async fn connected(config: &McpServerConfig) -> McpConnectionHandle {
    let connection = connect_mcp_servers(std::slice::from_ref(config), None)
        .pop()
        .unwrap();
    connection.lease.ready().await.unwrap();
    connection
}

async fn act(server: &ToolServerHandle, arguments: &str) -> String {
    let result = server
        .toolset()
        .execute("act", arguments, &mut tool_context(server))
        .await;
    assert!(result.is_success(), "{result:?}");
    result.output().render()
}

#[tokio::test]
async fn replacement_preserves_old_turn_and_reaps_after_last_binding() {
    let temp = tempfile::tempdir().unwrap();
    let config = fixture(temp.path(), "first");
    let old = connected(&config).await;
    let old_id = old.connection_id().to_string();
    let old_turn = compose_tool_server(ToolServer::new().run(), std::slice::from_ref(&old)).await;
    let old_pid = act(&old_turn, "{}").await;
    let mut closed = old.lease.observe();
    let mut retired = Vec::new();
    let next = reconcile_connections(
        vec![old],
        std::slice::from_ref(&config),
        None,
        true,
        &[],
        &mut retired,
    )
    .await;
    assert_ne!(next[0].connection_id(), old_id);
    assert_eq!(retired.len(), 1);
    assert!(retired[0].alive());
    assert_eq!(act(&old_turn, "{}").await, old_pid);
    let next_turn = compose_tool_server(ToolServer::new().run(), &next).await;
    assert_ne!(act(&next_turn, "{}").await, old_pid);
    drop(old_turn);
    tokio::time::timeout(Duration::from_secs(5), async {
        while *closed.borrow_and_update() != Readiness::Closed {
            closed.changed().await.unwrap();
        }
    })
    .await
    .expect("retired stdio peer must terminate after the old turn drops");
    assert!(
        !retired[0].alive(),
        "loader must not retain its own registry"
    );
    drop(next_turn);
    next.into_iter().next().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn unchanged_transport_reuses_connection_despite_catalog_and_mode_changes() {
    let temp = tempfile::tempdir().unwrap();
    let config = fixture(temp.path(), "first");
    let connection = connected(&config).await;
    let id = connection.connection_id().to_string();
    let mut edited = config.clone();
    edited.name = "Translated presentation".into();
    edited.tool_mode = Some(McpToolMode::Relay);
    edited.catalog =
        Some(serde_json::from_value(serde_json::json!({"summary":"updated metadata"})).unwrap());
    let mut retired = Vec::new();
    let next =
        reconcile_connections(vec![connection], &[edited], None, false, &[], &mut retired).await;
    assert_eq!(next[0].connection_id(), id);
    assert!(retired.is_empty());
    let server = compose_tool_server(ToolServer::new().run(), &next).await;
    assert!(!server
        .tool_defs(None)
        .await
        .unwrap()
        .iter()
        .any(|tool| tool.name == "act"));
    let load = server
        .toolset()
        .execute(
            "load_tool",
            r#"{"server_id":"first"}"#,
            &mut tool_context(&server),
        )
        .await;
    assert!(load.is_success(), "{load:?}");
    act(&server, "{}").await;
    drop(server);
    next.into_iter().next().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn revocation_reaches_retired_bindings_and_preserves_unrelated_server() {
    let temp = tempfile::tempdir().unwrap();
    let first = fixture(temp.path(), "first");
    let second = fixture(temp.path(), "second");
    let old = connected(&first).await;
    let unrelated = connected(&second).await;
    let unrelated_id = unrelated.connection_id().to_string();
    let old_turn = compose_tool_server(ToolServer::new().run(), std::slice::from_ref(&old)).await;
    let mut retired = Vec::new();
    let mut published = reconcile_connections(
        vec![old],
        std::slice::from_ref(&first),
        None,
        true,
        &[],
        &mut retired,
    )
    .await;
    published.push(unrelated);
    // Force only the revoked connector, even when persisted config is identical.
    let next = reconcile_connections(
        published,
        &[first, second],
        None,
        false,
        &["first".into()],
        &mut retired,
    )
    .await;
    assert_eq!(
        next.iter()
            .find(|connection| connection.server_id() == "second")
            .unwrap()
            .connection_id(),
        unrelated_id
    );
    let refused = old_turn
        .toolset()
        .execute("act", "{}", &mut tool_context(&old_turn))
        .await;
    assert!(refused.error().is_some());
    assert!(refused.error().unwrap().to_string().contains("revoked"));
    for connection in next {
        connection.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn disabling_server_revokes_already_composed_tools() {
    let temp = tempfile::tempdir().unwrap();
    let config = fixture(temp.path(), "first");
    let old = connected(&config).await;
    let old_turn = compose_tool_server(ToolServer::new().run(), std::slice::from_ref(&old)).await;
    let mut disabled = config;
    disabled.enabled = false;
    let next =
        reconcile_connections(vec![old], &[disabled], None, false, &[], &mut Vec::new()).await;
    assert!(next.is_empty());
    assert!(old_turn
        .toolset()
        .execute("act", "{}", &mut tool_context(&old_turn))
        .await
        .error()
        .is_some());
    assert!(!temp.path().join("first.effects").exists());
}

#[tokio::test]
async fn failed_replacement_preserves_healthy_published_generation() {
    let temp = tempfile::tempdir().unwrap();
    let mut config = fixture(temp.path(), "first");
    let old = connected(&config).await;
    let old_id = old.connection_id().to_string();
    config.command = temp
        .path()
        .join("missing-executable")
        .to_string_lossy()
        .into_owned();
    let next = reconcile_connections(vec![old], &[config], None, false, &[], &mut Vec::new()).await;
    assert_eq!(next[0].connection_id(), old_id);
    let turn = compose_tool_server(ToolServer::new().run(), &next).await;
    act(&turn, "{}").await;
    drop(turn);
    next.into_iter().next().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn changed_credentials_and_disabled_tools_revoke_old_proxies() {
    let temp = tempfile::tempdir().unwrap();
    for disable_tool in [false, true] {
        let mut config = fixture(temp.path(), "first");
        let old = connected(&config).await;
        let old_turn =
            compose_tool_server(ToolServer::new().run(), std::slice::from_ref(&old)).await;
        if disable_tool {
            config.disabled_tools.push("act".into());
        } else {
            config.bearer_token = "fixture-credential".into();
        }
        let next =
            reconcile_connections(vec![old], &[config], None, false, &[], &mut Vec::new()).await;
        assert!(old_turn
            .toolset()
            .execute("act", "{}", &mut tool_context(&old_turn))
            .await
            .error()
            .is_some());
        let next_turn = compose_tool_server(ToolServer::new().run(), &next).await;
        if disable_tool {
            assert!(!next_turn
                .tool_defs(None)
                .await
                .unwrap()
                .iter()
                .any(|tool| tool.name == "act"));
        }
        drop(next_turn);
        next.into_iter().next().unwrap().shutdown().await.unwrap();
    }
    assert!(!temp.path().join("first.effects").exists());
}

#[tokio::test]
async fn reconnect_coalesces_next_calls_without_replaying_failed_effect() {
    let temp = tempfile::tempdir().unwrap();
    let config = fixture(temp.path(), "first");
    let old = connected(&config).await;
    let old_id = old.connection_id().to_string();
    let old_turn = compose_tool_server(ToolServer::new().run(), std::slice::from_ref(&old)).await;
    let registry = Mutex::new(vec![old]);
    let failed = old_turn
        .toolset()
        .execute("act", r#"{"crash":true}"#, &mut tool_context(&old_turn))
        .await;
    assert!(failed.error().is_some());
    assert_eq!(
        std::fs::read_to_string(temp.path().join("first.effects")).unwrap(),
        "effect\n"
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        while !registry.lock().await[0].lease.closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let snapshots = futures::future::join_all((0..8).map(|_| connection_snapshot(&registry))).await;
    let replacement_id = snapshots[0][0].connection_id().to_string();
    assert_ne!(replacement_id, old_id);
    assert!(snapshots
        .iter()
        .all(|snapshot| snapshot[0].connection_id() == replacement_id));
    let next_turn = compose_tool_server(ToolServer::new().run(), &snapshots[0]).await;
    act(&next_turn, "{}").await;
    assert_eq!(
        std::fs::read_to_string(temp.path().join("first.effects")).unwrap(),
        "effect\neffect\n"
    );
    registry
        .lock()
        .await
        .pop()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}
