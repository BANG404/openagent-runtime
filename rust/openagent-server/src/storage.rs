//! Engine implementation of the public product's opaque storage port.
use openagent_app::persistence::{ConversationStorageMaintenance, StorageCompatibility};
use openagent_runtime::conversation_memory::{
    backup_conversation_database, inspect_conversation_schema, reset_conversation_database,
    supports_conversation_schema_upgrade, ConversationSchemaCompatibility,
};
use std::path::Path;

pub(crate) struct EngineStorage;

impl ConversationStorageMaintenance for EngineStorage {
    fn inspect(&self, data_dir: &Path) -> StorageCompatibility {
        match inspect_conversation_schema(data_dir) {
            ConversationSchemaCompatibility::MissingOrEmpty
            | ConversationSchemaCompatibility::Current => StorageCompatibility::Ready,
            ConversationSchemaCompatibility::Legacy(version) => StorageCompatibility::Upgrade {
                supported: supports_conversation_schema_upgrade(version),
            },
            ConversationSchemaCompatibility::Future(_)
            | ConversationSchemaCompatibility::Invalid => StorageCompatibility::Incompatible,
        }
    }

    fn backup(&self, data_dir: &Path, destination: &Path) -> anyhow::Result<()> {
        backup_conversation_database(data_dir, destination)
    }

    fn reset(&self, data_dir: &Path) -> anyhow::Result<()> {
        reset_conversation_database(data_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openagent_app::persistence::{
        apply_persistence_transition, conversation_upgrade_requires_restart,
        pending_persistence_transition,
    };
    use openagent_runtime::config::{self, Config};
    use openagent_runtime::conversation_memory::ConversationMemory;
    use rusqlite::Connection;
    use std::fs;
    use std::sync::Mutex;

    static DATA_ROOT_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct RootEnvironment(Option<std::ffi::OsString>);
    impl Drop for RootEnvironment {
        fn drop(&mut self) {
            match self.0.take() {
                Some(previous) => std::env::set_var("OPENAGENT_HOME", previous),
                None => std::env::remove_var("OPENAGENT_HOME"),
            }
        }
    }

    fn with_data_root(test: impl FnOnce(&Path)) {
        let _guard = DATA_ROOT_TEST_LOCK.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        let _environment = RootEnvironment(std::env::var_os("OPENAGENT_HOME"));
        std::env::set_var("OPENAGENT_HOME", root.path());
        test(root.path());
    }

    #[test]
    fn fresh_state_requires_no_transition() {
        with_data_root(|_| {
            assert!(pending_persistence_transition(&EngineStorage)
                .unwrap()
                .is_none())
        });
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

            assert!(pending_persistence_transition(&EngineStorage)
                .unwrap()
                .is_none());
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

            assert!(pending_persistence_transition(&EngineStorage)
                .unwrap()
                .is_none());
        });
    }

    #[test]
    fn valid_supported_schema_versions_are_left_for_automatic_migration() {
        for version in 3..=10 {
            with_data_root(|root| {
                config::save_config(&Config::default()).unwrap();
                let memory = ConversationMemory::try_new(root.to_path_buf()).unwrap();
                assert!(!conversation_upgrade_requires_restart(root, &EngineStorage));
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

                assert!(pending_persistence_transition(&EngineStorage)
                    .unwrap()
                    .is_none());
                assert!(conversation_upgrade_requires_restart(root, &EngineStorage));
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

            let plan = pending_persistence_transition(&EngineStorage)
                .unwrap()
                .unwrap();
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

            assert!(pending_persistence_transition(&EngineStorage)
                .unwrap()
                .is_none());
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
            assert!(pending_persistence_transition(&EngineStorage)
                .unwrap()
                .is_none());
        });
    }

    #[test]
    fn current_last_known_good_config_prevents_an_unnecessary_transition() {
        with_data_root(|root| {
            config::save_config(&Config::default()).unwrap();
            fs::rename(root.join("config.toml"), root.join("config.toml.bak")).unwrap();
            fs::write(root.join("config.toml"), "theme = \"dark\"\n").unwrap();

            assert!(pending_persistence_transition(&EngineStorage)
                .unwrap()
                .is_none());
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

            let plan = pending_persistence_transition(&EngineStorage)
                .unwrap()
                .unwrap();
            assert!(!plan.reset_config);
            assert!(plan.reset_conversations);
            let backup = apply_persistence_transition(&plan, &EngineStorage).unwrap();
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

            let plan = pending_persistence_transition(&EngineStorage)
                .unwrap()
                .unwrap();
            assert!(plan.reset_conversations);
            assert!(apply_persistence_transition(&plan, &EngineStorage).is_err());
            assert_eq!(
                fs::read(root.join("messages.db")).unwrap(),
                b"not a sqlite database"
            );
        });
    }
}
