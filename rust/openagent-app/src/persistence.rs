use anyhow::{bail, Context};
use openagent_runtime::config::{self, Config, ConfigCompatibility};
use openagent_runtime::conversation_memory::{
    backup_conversation_database, inspect_conversation_schema,
    supports_conversation_schema_upgrade, ConversationSchemaCompatibility,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistenceTransitionPlan {
    pub data_dir: PathBuf,
    pub backup_dir: PathBuf,
    pub reset_config: bool,
    pub reset_conversations: bool,
}

/// Supported non-destructive migrations run at desktop startup. They cannot
/// cross an online replacement's automatic old-binary rollback boundary.
pub fn conversation_upgrade_requires_restart(data_dir: &Path) -> bool {
    matches!(
        inspect_conversation_schema(data_dir),
        ConversationSchemaCompatibility::Legacy(_)
    )
}

impl PersistenceTransitionPlan {
    pub fn scope_label(&self) -> &'static str {
        match (self.reset_config, self.reset_conversations) {
            (true, true) => "settings and conversations",
            (true, false) => "settings",
            (false, true) => "conversations",
            (false, false) => "nothing",
        }
    }
}

fn unique_backup_dir(data_dir: &Path) -> PathBuf {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let parent = data_dir.join("backups");
    let stem = format!("before-data-v1-{timestamp}");
    let first = parent.join(&stem);
    if !first.exists() {
        return first;
    }
    for suffix in 2.. {
        let candidate = parent.join(format!("{stem}-{suffix}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!()
}

pub fn pending_persistence_transition() -> anyhow::Result<Option<PersistenceTransitionPlan>> {
    config::ensure_config_dir().context("Failed to prepare application data directory")?;
    let data_dir = config::config_dir();
    let reset_config = match config::inspect_config_compatibility() {
        ConfigCompatibility::Missing | ConfigCompatibility::Current => false,
        // Configuration version 0 predates the explicit version marker. It is
        // parsed and normalized in place by migrate_legacy_config, preserving
        // every supported field and retaining the original bytes in a backup.
        ConfigCompatibility::Legacy(0) => false,
        ConfigCompatibility::Legacy(_)
        | ConfigCompatibility::Future(_)
        | ConfigCompatibility::Invalid => true,
    };
    let reset_conversations = match inspect_conversation_schema(&data_dir) {
        ConversationSchemaCompatibility::MissingOrEmpty
        | ConversationSchemaCompatibility::Current => false,
        // Use the Runtime's support window so supported migrations never enter
        // the destructive backup-and-reset transition.
        ConversationSchemaCompatibility::Legacy(version) => {
            !supports_conversation_schema_upgrade(version)
        }
        ConversationSchemaCompatibility::Future(_) | ConversationSchemaCompatibility::Invalid => {
            true
        }
    };
    if !reset_config && !reset_conversations {
        return Ok(None);
    }
    Ok(Some(PersistenceTransitionPlan {
        backup_dir: unique_backup_dir(&data_dir),
        data_dir,
        reset_config,
        reset_conversations,
    }))
}

fn copy_and_sync(source: &Path, destination: &Path) -> anyhow::Result<()> {
    let copied = fs::copy(source, destination).with_context(|| {
        format!(
            "Failed to copy {} to {}",
            source.display(),
            destination.display()
        )
    })?;
    let expected = fs::metadata(source)?.len();
    if copied != expected {
        bail!("Backup copy length did not match its source");
    }
    fs::OpenOptions::new()
        .write(true)
        .open(destination)?
        .sync_all()?;
    Ok(())
}

fn remove_if_present(path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("Failed to remove {}", path.display())),
    }
}

pub fn apply_persistence_transition(plan: &PersistenceTransitionPlan) -> anyhow::Result<PathBuf> {
    if plan.data_dir != config::config_dir() {
        bail!("Persistence transition targets a different application data directory");
    }
    if plan.backup_dir.exists() {
        bail!("Persistence transition backup directory already exists");
    }
    fs::create_dir_all(&plan.backup_dir).with_context(|| {
        format!(
            "Failed to create transition backup directory {}",
            plan.backup_dir.display()
        )
    })?;

    if plan.reset_config {
        for name in ["config.toml", "config.toml.bak"] {
            let source = plan.data_dir.join(name);
            if source.exists() {
                copy_and_sync(&source, &plan.backup_dir.join(name))?;
            }
        }
    }
    if plan.reset_conversations {
        backup_conversation_database(&plan.data_dir, &plan.backup_dir.join("messages.db"))?;
    }

    let manifest = format!(
        "OpenAgent persistence transition backup\nsource={}\nsettings={}\nconversations={}\n",
        plan.data_dir.display(),
        plan.reset_config,
        plan.reset_conversations
    );
    fs::write(plan.backup_dir.join("README.txt"), manifest)?;
    fs::OpenOptions::new()
        .write(true)
        .open(plan.backup_dir.join("README.txt"))?
        .sync_all()?;

    if plan.reset_conversations {
        for name in ["messages.db", "messages.db-wal", "messages.db-shm"] {
            remove_if_present(&plan.data_dir.join(name))?;
        }
    }
    if plan.reset_config {
        remove_if_present(&plan.data_dir.join("config.toml"))?;
        remove_if_present(&plan.data_dir.join("config.toml.bak"))?;
        config::save_config(&Config::default()).context("Failed to create fresh configuration")?;
    }

    Ok(plan.backup_dir.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use openagent_runtime::conversation_memory::ConversationMemory;
    use rusqlite::Connection;
    use std::sync::Mutex;

    static DATA_ROOT_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn with_data_root(test: impl FnOnce(&Path)) {
        let _guard = DATA_ROOT_TEST_LOCK.lock().unwrap();
        let root = std::env::temp_dir().join(format!(
            "openagent-persistence-transition-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        std::env::set_var("OPENAGENT_HOME", &root);
        test(&root);
        std::env::remove_var("OPENAGENT_HOME");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fresh_state_requires_no_transition() {
        with_data_root(|_| assert!(pending_persistence_transition().unwrap().is_none()));
    }

    #[test]
    fn valid_schema_v1_is_left_for_the_registered_automatic_migration() {
        with_data_root(|root| {
            config::save_config(&Config::default()).unwrap();
            let memory = ConversationMemory::try_new(root.to_path_buf()).unwrap();
            let conn = Connection::open(&memory.db_path).unwrap();
            conn.execute_batch(
                "DROP TABLE follow_up_suggestions;
                 DROP TABLE new_conversation_suggestions;
                 PRAGMA user_version = 1;",
            )
            .unwrap();
            drop(conn);
            drop(memory);

            assert!(pending_persistence_transition().unwrap().is_none());
        });
    }

    #[test]
    fn valid_schema_v2_is_left_for_the_registered_automatic_migration() {
        with_data_root(|root| {
            config::save_config(&Config::default()).unwrap();
            let memory = ConversationMemory::try_new(root.to_path_buf()).unwrap();
            let conn = Connection::open(&memory.db_path).unwrap();
            conn.execute_batch(
                "DROP TABLE new_conversation_suggestions;
                 PRAGMA user_version = 2;",
            )
            .unwrap();
            drop(conn);
            drop(memory);

            assert!(pending_persistence_transition().unwrap().is_none());
        });
    }

    #[test]
    fn valid_supported_schema_versions_are_left_for_automatic_migration() {
        for version in 3..=10 {
            with_data_root(|root| {
                config::save_config(&Config::default()).unwrap();
                let memory = ConversationMemory::try_new(root.to_path_buf()).unwrap();
                assert!(!conversation_upgrade_requires_restart(root));
                let conn = Connection::open(&memory.db_path).unwrap();
                conn.execute_batch(
                    "DROP TABLE IF EXISTS chat_group_messages;
                     DROP TABLE IF EXISTS chat_group_members;
                     DROP TABLE IF EXISTS chat_groups;
                     DROP TABLE IF EXISTS new_conversation_suggestions;
                     PRAGMA user_version = 3;",
                )
                .unwrap();
                conn.pragma_update(None, "user_version", version).unwrap();
                drop(conn);
                drop(memory);

                assert!(pending_persistence_transition().unwrap().is_none());
                assert!(conversation_upgrade_requires_restart(root));
            });
        }
    }

    #[test]
    fn invalid_schema_v1_still_requires_a_safe_transition() {
        with_data_root(|root| {
            config::save_config(&Config::default()).unwrap();
            let conn = Connection::open(root.join("messages.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversations (id TEXT PRIMARY KEY);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
            drop(conn);

            let plan = pending_persistence_transition().unwrap().unwrap();
            assert!(!plan.reset_config);
            assert!(plan.reset_conversations);
        });
    }

    #[test]
    fn unversioned_config_is_migrated_without_a_destructive_transition() {
        with_data_root(|root| {
            let mut legacy = Config::default();
            legacy.context_compaction_prompt = "preserve this setting".to_string();
            legacy.config_version = 1;
            config::save_config(&legacy).unwrap();
            let legacy_text = fs::read_to_string(root.join("config.toml"))
                .unwrap()
                .replace("config_version = 1", "config_version = 0");
            fs::write(root.join("config.toml"), &legacy_text).unwrap();

            assert!(pending_persistence_transition().unwrap().is_none());
            assert!(config::migrate_legacy_config().unwrap());
            assert!(fs::read_to_string(root.join("config.toml"))
                .unwrap()
                .contains("config_version = 1"));
            assert_eq!(
                fs::read_to_string(root.join("config.toml.pre-v1.bak")).unwrap(),
                legacy_text
            );
            assert_eq!(
                config::load_config().unwrap().context_compaction_prompt,
                "preserve this setting"
            );
            assert!(pending_persistence_transition().unwrap().is_none());
        });
    }

    #[test]
    fn current_last_known_good_config_prevents_an_unnecessary_transition() {
        with_data_root(|root| {
            config::save_config(&Config::default()).unwrap();
            fs::rename(root.join("config.toml"), root.join("config.toml.bak")).unwrap();
            fs::write(root.join("config.toml"), "theme = \"dark\"\n").unwrap();

            assert!(pending_persistence_transition().unwrap().is_none());
        });
    }

    #[test]
    fn legacy_database_is_backed_up_before_fresh_storage_is_created() {
        with_data_root(|root| {
            config::save_config(&Config::default()).unwrap();
            let conn = Connection::open(root.join("messages.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversations (id TEXT PRIMARY KEY, title TEXT NOT NULL);\n\
                 INSERT INTO conversations VALUES ('legacy', 'Keep me');",
            )
            .unwrap();
            drop(conn);

            let plan = pending_persistence_transition().unwrap().unwrap();
            assert!(!plan.reset_config);
            assert!(plan.reset_conversations);
            let backup = apply_persistence_transition(&plan).unwrap();
            let backup_conn = Connection::open(backup.join("messages.db")).unwrap();
            let title: String = backup_conn
                .query_row("SELECT title FROM conversations", [], |row| row.get(0))
                .unwrap();
            assert_eq!(title, "Keep me");
            drop(backup_conn);

            let memory = ConversationMemory::try_new(root.to_path_buf()).unwrap();
            let fresh = Connection::open(memory.db_path).unwrap();
            assert_eq!(
                fresh
                    .query_row("SELECT COUNT(*) FROM conversations", [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        });
    }

    #[test]
    fn failed_database_backup_leaves_original_state_untouched() {
        with_data_root(|root| {
            config::save_config(&Config::default()).unwrap();
            fs::write(root.join("messages.db"), b"not a sqlite database").unwrap();

            let plan = pending_persistence_transition().unwrap().unwrap();
            assert!(plan.reset_conversations);
            assert!(apply_persistence_transition(&plan).is_err());
            assert_eq!(
                fs::read(root.join("messages.db")).unwrap(),
                b"not a sqlite database"
            );
        });
    }
}
