mod mapping;

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures::io::{AsyncRead, AsyncReadExt};
use libsignal_account_keys::BackupKey;
use libsignal_message_backup::{
    backup::{CompletedBackup, PartialBackup, Purpose, ValidateOnly},
    frame::{FileReaderFactory, FramesReader, VerifyHmac},
    key::MessageBackupKey,
    parse::VarintDelimitedReader,
    proto::backup::{BackupInfo, Frame},
};
use presage::libsignal_service::{
    prelude::{AttachmentIdentifier, ServiceError},
    push_service::PushService,
};
use presage::manager::TransferArchive;
use presage::proto::AttachmentPointer;
use protobuf::Message as _;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::signal::Manager;
use crate::storage::SqliteStorage;
use mapping::{Mapper, Record};

const MAX_ARCHIVE_MIB: u64 = 512;
const MAX_ARCHIVE: u64 = MAX_ARCHIVE_MIB * 1024 * 1024;
const MAX_RETRIES: u32 = 4;
const MAX_FRAME: usize = 8 * 1024 * 1024;

pub(crate) async fn receive(manager: &Manager, storage: &SqliteStorage) -> Result<bool> {
    let registration = manager.registration_data();
    let Some(key) = registration.ephemeral_backup_key() else {
        println!("Phone linked without a history transfer. No messages imported.");
        return Ok(false);
    };
    let key: BackupKey = BackupKey(key);
    let id = key.derive_backup_id(&registration.service_ids.aci());
    let key = MessageBackupKey::derive(&key, &id, None);
    println!("Waiting for the phone to upload history…");
    let Some(archive) = tokio::time::timeout(Duration::from_secs(3600), download(manager))
        .await
        .context("history download timed out")??
    else {
        println!("Phone continued without uploading history.");
        return Ok(false);
    };
    println!("Checking and importing history…");
    let frames = FramesReader::new(
        &key,
        FileReaderFactory {
            path: archive.path(),
        },
    )
    .await
    .map_err(|_| anyhow::anyhow!("history archive authentication failed"))?;
    let stats = import(storage, registration.service_ids.aci, frames)
        .await
        .map_err(|_| {
            anyhow::anyhow!("history validation or database import failed; no history committed")
        })?;
    println!(
        "History: {} conversations, {} messages, {} skipped items.",
        stats.channels, stats.messages, stats.skipped
    );
    Ok(true)
}

fn transient(error: &ServiceError) -> bool {
    match error {
        ServiceError::Http(e) => {
            e.is_timeout()
                || e.is_connect()
                || e.is_body()
                || e.is_request()
                || e.status().is_some_and(|s| s.is_server_error())
        }
        ServiceError::UnhandledResponseCode { status, .. } => status.is_server_error(),
        ServiceError::Timeout { .. } | ServiceError::IO(_) => true,
        _ => false,
    }
}

async fn download(manager: &Manager) -> Result<Option<tempfile::NamedTempFile>> {
    let mut retries = 0;
    let pointer = loop {
        match manager.transfer_archive(Duration::from_secs(30)).await {
            Ok(None) => tokio::time::sleep(Duration::from_secs(1)).await,
            Err(presage::Error::ServiceError(e)) if transient(&e) => backoff(&mut retries).await?,
            Err(_) => bail!("history transfer request failed"),
            Ok(Some(TransferArchive::ContinueWithoutUpload)) => return Ok(None),
            Ok(Some(TransferArchive::RelinkRequested)) => {
                bail!("phone requested a new link; start again with --link-history")
            }
            Ok(Some(TransferArchive::Uploaded { cdn, key })) => {
                ensure!(
                    (1..=64).contains(&key.len())
                        && key
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
                    "invalid history archive location"
                );
                break AttachmentPointer {
                    cdn_number: Some(cdn),
                    attachment_identifier: Some(AttachmentIdentifier::CdnKey(key)),
                    ..Default::default()
                };
            }
        }
    };
    // The CDN must not receive the linked device's credentials.
    let mut cdn = PushService::new(
        manager.registration_data().signal_servers,
        None,
        concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")),
    );
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let mut download = match cdn.get_attachment(&pointer).await {
            Ok(download) => download,
            Err(e) if transient(&e) => {
                backoff(&mut retries).await?;
                continue;
            }
            Err(_) => bail!("history download failed"),
        };
        ensure!(
            download.content_length.is_none_or(|n| n <= MAX_ARCHIVE),
            "history archive exceeds {MAX_ARCHIVE_MIB} MiB"
        );
        let archive = tempfile::NamedTempFile::new()?;
        let mut file = tokio::fs::File::from_std(archive.reopen()?);
        let mut size = 0;
        loop {
            match download.stream.read(&mut buffer).await {
                Ok(0) if download.content_length.is_none_or(|n| n == size) => {
                    file.flush().await?;
                    return Ok(Some(archive));
                }
                Ok(0) | Err(_) => {
                    backoff(&mut retries).await?;
                    break;
                }
                Ok(n) => {
                    size += n as u64;
                    ensure!(
                        size <= MAX_ARCHIVE,
                        "history archive exceeds {MAX_ARCHIVE_MIB} MiB"
                    );
                    file.write_all(&buffer[..n]).await?;
                }
            }
        }
    }
}

async fn backoff(retries: &mut u32) -> Result<()> {
    ensure!(
        *retries < MAX_RETRIES,
        "history transfer interrupted after {MAX_RETRIES} retries"
    );
    *retries += 1;
    tokio::time::sleep(Duration::from_secs(1 << *retries)).await;
    Ok(())
}

#[derive(Default)]
struct Stats {
    channels: usize,
    messages: usize,
    skipped: usize,
}

async fn import(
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
    tx: &mut crate::storage::HistoryTransaction<'_>,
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
