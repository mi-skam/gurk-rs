use anyhow::{Context, Result, ensure};
use futures::io::AsyncRead;
use libsignal_message_backup::{
    backup::{CompletedBackup, PartialBackup, Purpose, ValidateOnly},
    frame::VerifyHmac,
    parse::VarintDelimitedReader,
    proto::backup::{BackupInfo, Frame},
};
use protobuf::Message as _;
use uuid::Uuid;

use super::mapping::{Mapper, Record};
use crate::storage::{HistoryTransaction, SqliteStorage};

const MAX_FRAME: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Stats {
    pub(super) channels: usize,
    pub(super) messages: usize,
    pub(super) skipped: usize,
}

pub(super) async fn import(
    storage: &SqliteStorage,
    own_id: Uuid,
    frames: impl AsyncRead + VerifyHmac + Unpin,
) -> Result<Stats> {
    let mut tx = storage.begin_history().await?;
    let (stats, frames) = stage(&mut tx, own_id, frames).await?;
    frames.verify_hmac().await?;
    tx.commit().await?;
    Ok(stats)
}

async fn stage<R: AsyncRead + Unpin>(
    tx: &mut HistoryTransaction<'_>,
    own_id: Uuid,
    frames: R,
) -> Result<(Stats, R)> {
    let mut reader = VarintDelimitedReader::new(frames);
    let header = reader
        .read_next_with_max_len(64 * 1024)
        .await?
        .context("empty history")?;
    let info = BackupInfo::parse_from_bytes(&header)?;
    ensure!(info.version == 1, "unsupported backup version");
    let mut validator = PartialBackup::new_validator(info, Purpose::DeviceTransfer)?;
    let mut mapper = Mapper::new(own_id);
    let mut stats = Stats::default();
    let mut remaining = 2 * 1024 * 1024 * 1024_usize;
    let mut count = 0;
    while let Some(raw) = reader.read_next_with_max_len(MAX_FRAME).await? {
        count += 1;
        ensure!(count <= 5_000_000, "too many history records");
        remaining = remaining
            .checked_sub(raw.len())
            .context("expanded history too large")?;
        let frame = Frame::parse_from_bytes(&raw)?;
        // Backup.proto explicitly permits absent/unknown chat-item variants.
        if let Some(libsignal_message_backup::proto::backup::frame::Item::ChatItem(item)) =
            &frame.item
            && (item.item.is_none() || item.directionalDetails.is_none())
        {
            stats.skipped += 1;
            continue;
        }
        validator.add_frame(frame.clone())?;
        match mapper.push(frame)? {
            Some(Record::Channel(channel)) => {
                tx.insert_channel(&channel).await?;
                stats.channels += 1;
            }
            Some(Record::Message(id, message)) => {
                if tx.insert_message(id, &message).await? {
                    stats.messages += 1;
                } else {
                    stats.skipped += 1;
                }
            }
            Some(Record::Skipped) => stats.skipped += 1,
            None => (),
        }
    }
    let _: CompletedBackup<ValidateOnly> = validator.try_into()?;
    Ok((stats, reader.into_inner()))
}

/// Import a libsignal JSON fixture into a new, unencrypted database.
#[cfg(feature = "dev")]
pub async fn inspect_fixture(output: &std::path::Path) -> Result<()> {
    use std::fs::File;
    let frames = libsignal_message_backup::backup::convert_from_json(serde_json::from_reader(
        std::io::stdin().lock(),
    )?)?;
    let url = url::Url::from_file_path(output)
        .map_err(|_| anyhow::anyhow!("provide an absolute path"))?;
    File::create_new(output)?;
    let db = SqliteStorage::open_unencrypted(&url).await?;
    let mut tx = db.begin_history().await?;
    let (stats, _) = stage(
        &mut tx,
        Uuid::from_u128(1),
        futures::io::Cursor::new(frames),
    )
    .await?;
    tx.commit().await?;
    println!(
        "{} chats, {} messages, {} skipped",
        stats.channels, stats.messages, stats.skipped
    );
    Ok(())
}
