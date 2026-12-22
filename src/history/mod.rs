mod archive;
mod mapping;

use anyhow::{Result, anyhow};
use libsignal_account_keys::BackupKey;
use libsignal_message_backup::{
    frame::{FileReaderFactory, FramesReader},
    key::MessageBackupKey,
};

use crate::signal::{Manager, history::download};
use crate::storage::SqliteStorage;

#[cfg(feature = "dev")]
pub use archive::inspect_fixture;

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
    let Some(archive) = download(manager).await? else {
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
    .map_err(|_| anyhow!("history archive authentication failed"))?;
    let stats = archive::import(storage, registration.service_ids.aci, frames)
        .await
        .map_err(|_| {
            anyhow!("history validation or database import failed; no history committed")
        })?;
    println!(
        "History: {} conversations, {} messages, {} skipped items.",
        stats.channels, stats.messages, stats.skipped
    );
    Ok(true)
}
