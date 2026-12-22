use std::path::Path;

use anyhow::{Result, bail};
use dialoguer::{Confirm, Select};

use crate::passphrase::Passphrase;
use crate::storage::{Conflict, HistoryAction, HistoryReview, Resolution, SqliteStorage, Version};

pub(crate) fn offer_transfer() -> Result<bool> {
    Ok(Confirm::new()
        .with_prompt("Transfer message history from your phone?")
        .default(false)
        .interact()?)
}

impl HistoryAction {
    pub fn choose() -> Result<Option<Self>> {
        let choice = Select::new()
            .with_prompt("How would you like to import your message history?")
            .items([
                "Update — keep local history and review conflicts",
                "Replace — discard local-only messages",
                "Cancel",
            ])
            .default(0)
            .interact_opt()?;
        Ok(match choice {
            Some(0) => Some(Self::Update),
            Some(1) => Some(Self::Replace),
            _ => None,
        })
    }
}

struct TerminalReview;

impl HistoryReview for TerminalReview {
    fn summary(&self, local: i64, incoming: i64, only: i64) {
        println!("Local: {local} messages. Incoming: {incoming}. Local only: {only}.");
    }

    fn use_incoming_timer(
        &self,
        chat: &str,
        local: Option<u32>,
        incoming: Option<u32>,
    ) -> Result<bool> {
        fn describe(timer: Option<u32>) -> String {
            match timer {
                Some(seconds) => format!("{seconds}s"),
                None => "off".into(),
            }
        }
        let chat: String = chat.escape_debug().take(80).collect();
        match Select::new()
            .with_prompt(format!("Disappearing messages in {chat}"))
            .items([
                format!("Keep local timer ({})", describe(local)),
                format!("Use incoming timer ({})", describe(incoming)),
                "Cancel update".into(),
            ])
            .default(0)
            .interact_opt()?
        {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => bail!("History update cancelled"),
        }
    }

    fn conflicts(&self, count: usize, skipped: u64) -> Result<Resolution> {
        println!("{count} message conflicts, {skipped} protected or unsafe rows skipped.");
        if count == 0 {
            return Ok(Resolution::Keep);
        }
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
        match mode {
            Some(0) => Ok(Resolution::Keep),
            Some(1) => Ok(Resolution::Take),
            Some(2) => Ok(Resolution::Review),
            _ => bail!("History update cancelled"),
        }
    }

    fn review(&self, n: usize, total: usize, conflict: Conflict) -> Result<bool> {
        let Conflict {
            chat,
            time,
            edit,
            local,
            incoming,
        } = conflict;
        let chat: String = chat.escape_debug().take(Version::CHAT_LIMIT).collect();
        let kind = if edit { "edit" } else { "message" };
        let choices = [
            label(local, "Local"),
            label(incoming, "Incoming"),
            "Cancel update".into(),
        ];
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

    fn updated(&self, chats: u64, names: u64, changed: u64) {
        println!("Added {chats} chats and {names} names. Added or updated {changed} message rows.");
    }

    fn confirm(&self, action: HistoryAction, resulting: i64) -> Result<bool> {
        let prompt = match action {
            HistoryAction::Update => "Update local history and keep one encrypted recovery point?",
            HistoryAction::Replace => {
                "Replace all local history? Local-only messages will be lost."
            }
        };
        println!("After import: {resulting} message rows.");
        println!("This replaces any previous recovery point. Your phone is unaffected.");
        Ok(Confirm::new()
            .with_prompt(prompt)
            .default(false)
            .interact()?)
    }
}

fn label(version: Version, side: &str) -> String {
    if version.deleted {
        return format!("{side} [deleted]");
    }
    let body: String = version
        .body
        .as_deref()
        .unwrap_or_default()
        .escape_debug()
        .take(Version::BODY_LIMIT)
        .collect();
    let mut label = format!("{side} \"{body}\"");
    if version.edited {
        label.push_str(" [edited]");
    }
    if let Some(time) = version.quote {
        label.push_str(&format!(" [quotes {time}]"));
    }
    for (present, tag) in [
        (version.files, " [attachments]"),
        (version.ranges, " [formatting]"),
        (version.previews, " [link preview]"),
    ] {
        if present {
            label.push_str(tag);
        }
    }
    let reactions = version.reactions();
    if !reactions.is_empty() {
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

pub async fn apply_history(
    storage: &SqliteStorage,
    source: &Path,
    passphrase: &Passphrase,
    action: HistoryAction,
) -> Result<bool> {
    let saved = storage
        .apply_history(source, passphrase, action, &TerminalReview)
        .await?;
    if saved {
        println!("History saved. To undo, run gurk --rollback.");
    } else {
        println!("Cancelled. Local history unchanged.");
    }
    Ok(saved)
}

pub async fn rollback_history(path: &Path, passphrase: &Passphrase) -> Result<()> {
    let restored = SqliteStorage::rollback_history(path, passphrase, || {
        println!("All subsequent local changes will be lost. Your phone is not affected.");
        Ok(Confirm::new()
            .with_prompt("Restore the previous local history?")
            .default(false)
            .interact()?)
    })
    .await?;
    if restored {
        println!("Previous history restored. Start gurk normally.");
    } else {
        println!("Cancelled. Local history unchanged.");
    }
    Ok(())
}
