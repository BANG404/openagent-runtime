//! One durable inbox and receipt ledger; clients never own dispatch state.
use super::*;
use openagent_protocol::{
    AgentInputRequest, InputDelivery, InputQueueAction, InputQueueSnapshot, QueuedInput,
    QueuedInputStatus, UserMessageContext,
};

pub(super) fn create_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS conversation_input_queues (
            conv_id TEXT PRIMARY KEY REFERENCES conversations(id) ON DELETE CASCADE,
            revision INTEGER NOT NULL DEFAULT 0,
            paused INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS conversation_inputs (
            id TEXT PRIMARY KEY,
            conv_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            payload_version INTEGER NOT NULL DEFAULT 1,
            payload_json TEXT NOT NULL,
            source_digest TEXT,
            delivery TEXT NOT NULL CHECK(delivery IN ('next_turn','steer')),
            status TEXT NOT NULL CHECK(status IN ('queued','starting','running','completed','failed','cancelled')),
            run_id TEXT,
            error TEXT,
            queue_order INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_conversation_inputs_order ON conversation_inputs(conv_id, queue_order);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_conversation_inputs_assistant ON conversation_inputs(json_extract(payload_json, '$.assistantMessageId'));
        CREATE UNIQUE INDEX IF NOT EXISTS idx_conversation_inputs_active ON conversation_inputs(conv_id)
            WHERE delivery = 'next_turn' AND status IN ('starting','running');",
    )?;
    super::schema::require_columns(
        conn,
        "conversation_input_queues",
        &["conv_id", "revision", "paused"],
    )?;
    super::schema::require_columns(
        conn,
        "conversation_inputs",
        &[
            "id",
            "conv_id",
            "payload_version",
            "payload_json",
            "source_digest",
            "delivery",
            "status",
            "run_id",
            "error",
            "queue_order",
            "created_at",
            "updated_at",
        ],
    )?;
    Ok(())
}

fn open_queue(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(SQLITE_MIGRATION_LOCK_TIMEOUT)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(conn)
}

fn bump(conn: &Connection, conv_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE conversation_input_queues SET revision = revision + 1 WHERE conv_id = ?1",
        [conv_id],
    )?;
    Ok(())
}

fn read_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<QueuedInput> {
    let version: i64 = row.get(0)?;
    let payload: String = row.get(2)?;
    let delivery: String = row.get(3)?;
    let status: String = row.get(4)?;
    let decode = || -> Result<QueuedInput> {
        anyhow::ensure!(
            version == 1,
            "Unsupported queued input payload version {version}"
        );
        Ok(QueuedInput {
            id: row.get(1)?,
            input: serde_json::from_str(&payload)?,
            delivery: serde_json::from_value(serde_json::Value::String(delivery))?,
            status: serde_json::from_value(serde_json::Value::String(status))?,
            run_id: row.get(5)?,
            error: row.get(6)?,
        })
    };
    decode().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, error.into())
    })
}

const SELECT_ITEMS: &str =
    "SELECT payload_version, id, payload_json, delivery, status, run_id, error
    FROM conversation_inputs WHERE conv_id = ?1";

fn snapshot(conn: &Connection, conv_id: &str) -> Result<InputQueueSnapshot> {
    let (revision, paused) = conn
        .query_row(
            "SELECT revision, paused FROM conversation_input_queues WHERE conv_id = ?1",
            [conv_id],
            |row| Ok((row.get::<_, u64>(0)?, row.get::<_, bool>(1)?)),
        )
        .optional()?
        .unwrap_or((0, false));
    let items = conn
        .prepare(&format!(
        "{SELECT_ITEMS} AND status IN ('queued','starting','running','failed') ORDER BY queue_order"
    ))?
        .query_map([conv_id], read_item)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(InputQueueSnapshot {
        conv_id: conv_id.into(),
        revision,
        paused,
        active_run_id: None,
        items,
    })
}

