use std::path::Path;

use anyhow::{Result, anyhow, ensure};
use sqlx::{
    Connection, SqliteConnection, query, query_scalar, raw_sql, sqlite::SqliteConnectOptions,
};
use url::Url;

use super::{SqliteStorage, merge, recovery};
use crate::passphrase::Passphrase;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HistoryAction {
    Update,
    Replace,
}

pub(crate) enum Resolution {
    Keep,
    Take,
    Review,
}

pub(crate) trait HistoryReview {
    fn summary(&self, local: i64, incoming: i64, only: i64);
    fn use_incoming_timer(
        &self,
        chat: &str,
        local: Option<u32>,
        incoming: Option<u32>,
    ) -> Result<bool>;
    fn conflicts(&self, count: usize, skipped: u64) -> Result<Resolution>;
    fn review(&self, n: usize, total: usize, conflict: merge::Conflict) -> Result<bool>;
    fn updated(&self, chats: u64, names: u64, messages: u64);
    fn confirm(&self, action: HistoryAction, resulting: i64) -> Result<bool>;
}

async fn verify(db: &mut SqliteConnection) -> Result<()> {
    let integrity: String = query_scalar("PRAGMA main.integrity_check")
        .fetch_one(&mut *db)
        .await?;
    ensure!(integrity == "ok", "message database integrity check failed");
    ensure!(
        query("PRAGMA main.foreign_key_check")
            .fetch_optional(db)
            .await?
            .is_none(),
        "invalid references in message history"
    );
    Ok(())
}

impl SqliteStorage {
    pub async fn close(self) {
        self.pool.close().await;
    }

    pub(crate) async fn apply_history(
        &self,
        source: &Path,
        passphrase: &Passphrase,
        action: HistoryAction,
        review: &impl HistoryReview,
    ) -> Result<bool> {
        let mut uri = Url::from_file_path(source).map_err(|_| anyhow!("invalid incoming path"))?;
        uri.set_query(Some("mode=ro"));
        // Never return a connection with an attached database to the live pool.
        let mut db = self.pool.acquire().await?.detach();
        query("PRAGMA temp_store=MEMORY").execute(&mut db).await?;
        query("ATTACH DATABASE ? AS incoming KEY ?")
            .bind(uri.as_str())
            .bind(passphrase.as_ref())
            .execute(&mut db)
            .await?;
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        let integrity: String = query_scalar("PRAGMA incoming.integrity_check")
            .fetch_one(&mut *tx)
            .await?;
        ensure!(integrity == "ok", "invalid incoming database");
        let (local, incoming, only): (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM main.messages), (SELECT count(*) FROM incoming.messages),
                (SELECT count(*) FROM main.messages m WHERE NOT EXISTS (
                 SELECT 1 FROM incoming.messages i WHERE i.channel_id=m.channel_id
                    AND i.arrived_at=m.arrived_at AND i.from_id=m.from_id))",
        )
        .fetch_one(&mut *tx)
        .await?;
        review.summary(local, incoming, only);
        recovery::snapshot(&mut tx).await?;
        match action {
            HistoryAction::Update => {
                merge::update(&mut tx, review).await?;
            }
            HistoryAction::Replace => {
                raw_sql(
                    "DELETE FROM main.messages; DELETE FROM main.channels; DELETE FROM main.names;
                    INSERT INTO main.pending_mutes SELECT id FROM main.recovery_channels WHERE muted;
                    INSERT INTO main.channels SELECT * FROM incoming.channels;
                    UPDATE main.channels AS c SET muted = previous.muted
                    FROM main.recovery_channels previous WHERE c.id = previous.id;
                    INSERT INTO main.names SELECT * FROM incoming.names;
                    INSERT INTO main.messages SELECT * FROM incoming.messages;",
                )
                .execute(&mut *tx)
                .await?;
            }
        };
        verify(&mut tx).await?;
        let resulting: i64 = query_scalar("SELECT count(*) FROM main.messages")
            .fetch_one(&mut *tx)
            .await?;
        let confirmed = review.confirm(action, resulting)?;
        if confirmed {
            Self::purge_expired(&mut tx, crate::util::utc_now_timestamp_msec() as i64).await?;
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        db.close().await?;
        Ok(confirmed)
    }

    pub(crate) async fn rollback_history(
        path: &Path,
        passphrase: &Passphrase,
        confirm: impl FnOnce() -> Result<bool>,
    ) -> Result<bool> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .pragma("key", passphrase.sqlite_pragma_key().to_string());
        let mut db = SqliteConnection::connect_with(&options).await?;
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        recovery::restore(&mut tx).await?;
        verify(&mut tx).await?;
        let confirmed = confirm()?;
        if confirmed {
            Self::purge_expired(&mut tx, crate::util::utc_now_timestamp_msec() as i64).await?;
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        db.close().await?;
        Ok(confirmed)
    }
}
