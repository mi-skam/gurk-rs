use std::path::Path;

use anyhow::{Result, anyhow, ensure};
use dialoguer::{Confirm, Select};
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

impl HistoryAction {
    pub fn choose() -> Result<Option<Self>> {
        Ok(
            match Select::new()
                .with_prompt("How would you like to import your message history?")
                .items([
                    "Update — keep local history and review conflicts",
                    "Replace — remove local history, including messages missing from the transfer",
                    "Cancel",
                ])
                .default(0)
                .interact_opt()?
            {
                Some(0) => Some(Self::Update),
                Some(1) => Some(Self::Replace),
                _ => None,
            },
        )
    }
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

    pub(crate) async fn is_empty_history(&self) -> Result<bool> {
        Ok(query_scalar(
            "SELECT NOT (EXISTS(SELECT 1 FROM channels) OR EXISTS(SELECT 1 FROM messages)
                 OR EXISTS(SELECT 1 FROM names) OR EXISTS(SELECT 1 FROM metadata))",
        )
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn apply_history(
        &self,
        source: &Path,
        passphrase: &Passphrase,
        action: HistoryAction,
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
        println!("Local: {local} messages. Incoming: {incoming}. Local only: {only}.");
        recovery::snapshot(&mut tx).await?;
        let prompt = match action {
            HistoryAction::Update => {
                merge::update(&mut tx).await?;
                "Update local history and keep one encrypted recovery point?"
            }
            HistoryAction::Replace => {
                raw_sql(
                    "DELETE FROM main.messages; DELETE FROM main.channels; DELETE FROM main.names;
                    INSERT INTO main.channels SELECT * FROM incoming.channels;
                    INSERT INTO main.names SELECT * FROM incoming.names;
                    INSERT INTO main.messages SELECT * FROM incoming.messages;",
                )
                .execute(&mut *tx)
                .await?;
                "Replace all local history with the transferred history? Local-only messages will be lost."
            }
        };
        verify(&mut tx).await?;
        let resulting: i64 = query_scalar("SELECT count(*) FROM main.messages")
            .fetch_one(&mut *tx)
            .await?;
        println!("Result: {resulting} message rows. Changes have not been committed.");
        println!("Continuing replaces any previous recovery point. Your phone is not affected.");
        let confirmed = Confirm::new()
            .with_prompt(prompt)
            .default(false)
            .interact()?;
        if confirmed {
            tx.commit().await?;
            println!("History saved. Use gurk --rollback to restore the previous local history.");
        } else {
            tx.rollback().await?;
            println!("Cancelled. Local history unchanged.");
        }
        db.close().await?;
        Ok(confirmed)
    }

    pub async fn rollback_history(path: &Path, passphrase: &Passphrase) -> Result<()> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .pragma("key", passphrase.sqlite_pragma_key().to_string());
        let mut db = SqliteConnection::connect_with(&options).await?;
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        recovery::restore(&mut tx).await?;
        verify(&mut tx).await?;
        println!("All subsequent local changes will be lost. Your phone is not affected.");
        if Confirm::new()
            .with_prompt("Restore the exact previous history?")
            .default(false)
            .interact()?
        {
            tx.commit().await?;
            println!("Previous history restored. Start gurk normally.");
        } else {
            tx.rollback().await?;
            println!("Cancelled. Local history unchanged.");
        }
        db.close().await?;
        Ok(())
    }
}