fn require_revision(conn: &Connection, conv_id: &str, expected: u64) -> Result<()> {
    anyhow::ensure!(
        snapshot(conn, conv_id)?.revision == expected,
        "queue_revision_conflict"
    );
    Ok(())
}

fn validate_input(conv_id: &str, input: &AgentInputRequest) -> Result<()> {
    anyhow::ensure!(
        input.conv_id == conv_id,
        "Queued input belongs to another conversation"
    );
    anyhow::ensure!(
        input
            .user_message_id
            .as_deref()
            .is_some_and(|id| !id.is_empty() && id.len() <= 128),
        "Queued input requires a stable user message ID"
    );
    anyhow::ensure!(
        input
            .assistant_message_id
            .as_deref()
            .is_some_and(|id| !id.is_empty() && id.len() <= 128),
        "Queued input requires a stable assistant message ID"
    );
    anyhow::ensure!(
        input.user_message_id != input.assistant_message_id,
        "Message identities must be distinct"
    );
    anyhow::ensure!(
        input
            .contexts
            .iter()
            .map(|context| match context {
                UserMessageContext::Quote { text, .. } => text.len(),
            })
            .sum::<usize>()
            <= 64 * 1024,
        "Quoted context exceeds limits"
    );
    anyhow::ensure!(
        !input.text.trim().is_empty()
            || !input.attachments.is_empty()
            || !input.contexts.is_empty(),
        "Queued input is empty"
    );
    anyhow::ensure!(
        input.text.len() <= 65536 && input.attachments.len() <= 8 && input.contexts.len() <= 8,
        "Queued input exceeds limits"
    );
    anyhow::ensure!(
        serde_json::to_vec(input)?.len() <= 256 * 1024,
        "Queued input exceeds limits"
    );
    Ok(())
}

