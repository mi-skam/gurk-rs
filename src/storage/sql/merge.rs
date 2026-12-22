use anyhow::{Context, Result, bail};
use dialoguer::Select;
use futures::TryStreamExt;
use sqlx::{SqliteConnection, query, query_as, query_scalar};
use uuid::Uuid;

use super::encoding::BlobData;

pub(super) async fn update(db: &mut SqliteConnection) -> Result<()> {
    let chats = query(
        "INSERT INTO main.channels SELECT * FROM incoming.channels WHERE true
         ON CONFLICT(id) DO NOTHING",
    )
    .execute(&mut *db)
    .await?
    .rows_affected();
    let names = query(
        "INSERT INTO main.names SELECT * FROM incoming.names WHERE true
         ON CONFLICT(id) DO NOTHING",
    )
    .execute(&mut *db)
    .await?
    .rows_affected();

    let conflicts = plan(db).await?;
    if !conflicts.is_empty() {
        resolve(db, &conflicts).await?;
    }

    // Text-only transfers omit attachments and formatting, even for unchanged messages.
    let changed = query(
        "INSERT INTO main.messages (channel_id, arrived_at, from_id, message, quote, receipt,
             body_ranges, attachments, reactions, edit, edited, deleted, link_previews)
         SELECT i.channel_id, i.arrived_at, i.from_id, CASE WHEN NOT i.deleted THEN i.message END,
                p.quote, i.receipt, CASE WHEN NOT i.deleted THEN i.body_ranges END,
                CASE WHEN NOT i.deleted THEN i.attachments END,
                CASE WHEN NOT i.deleted THEN i.reactions END, i.edit, i.edited, i.deleted,
                CASE WHEN NOT i.deleted THEN i.link_previews END
         FROM temp.merge_plan p JOIN incoming.messages i ON i.rowid = p.id
         LEFT JOIN temp.merge_plan root ON root.id = p.original
         WHERE p.take AND root.take IS NOT false
         ON CONFLICT(channel_id, arrived_at) DO UPDATE SET
             message = excluded.message, quote = excluded.quote, reactions = excluded.reactions,
             edited = excluded.edited, deleted = excluded.deleted,
             attachments = CASE WHEN excluded.deleted THEN NULL
                 WHEN IFNULL(excluded.attachments, X'00') != X'00' THEN excluded.attachments
                 ELSE messages.attachments END,
             body_ranges = CASE WHEN NOT excluded.deleted AND messages.message IS excluded.message
                 AND IFNULL(excluded.body_ranges, X'00') = X'00' THEN messages.body_ranges
                 ELSE excluded.body_ranges END,
             link_previews = CASE WHEN NOT excluded.deleted AND messages.message IS excluded.message
                 AND IFNULL(excluded.link_previews, X'00') = X'00' THEN messages.link_previews
                 ELSE excluded.link_previews END",
    )
    .execute(&mut *db)
    .await?
    .rows_affected();
    // Deleted originals must not expose older bodies via the edit history.
    query(
        "DELETE FROM main.messages WHERE edit IS NOT NULL AND (channel_id, edit) IN (
             SELECT i.channel_id, i.arrived_at FROM temp.merge_plan p
             JOIN incoming.messages i ON i.rowid = p.id WHERE p.take AND i.deleted AND i.edit IS NULL
         )",
    )
    .execute(&mut *db)
    .await?;
    query("DROP TABLE temp.merge_plan").execute(db).await?;
    println!("Added {chats} chats and {names} names. Added or updated {changed} message rows.");
    Ok(())
}

