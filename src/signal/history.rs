use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures::io::AsyncReadExt;
use presage::libsignal_service::{
    prelude::{AttachmentIdentifier, ServiceError},
    push_service::PushService,
};
use presage::manager::TransferArchive;
use presage::proto::AttachmentPointer;
use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt;

use super::Manager;

const MAX_ARCHIVE_MIB: u64 = 512;
const MAX_ARCHIVE: u64 = MAX_ARCHIVE_MIB * 1024 * 1024;
const MAX_RETRIES: u32 = 4;

pub(crate) async fn download(manager: &Manager) -> Result<Option<NamedTempFile>> {
    tokio::time::timeout(Duration::from_secs(3600), fetch(manager))
        .await
        .context("history download timed out")?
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

async fn fetch(manager: &Manager) -> Result<Option<NamedTempFile>> {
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
        let archive = NamedTempFile::new()?;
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