impl ConversationMemory {
    pub(crate) async fn input_receipt_digest(
        &self,
        conv_id: String,
        id: String,
    ) -> Result<Option<String>> {
        let path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            Ok(open_queue(&path)?
                .query_row(
                    "SELECT source_digest FROM conversation_inputs WHERE conv_id = ?1 AND id = ?2",
                    params![conv_id, id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten())
        })
        .await?
    }
    pub async fn input_receipt(&self, conv_id: String, id: String) -> Result<Option<QueuedInput>> {
        let path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            Ok(open_queue(&path)?
                .query_row(
                    &format!("{SELECT_ITEMS} AND id = ?2"),
                    params![conv_id, id],
                    read_item,
                )
                .optional()?)
        })
        .await?
    }

    pub async fn queued_conversation_ids(&self, workspace: String) -> Result<Vec<String>> {
        let path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = open_queue(&path)?;
            let mut statement = conn.prepare("SELECT DISTINCT i.conv_id, c.workspace FROM conversation_inputs i JOIN conversations c ON c.id = i.conv_id JOIN conversation_input_queues q ON q.conv_id = i.conv_id WHERE (i.status IN ('starting','running') OR (i.status = 'queued' AND (q.paused = 0 OR i.delivery = 'steer')))")?;
            let owner = std::fs::canonicalize(workspace)?;
            let rows = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let ids = rows.into_iter().filter(|(_, workspace)| std::fs::canonicalize(workspace).is_ok_and(|path| path == owner)).map(|(id, _)| id).collect();
            Ok::<_, anyhow::Error>(ids)
        }).await?
    }

    /// Recover only while holding the conversation's cross-process dispatch lease.
    /// An accepted run is never replayed after a crash: its user sees a retryable failure.
    pub async fn recover_queued_inputs(&self, conv_id: String) -> Result<()> {
        let path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = open_queue(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed = tx.execute("UPDATE conversation_inputs SET status = 'failed', error = 'execution_interrupted', updated_at = ?2 WHERE conv_id = ?1 AND (status IN ('starting','running') OR (delivery = 'steer' AND status = 'queued'))", params![conv_id, now_secs()])?;
            if changed > 0 {
                tx.execute("UPDATE conversation_input_queues SET paused = 1 WHERE conv_id = ?1", [&conv_id])?;
                bump(&tx, &conv_id)?;
            }
            tx.commit()?;
            Ok::<_, anyhow::Error>(())
        }).await?
    }

    pub async fn input_queue(&self, conv_id: String) -> Result<InputQueueSnapshot> {
        let path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = open_queue(&path)?;
            let tx = conn.transaction()?;
            let result = snapshot(&tx, &conv_id)?;
            tx.commit()?;
            Ok(result)
        })
        .await?
    }

    pub async fn mutate_input_queue(
        &self,
        conv_id: String,
        action: InputQueueAction,
    ) -> Result<InputQueueSnapshot> {
        self.mutate_input_queue_with_digest(conv_id, action, None)
            .await
    }

    pub(crate) async fn mutate_input_queue_with_digest(
        &self,
        conv_id: String,
        action: InputQueueAction,
        source_digest: Option<String>,
    ) -> Result<InputQueueSnapshot> {
        let path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = open_queue(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("INSERT INTO conversation_input_queues(conv_id) VALUES (?1) ON CONFLICT DO NOTHING", [&conv_id])?;
            match action {
                InputQueueAction::Add { input, delivery, expected_run_id } => {
                    validate_input(&conv_id, &input)?;
                    let id = input.user_message_id.as_deref().unwrap_or_default();
                    let payload = serde_json::to_string(&input)?;
                    let delivery = match delivery { InputDelivery::NextTurn => "next_turn", InputDelivery::Steer => "steer" };
                    let existing = tx.query_row("SELECT conv_id, payload_json, delivery, run_id FROM conversation_inputs WHERE id = ?1", [id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, Option<String>>(3)?))).optional()?;
                    if let Some((owner, saved, mode, run_id)) = existing {
                        anyhow::ensure!(owner == conv_id && saved == payload && mode == delivery && (delivery != "steer" || run_id == expected_run_id), "input_id_conflict");
                    } else {
                        anyhow::ensure!(snapshot(&tx, &conv_id)?.items.len() < 128, "Input queue is full");
                        tx.execute("INSERT INTO conversation_inputs(id, conv_id, payload_json, delivery, status, run_id, queue_order, created_at, updated_at, source_digest)
                            VALUES (?1, ?2, ?3, ?4, 'queued', ?5,
                                (SELECT COALESCE(MAX(queue_order), 0) + 1 FROM conversation_inputs WHERE conv_id = ?2), ?6, ?6, ?7)",
                            params![id, conv_id, payload, delivery, expected_run_id, now_secs(), source_digest])?;
                        bump(&tx, &conv_id)?;
                    }
                }
                InputQueueAction::Update { id, input, expected_revision } => {
                    require_revision(&tx, &conv_id, expected_revision)?;
                    validate_input(&conv_id, &input)?;
                    anyhow::ensure!(input.user_message_id.as_deref() == Some(id.as_str()), "Queue identity cannot change");
                    let changed = tx.execute("UPDATE conversation_inputs SET payload_json = ?3, source_digest = NULL, updated_at = ?4 WHERE conv_id = ?1 AND id = ?2 AND status = 'queued' AND delivery = 'next_turn'", params![conv_id, id, serde_json::to_string(&input)?, now_secs()])?;
                    anyhow::ensure!(changed == 1, "queued_input_not_editable");
                    bump(&tx, &conv_id)?;
                }
                InputQueueAction::Delete { id } => {
                    let changed = tx.execute("UPDATE conversation_inputs SET status = 'cancelled', updated_at = ?3 WHERE conv_id = ?1 AND id = ?2 AND status IN ('queued','failed')", params![conv_id, id, now_secs()])?;
                    anyhow::ensure!(changed == 1, "queued_input_not_editable");
                    bump(&tx, &conv_id)?;
                }
                InputQueueAction::Clear => {
                    tx.execute("UPDATE conversation_inputs SET status = 'cancelled', updated_at = ?2 WHERE conv_id = ?1 AND status IN ('queued','failed')", params![conv_id, now_secs()])?;
                    bump(&tx, &conv_id)?;
                }
                InputQueueAction::Reorder { ids, expected_revision } => {
                    require_revision(&tx, &conv_id, expected_revision)?;
                    let current = snapshot(&tx, &conv_id)?.items.into_iter().filter(|item| item.status == QueuedInputStatus::Queued && item.delivery == InputDelivery::NextTurn).map(|item| item.id).collect::<HashSet<_>>();
                    anyhow::ensure!(ids.len() == current.len() && ids.iter().cloned().collect::<HashSet<_>>() == current, "invalid_queue_order");
                    for (position, id) in ids.iter().enumerate() {
                        tx.execute("UPDATE conversation_inputs SET queue_order = ?3 WHERE conv_id = ?1 AND id = ?2", params![conv_id, id, position as i64])?;
                    }
                    bump(&tx, &conv_id)?;
                }
                InputQueueAction::SetPaused { paused } => {
                    tx.execute("UPDATE conversation_input_queues SET paused = ?2 WHERE conv_id = ?1", params![conv_id, paused])?;
                    bump(&tx, &conv_id)?;
                }
                InputQueueAction::Retry { id } => {
                    let changed = tx.execute("UPDATE conversation_inputs SET status = 'queued', delivery = 'next_turn', error = NULL, run_id = NULL, updated_at = ?3 WHERE conv_id = ?1 AND id = ?2 AND status = 'failed'", params![conv_id, id, now_secs()])?;
                    anyhow::ensure!(changed == 1, "queued_input_not_retryable");
                    bump(&tx, &conv_id)?;
                }
            }
            let result = snapshot(&tx, &conv_id)?;
            tx.commit()?;
            Ok(result)
        }).await?
    }

    /// Cross-process claim; the receipt survives until explicit terminal acknowledgement.
    pub async fn claim_queued_input(&self, conv_id: String) -> Result<Option<QueuedInput>> {
        let path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = open_queue(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let state = snapshot(&tx, &conv_id)?;
            if state.paused || state.items.iter().any(|item| item.delivery == InputDelivery::NextTurn && matches!(item.status, QueuedInputStatus::Starting | QueuedInputStatus::Running | QueuedInputStatus::Failed)) { return Ok(None); }
            let Some(mut item) = state.items.into_iter().find(|item| item.delivery == InputDelivery::NextTurn && item.status == QueuedInputStatus::Queued) else { return Ok(None); };
            let run_id = item.input.assistant_message_id.clone().context("Missing assistant identity")?;
            tx.execute("UPDATE conversation_inputs SET status = 'starting', run_id = ?2, updated_at = ?3 WHERE id = ?1", params![item.id, run_id, now_secs()])?;
            bump(&tx, &conv_id)?;
            tx.commit()?;
            item.status = QueuedInputStatus::Starting;
            item.run_id = Some(run_id);
            Ok(Some(item))
        }).await?
    }

    pub async fn finish_queued_input(
        &self,
        conv_id: String,
        id: String,
        status: QueuedInputStatus,
        error: Option<String>,
    ) -> Result<()> {
        let path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = open_queue(&path)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let status = serde_json::to_value(status)?.as_str().context("Invalid queue status")?.to_string();
            let changed = tx.execute("UPDATE conversation_inputs SET status = ?3, error = ?4, updated_at = ?5 WHERE conv_id = ?1 AND id = ?2 AND status IN ('starting','running','queued')", params![conv_id, id, status, error, now_secs()])?;
            if changed > 0 {
                if matches!(status.as_str(), "failed" | "cancelled") {
                    tx.execute("UPDATE conversation_input_queues SET paused = 1 WHERE conv_id = ?1", [&conv_id])?;
                }
                bump(&tx, &conv_id)?;
            }
            tx.commit()?;
            Ok(())
        }).await?
    }
}