async fn plan(db: &mut SqliteConnection) -> Result<Vec<i64>> {
    // NULL take means an unchanged duplicate or an unresolved conflict.
    query(
        "CREATE TEMP TABLE merge_plan (
             id INTEGER PRIMARY KEY, original INTEGER, local INTEGER, quote INTEGER, take BOOLEAN
         )",
    )
    .execute(&mut *db)
    .await?;
    // An edit can contain the entire original body without carrying its timer or deletion.
    // A quote resolves by timestamp alone, so never redirect it to a different sender.
    let eligible = query(
        "WITH eligible AS NOT MATERIALIZED (
             SELECT i.rowid AS id, i.channel_id, i.arrived_at, i.from_id, i.edit, i.deleted,
                    i.quote, m.rowid AS local, m.quote AS local_quote
             FROM incoming.messages i LEFT JOIN main.messages m USING (channel_id, arrived_at)
             WHERE i.expires_at IS NULL AND IFNULL(i.expire_timer, 0) = 0
               AND (m.from_id = i.from_id AND m.edit IS i.edit AND NOT m.deleted
                    AND m.expires_at IS NULL AND IFNULL(m.expire_timer, 0) = 0
                    OR (m.rowid IS NULL AND NOT EXISTS (
                        SELECT 1 FROM main.messages e
                        WHERE e.channel_id = i.channel_id AND e.edit = i.arrived_at
                    )))
         )
         INSERT INTO temp.merge_plan
         SELECT i.id,
                (SELECT r.id FROM eligible r
                 WHERE r.channel_id = i.channel_id AND r.arrived_at = i.edit
                   AND r.edit IS NULL AND NOT r.deleted AND r.from_id = i.from_id) AS original,
                i.local,
                CASE WHEN NOT i.deleted AND (i.quote = i.local_quote OR EXISTS (
                    SELECT 1 FROM eligible q WHERE q.channel_id = i.channel_id
                        AND q.arrived_at = i.quote AND q.edit IS NULL AND NOT q.deleted
                )) THEN i.quote END,
                CASE WHEN i.local IS NULL THEN true END
         FROM eligible i
         WHERE i.edit IS NULL OR original IS NOT NULL",
    )
    .execute(&mut *db)
    .await?
    .rows_affected();

    let total: i64 = query_scalar("SELECT COUNT(*) FROM incoming.messages")
        .fetch_one(&mut *db)
        .await?;
    let conflicts = conflicts(db).await?;
    println!(
        "{} message conflicts, {} protected or unsafe rows skipped.",
        conflicts.len(),
        u64::try_from(total)? - eligible
    );
    Ok(conflicts)
}

type Reactions = Option<BlobData<Vec<(Uuid, String)>>>;

async fn conflicts(db: &mut SqliteConnection) -> Result<Vec<i64>> {
    // Postcard encodes an empty vector as 00. Reaction order varies across devices.
    let mut rows = query_as::<_, (i64, bool, Reactions, Reactions)>(
        "SELECT p.id, i.deleted OR i.message IS NOT m.message OR p.quote IS NOT m.quote
                OR i.edited != m.edited
                OR (IFNULL(i.attachments, X'00') != X'00' AND i.attachments IS NOT m.attachments)
                OR (IFNULL(i.body_ranges, X'00') != X'00' AND i.body_ranges IS NOT m.body_ranges)
                OR (IFNULL(i.link_previews, X'00') != X'00'
                    AND i.link_previews IS NOT m.link_previews) AS changed,
                i.reactions, m.reactions
         FROM temp.merge_plan p JOIN incoming.messages i ON i.rowid = p.id
         JOIN main.messages m ON m.rowid = p.local
         WHERE changed OR IFNULL(i.reactions, X'00') != IFNULL(m.reactions, X'00')
         ORDER BY p.original IS NOT NULL, p.id",
    )
    .fetch(db);
    let sorted = |r: Reactions| {
        let mut items = r.map(BlobData::into_inner).unwrap_or_default();
        items.sort_unstable();
        items
    };
    let mut ids = Vec::new();
    while let Some((id, changed, incoming, local)) = rows.try_next().await? {
        if changed || sorted(incoming) != sorted(local) {
            ids.push(id);
        }
    }
    Ok(ids)
}

async fn resolve(db: &mut SqliteConnection, ids: &[i64]) -> Result<()> {
    let mode = Select::new()
        .with_prompt("Resolve message conflicts")
        .items([
            "Keep all local",
            "Use all incoming",
            "Review individually",
            "Cancel",
        ])
        .default(0)
        .interact_opt()?;
    for (index, &id) in ids.iter().enumerate() {
        let take = match mode {
            Some(0) => false,
            Some(1) => true,
            Some(2) => review(db, id, index + 1, ids.len()).await?,
            _ => bail!("History update cancelled"),
        };
        query("UPDATE temp.merge_plan SET take = ? WHERE id = ?")
            .bind(take)
            .bind(id)
            .execute(&mut *db)
            .await?;
    }
    Ok(())
}

