use super::*;

pub(super) fn ann_candidates(
    db_path: &PathBuf,
    query: &[f32],
    limit: usize,
) -> Result<Vec<String>> {
    let conn = Connection::open(db_path)?;
    let mut stmt = conn.prepare(
        "SELECT id, vector FROM agent_memories WHERE vector IS NOT NULL AND status = 'active'",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?
        .filter_map(|r| r.ok())
        .collect::<Vec<_>>();
    let vectors = rows
        .into_iter()
        .filter_map(|(id, blob)| {
            let vector = blob
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect::<Vec<_>>();
            (vector.len() == query.len()).then_some((id, vector))
        })
        .collect::<Vec<_>>();
    let hnsw = Hnsw::<f32, DistCosine>::new(16, vectors.len().max(1), 16, 200, DistCosine {});
    for (position, (_, vector)) in vectors.iter().enumerate() {
        hnsw.insert((vector, position));
    }
    Ok(hnsw
        .search(query, limit, (limit * 3).max(32))
        .into_iter()
        .filter_map(|neighbor| vectors.get(neighbor.d_id).map(|(id, _)| id.clone()))
        .collect())
}

pub(super) fn role_ann_candidates(
    db_path: &PathBuf,
    query: &[f32],
    limit: usize,
) -> Result<Vec<String>> {
    let conn = Connection::open(db_path)?;
    let mut stmt = conn.prepare("SELECT id, vector FROM agent_roles WHERE vector IS NOT NULL")?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?
        .filter_map(|row| row.ok())
        .collect::<Vec<_>>();
    let vectors = rows
        .into_iter()
        .filter_map(|(id, blob)| {
            let vector = blob
                .chunks_exact(4)
                .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
                .collect::<Vec<_>>();
            (vector.len() == query.len()).then_some((id, vector))
        })
        .collect::<Vec<_>>();
    if vectors.is_empty() {
        return Ok(Vec::new());
    }
    let hnsw = Hnsw::<f32, DistCosine>::new(16, vectors.len().max(1), 16, 200, DistCosine {});
    for (position, (_, vector)) in vectors.iter().enumerate() {
        hnsw.insert((vector, position));
    }
    Ok(hnsw
        .search(query, limit, (limit * 3).max(32))
        .into_iter()
        .filter_map(|neighbor| vectors.get(neighbor.d_id).map(|(id, _)| id.clone()))
        .collect())
}

pub(super) async fn fts_candidates(
    db_path: &PathBuf,
    query: &str,
    scopes: &[String],
    limit: usize,
) -> Result<Vec<String>> {
    let db_path = db_path.clone();
    let query = fts_query(query);
    let scopes = scopes.to_vec();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    tokio::task::spawn_blocking(move || {
        let conn = Connection::open(db_path)?;
        let placeholders = (2..=scopes.len() + 1).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", ");
        let sql = format!("SELECT am.id FROM agent_memories_fts f JOIN agent_memories am ON am.rowid = f.rowid WHERE f.content MATCH ?1 AND am.scope IN ({placeholders}) AND am.status = 'active' ORDER BY bm25(agent_memories_fts) LIMIT ?{}", scopes.len() + 2);
        let mut values: Vec<rusqlite::types::Value> = vec![query.into()];
        values.extend(scopes.into_iter().map(Into::into)); values.push((limit as i64).into());
        let mut stmt = conn.prepare(&sql)?;
        let ids = stmt.query_map(rusqlite::params_from_iter(values), |row| row.get(0))?
            .filter_map(|r| r.ok()).collect();
        Ok::<_, anyhow::Error>(ids)
    }).await?
}

pub(super) async fn role_fts_candidates(
    db_path: &PathBuf,
    query: &str,
    limit: usize,
) -> Result<Vec<String>> {
    let db_path = db_path.clone();
    let query = fts_query(query);
    if query.is_empty() {
        return Ok(Vec::new());
    }
    tokio::task::spawn_blocking(move || {
        let conn = Connection::open(db_path)?;
        let mut stmt = conn.prepare(
            "SELECT ar.id
             FROM agent_roles_fts f
             JOIN agent_roles ar ON ar.rowid = f.rowid
             WHERE agent_roles_fts MATCH ?1
             ORDER BY bm25(agent_roles_fts, 4.0, 1.0)
             LIMIT ?2",
        )?;
        let ids = stmt
            .query_map(params![query, limit as i64], |row| row.get(0))?
            .filter_map(|row| row.ok())
            .collect();
        Ok::<_, anyhow::Error>(ids)
    })
    .await?
}

pub(super) fn fts_query(query: &str) -> String {
    query
        .split_whitespace()
        .filter_map(|term| {
            let term = term.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-');
            (!term.is_empty()).then(|| format!("\"{}\"", term.replace('"', "")))
        })
        .collect::<Vec<_>>()
        .join(" OR ")
}

pub(super) fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm_a < f32::EPSILON || norm_b < f32::EPSILON {
        return 0.0;
    }
    (dot / (norm_a * norm_b)).clamp(-1.0, 1.0)
}
