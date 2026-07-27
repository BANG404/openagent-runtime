use super::*;
use rusqlite::{params_from_iter, types::ValueRef, Connection};

const DEFAULT_PAGE_SIZE: u32 = 50;
const MAX_PAGE_SIZE: u32 = 200;

#[derive(Debug, Serialize)]
pub struct InspectorDatabaseOverview {
    path: String,
    tables: Vec<InspectorTableSummary>,
}

#[derive(Debug, Serialize)]
pub struct InspectorTableSummary {
    name: String,
    row_count: u64,
    column_count: u32,
}

#[derive(Debug, Serialize)]
pub struct InspectorColumn {
    cid: u32,
    name: String,
    data_type: String,
    not_null: bool,
    default_value: Option<String>,
    primary_key: bool,
}

#[derive(Debug, Serialize)]
pub struct InspectorTableData {
    table: String,
    columns: Vec<InspectorColumn>,
    rows: Vec<Vec<String>>,
    total_rows: u64,
    offset: u32,
    limit: u32,
    sort_column: Option<String>,
    sort_direction: Option<String>,
}

#[tauri::command]
pub async fn inspector_database_overview(
    state: State<'_, AppState>,
) -> Result<InspectorDatabaseOverview, String> {
    with_inspector_database(&state, database_overview).await
}

#[tauri::command]
pub async fn inspector_table_data(
    state: State<'_, AppState>,
    table_name: String,
    search: Option<String>,
    sort_column: Option<String>,
    sort_direction: Option<String>,
    offset: Option<u32>,
    limit: Option<u32>,
) -> Result<InspectorTableData, String> {
    with_inspector_database(&state, move |connection, _| {
        table_data(
            connection,
            &table_name,
            search.as_deref().unwrap_or_default(),
            sort_column.as_deref(),
            sort_direction.as_deref(),
            offset.unwrap_or(0),
            limit.unwrap_or(DEFAULT_PAGE_SIZE).clamp(1, MAX_PAGE_SIZE),
        )
    })
    .await
}

async fn with_inspector_database<T, F>(
    state: &State<'_, AppState>,
    operation: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&Connection, &std::path::Path) -> Result<T, String> + Send + 'static,
{
    #[cfg(not(debug_assertions))]
    {
        let _ = (state, operation);
        return Err("Database inspection is only available in development builds".to_string());
    }

    #[cfg(debug_assertions)]
    {
        let memory = state.conversation_memory.lock().await;
        let path = memory
            .as_ref()
            .ok_or_else(|| "Conversation database is not initialized".to_string())?
            .db_path
            .clone();
        drop(memory);

        tauri::async_runtime::spawn_blocking(move || {
            let connection = Connection::open_with_flags(
                &path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|error| error.to_string())?;
            operation(&connection, &path)
        })
        .await
        .map_err(|error| error.to_string())?
    }
}