const CHAT_PREVIEW: usize = 32;
const BODY_PREVIEW: usize = 80;

#[derive(sqlx::FromRow)]
struct Version {
    body: Option<String>,
    deleted: bool,
    edited: bool,
    quote: Option<i64>,
    reactions: Reactions,
    files: bool,
    ranges: bool,
    previews: bool,
}

impl Version {
    fn label(self, side: &str) -> String {
        if self.deleted {
            return format!("{side} [deleted]");
        }
        let body: String = self
            .body
            .as_deref()
            .unwrap_or_default()
            .escape_debug()
            .take(BODY_PREVIEW)
            .collect();
        let mut label = format!("{side} \"{body}\"");
        if self.edited {
            label.push_str(" [edited]");
        }
        if let Some(time) = self.quote {
            label.push_str(&format!(" [quotes {time}]"));
        }
        for (present, tag) in [
            (self.files, " [attachments]"),
            (self.ranges, " [formatting]"),
            (self.previews, " [link preview]"),
        ] {
            if present {
                label.push_str(tag);
            }
        }
        if let Some(BlobData(reactions)) = self.reactions
            && !reactions.is_empty()
        {
            let sample: String = reactions
                .iter()
                .take(5)
                .flat_map(|(_, r)| r.escape_debug())
                .take(24)
                .collect();
            label.push_str(&format!(" [reactions: {} {sample}]", reactions.len()));
        }
        label
    }
}

async fn review(db: &mut SqliteConnection, id: i64, n: usize, total: usize) -> Result<bool> {
    let (chat, time, edit, rejected): (String, i64, Option<i64>, bool) = query_as(
        "SELECT substr(c.name, 1, ?2), i.arrived_at, i.edit, root.take IS false
         FROM temp.merge_plan p JOIN incoming.messages i ON i.rowid = p.id
         JOIN main.channels c ON c.id = i.channel_id
         LEFT JOIN temp.merge_plan root ON root.id = p.original WHERE p.id = ?1",
    )
    .bind(id)
    .bind(CHAT_PREVIEW as i64)
    .fetch_one(&mut *db)
    .await?;
    if rejected {
        return Ok(false);
    }
    let chat: String = chat.escape_debug().take(CHAT_PREVIEW).collect();
    let kind = if edit.is_some() { "edit" } else { "message" };
    let mut versions = query_as::<_, Version>(
        "WITH versions AS (
             SELECT m.message, m.deleted, m.edited, m.quote, m.reactions, m.attachments,
                    m.body_ranges, m.link_previews, 0 AS side
             FROM temp.merge_plan p JOIN main.messages m ON m.rowid = p.local WHERE p.id = ?1
             UNION ALL
             SELECT i.message, i.deleted, i.edited, p.quote, i.reactions, i.attachments,
                    i.body_ranges, i.link_previews, 1 AS side
             FROM temp.merge_plan p JOIN incoming.messages i ON i.rowid = p.id WHERE p.id = ?1
         )
         SELECT substr(message, 1, ?2) AS body, deleted, edited, quote, reactions,
                IFNULL(attachments, X'00') != X'00' AS files,
                IFNULL(body_ranges, X'00') != X'00' AS ranges,
                IFNULL(link_previews, X'00') != X'00' AS previews
         FROM versions ORDER BY side",
    )
    .bind(id)
    .bind(BODY_PREVIEW as i64)
    .fetch(db);
    let mut choices = Vec::new();
    for side in ["Local", "Incoming"] {
        let version = versions
            .try_next()
            .await?
            .context("missing conflict version")?;
        choices.push(version.label(side));
    }
    choices.push("Cancel update".into());
    match Select::new()
        .with_prompt(format!("Conflict {n} of {total} in {chat}, {kind} {time}"))
        .items(choices)
        .default(0)
        .report(false)
        .interact_opt()?
    {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => bail!("History update cancelled"),
    }
}
