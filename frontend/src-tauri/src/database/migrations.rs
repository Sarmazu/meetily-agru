use sqlx::migrate::{Migrate, MigrateError, Migration, Migrator};
use sqlx::SqliteConnection;
use std::borrow::Cow;

pub(super) async fn run(
    connection: &mut SqliteConnection,
    mut migrator: Migrator,
) -> Result<(), MigrateError> {
    connection.ensure_migrations_table().await?;
    let applied_migrations = connection.list_applied_migrations().await?;

    // Existing Windows databases can contain both LF and CRLF checksums,
    // depending on the checkout that supplied each migration. Accept only a
    // byte-for-byte match after converting line endings, without rewriting history.
    for applied in applied_migrations {
        let Some(index) = migrator
            .iter()
            .position(|migration| {
                migration.version == applied.version && !migration.migration_type.is_down_migration()
            })
        else {
            continue;
        };
        let migration = &migrator.migrations[index];
        if migration.checksum == applied.checksum {
            continue;
        }
        let lf = migration.sql.replace("\r\n", "\n");
        let other = if lf == migration.sql {
            lf.replace('\n', "\r\n")
        } else {
            lf
        };
        let alternate = Migration::new(
            migration.version,
            migration.description.clone(),
            migration.migration_type,
            Cow::Owned(other),
            migration.no_tx,
        );
        if alternate.checksum == applied.checksum {
            migrator.migrations.to_mut()[index] = alternate;
        }
    }

    migrator.run_direct(connection).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{migrate::MigrationType, Connection};

    const CREATE: &str = "CREATE TABLE meetings(id INTEGER PRIMARY KEY);\n";
    const ADD_COLUMN: &str = "ALTER TABLE meetings ADD session_key TEXT;\n";
    const ADD_INDEX: &str = "CREATE UNIQUE INDEX key_unique ON meetings(session_key);\n";

    fn migration(version: i64, sql: &str) -> Migration {
        Migration::new(
            version,
            Cow::Borrowed("test"),
            MigrationType::Simple,
            Cow::Owned(sql.to_owned()),
            false,
        )
    }

    fn migrator(migrations: Vec<Migration>) -> Migrator {
        Migrator {
            migrations: Cow::Owned(migrations),
            ..Migrator::DEFAULT
        }
    }

    #[tokio::test]
    async fn opens_mixed_line_endings_and_preserves_the_checksums() {
        let mut connection = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        let old = migrator(vec![
            migration(1, &CREATE.replace('\n', "\r\n")),
            migration(2, ADD_COLUMN),
        ]);
        old.run_direct(&mut connection).await.unwrap();
        let before = connection.list_applied_migrations().await.unwrap();
        run(
            &mut connection,
            migrator(vec![
                migration(1, CREATE),
                migration(2, &ADD_COLUMN.replace('\n', "\r\n")),
                migration(3, ADD_INDEX),
            ]),
        )
        .await
        .unwrap();
        let after = connection.list_applied_migrations().await.unwrap();
        assert_eq!(after.len(), 3);
        assert_eq!(after[0].checksum, before[0].checksum);
        assert_eq!(after[1].checksum, before[1].checksum);
        assert_eq!(after[2].checksum, migration(3, ADD_INDEX).checksum);
    }

    #[tokio::test]
    async fn rejects_a_change_to_previously_applied_sql() {
        let mut connection = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        migrator(vec![migration(1, CREATE)])
            .run_direct(&mut connection)
            .await
            .unwrap();
        let result = run(
            &mut connection,
            migrator(vec![migration(
                1,
                "CREATE TABLE other_table(id INTEGER PRIMARY KEY);\n",
            )]),
        )
        .await;
        assert!(matches!(result, Err(MigrateError::VersionMismatch(1))));
    }
}