fn database_overview(
    connection: &Connection,
    path: &std::path::Path,
) -> Result<InspectorDatabaseOverview, String> {
    let mut statement = connection
        .prepare(
            "SELECT name FROM sqlite_master \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .map_err(|error| error.to_string())?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;

    let tables = names
        .into_iter()
        .map(|name| {
            let identifier = quote_identifier(&name);
            let row_count = connection
                .query_row(&format!("SELECT COUNT(*) FROM {identifier}"), [], |row| {
                    row.get(0)
                })
                .map_err(|error| error.to_string())?;
            let column_count = table_columns(connection, &name)?.len() as u32;
            Ok(InspectorTableSummary {
                name,
                row_count,
                column_count,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    Ok(InspectorDatabaseOverview {
        path: path.display().to_string(),
        tables,
    })
}

fn table_data(
    connection: &Connection,
    table_name: &str,
    search: &str,
    sort_column: Option<&str>,
    sort_direction: Option<&str>,
    offset: u32,
    limit: u32,
) -> Result<InspectorTableData, String> {
    ensure_table_exists(connection, table_name)?;
    let columns = table_columns(connection, table_name)?;
    let identifier = quote_identifier(table_name);
    let trimmed_search = search.trim();
    let where_clause = if trimmed_search.is_empty() {
        String::new()
    } else {
        format!(
            " WHERE {}",
            columns
                .iter()
                .map(|column| format!(
                    "CAST({} AS TEXT) LIKE ?1 ESCAPE '\\'",
                    quote_identifier(&column.name)
                ))
                .collect::<Vec<_>>()
                .join(" OR ")
        )
    };
    let (order_clause, effective_sort_column, effective_sort_direction) = match sort_column {
        Some(column_name) => {
            let column = columns
                .iter()
                .find(|column| column.name == column_name)
                .ok_or_else(|| "Unknown table column".to_string())?;
            let direction = match sort_direction
                .unwrap_or("asc")
                .to_ascii_lowercase()
                .as_str()
            {
                "asc" => "ASC",
                "desc" => "DESC",
                _ => return Err("Invalid sort direction".to_string()),
            };
            (
                format!(" ORDER BY {} {direction}", quote_identifier(&column.name)),
                Some(column.name.clone()),
                Some(direction.to_ascii_lowercase()),
            )
        }
        None => columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case("created_at"))
            .map(|column| {
                (
                    format!(" ORDER BY {} DESC", quote_identifier(&column.name)),
                    Some(column.name.clone()),
                    Some("desc".to_string()),
                )
            })
            .unwrap_or_else(|| (String::new(), None, None)),
    };
    let search_pattern = format!("%{}%", escape_like(trimmed_search));
    let count_sql = format!("SELECT COUNT(*) FROM {identifier}{where_clause}");
    let total_rows = if trimmed_search.is_empty() {
        connection.query_row(&count_sql, [], |row| row.get(0))
    } else {
        connection.query_row(&count_sql, [&search_pattern], |row| row.get(0))
    }
    .map_err(|error| error.to_string())?;

    let query_sql = format!(
        "SELECT * FROM {identifier}{where_clause}{order_clause} LIMIT ?{} OFFSET ?{}",
        if trimmed_search.is_empty() { 1 } else { 2 },
        if trimmed_search.is_empty() { 2 } else { 3 },
    );
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    if !trimmed_search.is_empty() {
        values.push(search_pattern.into());
    }
    values.push(i64::from(limit).into());
    values.push(i64::from(offset).into());

    let mut statement = connection
        .prepare(&query_sql)
        .map_err(|error| error.to_string())?;
    let column_count = columns.len();
    let rows = statement
        .query_map(params_from_iter(values), |row| {
            (0..column_count)
                .map(|index| value_to_string(row.get_ref(index)?))
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;

    Ok(InspectorTableData {
        table: table_name.to_string(),
        columns,
        rows,
        total_rows,
        offset,
        limit,
        sort_column: effective_sort_column,
        sort_direction: effective_sort_direction,
    })
}

fn ensure_table_exists(connection: &Connection, table_name: &str) -> Result<(), String> {
    let exists = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 AND name NOT LIKE 'sqlite_%')",
            [table_name],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|error| error.to_string())?;
    exists
        .then_some(())
        .ok_or_else(|| "Unknown database table".to_string())
}

fn table_columns(
    connection: &Connection,
    table_name: &str,
) -> Result<Vec<InspectorColumn>, String> {
    let mut statement = connection
        .prepare(&format!(
            "PRAGMA table_info({})",
            quote_identifier(table_name)
        ))
        .map_err(|error| error.to_string())?;
    let columns = statement
        .query_map([], |row| {
            Ok(InspectorColumn {
                cid: row.get(0)?,
                name: row.get(1)?,
                data_type: row.get(2)?,
                not_null: row.get::<_, i64>(3)? != 0,
                default_value: row.get(4)?,
                primary_key: row.get::<_, i64>(5)? != 0,
            })
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    Ok(columns)
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn value_to_string(value: ValueRef<'_>) -> rusqlite::Result<String> {
    Ok(match value {
        ValueRef::Null => "NULL".to_string(),
        ValueRef::Integer(value) => value.to_string(),
        ValueRef::Real(value) => value.to_string(),
        ValueRef::Text(value) => String::from_utf8_lossy(value).into_owned(),
        ValueRef::Blob(value) => format!("<BLOB {} bytes>", value.len()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_data_reads_schema_and_filters_literal_wildcards() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT, payload BLOB);\
             INSERT INTO notes (body, payload) VALUES ('100% ready', X'0102'), ('other', NULL);",
            )
            .unwrap();

        let data = table_data(&connection, "notes", "%", None, None, 0, 50).unwrap();
        assert_eq!(data.total_rows, 1);
        assert_eq!(data.columns.len(), 3);
        assert_eq!(data.rows[0][1], "100% ready");
        assert_eq!(data.rows[0][2], "<BLOB 2 bytes>");
    }

    #[test]
    fn table_data_rejects_unknown_tables() {
        let connection = Connection::open_in_memory().unwrap();
        assert_eq!(
            table_data(&connection, "missing", "", None, None, 0, 50).unwrap_err(),
            "Unknown database table"
        );
    }

    #[test]
    fn table_data_sorts_by_known_columns() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);\
                 INSERT INTO notes (id, body) VALUES (2, 'second'), (1, 'first');",
            )
            .unwrap();

        let ascending =
            table_data(&connection, "notes", "", Some("id"), Some("asc"), 0, 50).unwrap();
        let descending =
            table_data(&connection, "notes", "", Some("id"), Some("desc"), 0, 50).unwrap();

        assert_eq!(ascending.rows[0][0], "1");
        assert_eq!(descending.rows[0][0], "2");
    }

    #[test]
    fn table_data_defaults_to_newest_created_at() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE notes (id INTEGER PRIMARY KEY, created_at INTEGER NOT NULL);\
                 INSERT INTO notes (id, created_at) VALUES (1, 100), (2, 200);",
            )
            .unwrap();

        let data = table_data(&connection, "notes", "", None, None, 0, 50).unwrap();

        assert_eq!(data.rows[0][0], "2");
        assert_eq!(data.sort_column.as_deref(), Some("created_at"));
        assert_eq!(data.sort_direction.as_deref(), Some("desc"));
    }

    #[test]
    fn table_data_rejects_unknown_sort_columns_and_directions() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch("CREATE TABLE notes (id INTEGER PRIMARY KEY);")
            .unwrap();

        assert_eq!(
            table_data(
                &connection,
                "notes",
                "",
                Some("missing"),
                Some("asc"),
                0,
                50
            )
            .unwrap_err(),
            "Unknown table column"
        );
        assert_eq!(
            table_data(
                &connection,
                "notes",
                "",
                Some("id"),
                Some("sideways"),
                0,
                50
            )
            .unwrap_err(),
            "Invalid sort direction"
        );
    }
}
