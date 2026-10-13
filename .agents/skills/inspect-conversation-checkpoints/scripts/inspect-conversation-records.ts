#!/usr/bin/env bun

import { Database } from "bun:sqlite";
import { existsSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { createHash } from "node:crypto";

type Args = { conversation?: string; checkpoint?: string; db?: string; json: boolean; includeContent: boolean };
type Row = Record<string, unknown>;

function parseArgs(argv: string[]): Args {
  const args: Args = { json: false, includeContent: false };
  for (let i = 0; i < argv.length; i += 1) {
    const value = argv[i];
    if (value === "--conversation") args.conversation = argv[++i];
    else if (value === "--checkpoint") args.checkpoint = argv[++i];
    else if (value === "--db") args.db = argv[++i];
    else if (value === "--json") args.json = true;
    else if (value === "--include-content") args.includeContent = true;
    else if (value === "--help" || value === "-h") {
      console.log("Usage: inspect-conversation-records.ts (--conversation ID | --checkpoint ID) [--db PATH] [--json] [--include-content]");
      process.exit(0);
    } else throw new Error(`Unknown argument: ${value}`);
  }
  if (Boolean(args.conversation) === Boolean(args.checkpoint)) throw new Error("Specify exactly one of --conversation or --checkpoint.");
  return args;
}

function defaultDbPath(): string {
  return join(process.env.OPENAGENT_HOME ?? join(homedir(), ".openagent"), "messages.db");
}

function parseJson(value: unknown): unknown {
  if (typeof value !== "string") return value;
  try { return JSON.parse(value); } catch { return value; }
}

function content(db: Database, id: string): unknown {
  const row = db.query("SELECT encoding, byte_length, payload FROM checkpoint_content WHERE content_id = ?").get(id) as { encoding: string; byte_length: number; payload: Uint8Array } | null;
  if (!row) throw new Error(`Missing checkpoint content ${id}`);
  const bytes = row.encoding === "json" ? row.payload : row.encoding === "zstd" ? Bun.zstdDecompressSync(row.payload) : null;
  if (!bytes || bytes.length !== row.byte_length || `sha256:${createHash("sha256").update(bytes).digest("hex")}` !== id) throw new Error(`Checkpoint content integrity failed: ${id}`);
  return JSON.parse(Buffer.from(bytes).toString("utf8"));
}

function logicalSnapshot(db: Database, id: string, payload: Record<string, unknown>): Record<string, unknown> {
  if (payload.storage_version === undefined) return payload;
  if (payload.storage_version !== 1) throw new Error("Unsupported checkpoint storage version");
  const rows = db.query("SELECT cm.ordinal, mv.version_id, mv.descriptor FROM checkpoint_messages cm JOIN checkpoint_message_versions mv ON mv.version_id = cm.version_id WHERE cm.checkpoint_id = ? ORDER BY cm.ordinal").all(id) as { ordinal: number; version_id: string; descriptor: string }[];
  if (rows.length !== payload.message_count) throw new Error("Incomplete checkpoint message references");
  const messages = rows.map((row, index) => {
    if (row.ordinal !== index || `sha256:${createHash("sha256").update(row.descriptor).digest("hex")}` !== row.version_id) throw new Error("Checkpoint message integrity failed");
    const descriptor = JSON.parse(row.descriptor) as { header: Row; content: string[]; items: string | null };
    return { ...descriptor.header, content: descriptor.content.map((id) => content(db, id)), ...(descriptor.items ? { items: content(db, descriptor.items) } : {}) };
  });
  const { storage_version: _version, message_count: _count, ...header } = payload;
  return { ...header, messages };
}

function checkpointSummary(db: Database, row: Row, includeContent: boolean): Row {
  const metadata = parseJson(row.metadata) as Record<string, unknown>;
  const stored = parseJson(row.checkpoint) as Record<string, unknown>;
  const payload = includeContent ? logicalSnapshot(db, String(row.checkpoint_id), stored) : stored;
  const messages = Array.isArray(payload?.messages) ? payload.messages : [];
  return {
    checkpoint_id: row.checkpoint_id,
    parent_checkpoint_id: row.parent_checkpoint_id,
    created_at: row.created_at,
    phase: payload?.phase ?? null,
    turn_id: metadata?.turn_id ?? null,
    message_count: payload.message_count ?? row.message_count ?? messages.length,
    metadata,
    ...(includeContent ? { checkpoint: payload } : {}),
  };
}

function main(): void {
  const args = parseArgs(Bun.argv.slice(2));
  const dbPath = args.db ?? defaultDbPath();
  if (!existsSync(dbPath)) throw new Error(`OpenAgent database not found: ${dbPath}`);
  const db = new Database(dbPath, { readonly: true });
  db.exec("PRAGMA query_only = ON");

  const target = args.checkpoint
    ? (db.query("SELECT * FROM checkpoints WHERE checkpoint_id = ?").get(args.checkpoint) as Row | null)
    : null;
  const convId = args.conversation ?? String(target?.thread_id ?? "");
  if (!convId) throw new Error(`Checkpoint not found: ${args.checkpoint}`);
  const conversation = db.query("SELECT * FROM conversations WHERE id = ?").get(convId) as Row | null;
  const branches = db.query("SELECT * FROM branches WHERE conv_id = ? ORDER BY created_at").all(convId) as Row[];
  const checkpointRows = args.checkpoint
    ? [target!]
    : (db.query(includeContentSql(args.includeContent)).all(convId) as Row[]);
  const traces = db.query("SELECT id, task_kind, model, status, error, checkpoint_id, created_at FROM task_traces WHERE conv_id = ? ORDER BY created_at").all(convId) as Row[];
  const fileChanges = db.query("SELECT id, checkpoint_id, path, operation, created_at FROM file_changes WHERE conv_id = ? ORDER BY created_at").all(convId) as Row[];
  const report = {
    database: dbPath,
    target: args.checkpoint ? { checkpoint_id: args.checkpoint, conversation_id: convId } : { conversation_id: convId },
    conversation,
    branches,
    checkpoints: checkpointRows.map((row) => checkpointSummary(db, row, args.includeContent)),
    task_traces: traces,
    file_changes: fileChanges,
  };
  if (args.json) console.log(JSON.stringify(report, null, 2));
  else console.log(JSON.stringify(report, null, 2));
}

function includeContentSql(includeContent: boolean): string {
  return includeContent ? "SELECT * FROM checkpoints WHERE thread_id = ? ORDER BY created_at" :
    "SELECT checkpoint_id, parent_checkpoint_id, created_at, metadata, json_remove(checkpoint, '$.messages') AS checkpoint, json_array_length(checkpoint, '$.messages') AS message_count FROM checkpoints WHERE thread_id = ? ORDER BY created_at";
}

main();
