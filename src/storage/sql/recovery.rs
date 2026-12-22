use anyhow::ensure;
use sqlx::{SqliteConnection, query, query_scalar, raw_sql};

pub(super) async fn has_table(db: &mut SqliteConnection, name: &'static str) -> sqlx::Result<bool> {
    query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?)")
        .bind(name)
        .fetch_one(db)
        .await
}

pub(super) async fn snapshot(db: &mut SqliteConnection) -> anyhow::Result<()> {
    raw_sql(
        "DROP TRIGGER IF EXISTS recovery_start_timer;
         DROP TABLE IF EXISTS recovery_schema;
         DROP TABLE IF EXISTS recovery_messages;
         DROP TABLE IF EXISTS recovery_channels;
         DROP TABLE IF EXISTS recovery_names;
         DROP TABLE IF EXISTS recovery_metadata;
         DROP TABLE IF EXISTS recovery_pending_mutes;

         CREATE TABLE recovery_pending_mutes AS SELECT * FROM pending_mutes;
         CREATE TABLE recovery_channels AS SELECT * FROM channels;
         CREATE TABLE recovery_names AS SELECT * FROM names;
         CREATE TABLE recovery_metadata AS SELECT * FROM metadata;",
    )
    .execute(&mut *db)
    .await?;

    // An edit can contain the original body without having its own deadline.
    query(
        "CREATE TABLE recovery_messages AS
         SELECT m.* FROM messages m
         WHERE (m.expires_at IS NULL OR m.expires_at > ?1)
           AND (m.edit IS NULL OR EXISTS (
               SELECT 1 FROM messages original
               WHERE original.channel_id = m.channel_id AND original.arrived_at = m.edit
                 AND original.edit IS NULL AND original.from_id = m.from_id
                 AND (original.expires_at IS NULL OR original.expires_at > ?1)
           ))",
    )
    .bind(i64::try_from(crate::util::utc_now_timestamp_msec())?)
    .execute(&mut *db)
    .await?;

    // Reading a previously unread message can start its timer after the import.
    // Preserve that deadline even if the live message is removed before restore.
    raw_sql(
        "CREATE UNIQUE INDEX recovery_message_id ON recovery_messages(channel_id, arrived_at);
         CREATE INDEX recovery_edits ON recovery_messages(channel_id, edit) WHERE edit IS NOT NULL;
         CREATE INDEX recovery_expiry ON recovery_messages(expires_at) WHERE expires_at IS NOT NULL;
         CREATE TRIGGER recovery_start_timer AFTER UPDATE OF expires_at ON messages
         WHEN OLD.expires_at IS NULL AND NEW.expires_at IS NOT NULL
         BEGIN
             UPDATE recovery_messages SET expires_at = NEW.expires_at
             WHERE channel_id = NEW.channel_id AND arrived_at = NEW.arrived_at
               AND from_id = NEW.from_id AND expire_timer > 0 AND expires_at IS NULL;
         END;

         CREATE TABLE recovery_schema AS
         SELECT name, sql FROM sqlite_schema WHERE type = 'table'
           AND (name IN ('channels', 'messages', 'names', 'metadata') OR name GLOB 'recovery_*');",
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(super) async fn restore(db: &mut SqliteConnection) -> anyhow::Result<()> {
    ensure!(
        has_table(db, "recovery_schema").await?,
        "no history recovery point available"
    );
    // SELECT * requires the same column order, not just the same column count.
    let compatible: bool = query_scalar(
        "WITH live(name) AS (VALUES ('channels'), ('messages'), ('names'), ('metadata')),
              required(name) AS (SELECT name FROM live UNION ALL SELECT 'recovery_' || name FROM live)
         SELECT NOT EXISTS (
             SELECT name FROM required
             EXCEPT
             SELECT s.name FROM sqlite_schema s JOIN recovery_schema r USING (name, sql)
             WHERE s.type = 'table'
         )",
    )
    .fetch_one(&mut *db)
    .await?;
    ensure!(compatible, "incompatible history recovery schema");

    // A recovery point can predate the pending-mutes migration.
    if has_table(db, "pending_mutes").await? {
        query("DELETE FROM pending_mutes").execute(&mut *db).await?;
        if has_table(db, "recovery_pending_mutes").await? {
            query("INSERT INTO pending_mutes SELECT id FROM recovery_pending_mutes")
                .execute(&mut *db)
                .await?;
        }
    }
    raw_sql(
        "DELETE FROM messages;
         DELETE FROM channels;
         DELETE FROM names;
         DELETE FROM metadata;
         INSERT INTO channels SELECT * FROM recovery_channels;
         INSERT INTO names SELECT * FROM recovery_names;
         INSERT INTO metadata SELECT * FROM recovery_metadata;",
    )
    .execute(&mut *db)
    .await?;

    purge_expired(db, i64::try_from(crate::util::utc_now_timestamp_msec())?).await?;
    // Older versions could snapshot an edit after the original had expired.
    query(
        "DELETE FROM recovery_messages AS revision WHERE edit IS NOT NULL AND NOT EXISTS (
             SELECT 1 FROM recovery_messages root WHERE root.channel_id = revision.channel_id
               AND root.arrived_at = revision.edit AND root.edit IS NULL
               AND root.from_id = revision.from_id
         )",
    )
    .execute(&mut *db)
    .await?;
    query("INSERT INTO messages SELECT * FROM recovery_messages")
        .execute(db)
        .await?;
    Ok(())
}

pub(super) async fn purge_expired(db: &mut SqliteConnection, now_ms: i64) -> sqlx::Result<()> {
    if has_table(db, "recovery_messages").await? {
        query(
            "WITH expired AS MATERIALIZED (
                 SELECT channel_id, arrived_at FROM recovery_messages WHERE expires_at <= ?1
             )
             DELETE FROM recovery_messages
             WHERE (channel_id, arrived_at) IN expired
                OR (edit IS NOT NULL AND (channel_id, edit) IN expired)",
        )
        .bind(now_ms)
        .execute(db)
        .await?;
    }
    Ok(())
}
