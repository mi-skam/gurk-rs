mod attachment;
mod r#impl;
mod local_pool;
mod manager;
pub mod test;

use std::path::Path;

use anyhow::{Context as _, anyhow};
use futures_channel::oneshot;
use image::Luma;
use presage::{libsignal_service::configuration::SignalServers, model::identity::OnNewIdentity};
use presage_store_sqlite::SqliteStore;
use qrcode::render::unicode::Dense1x2;
use tracing::{error, info};
use url::Url;

use crate::{config::Config, passphrase::Passphrase};

use self::r#impl::PresageManager;
pub use self::local_pool::LocalPool;
pub use self::manager::{Attachment, Recipient, ResolvedGroup, SignalManager};

// TODO: these should be either re-exported from presage/libsignal-service
const PROFILE_KEY_LEN: usize = 32;
const GROUP_MASTER_KEY_LEN: usize = 32;
const GROUP_IDENTIFIER_LEN: usize = 32;

pub type ProfileKeyBytes = [u8; PROFILE_KEY_LEN];
pub type GroupMasterKeyBytes = [u8; GROUP_MASTER_KEY_LEN];
pub type GroupIdentifierBytes = [u8; GROUP_IDENTIFIER_LEN];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LinkMode {
    Normal,
    Relink,
    NewHistory,
    ExistingHistory,
}

pub async fn ensure_linked_device(
    mode: LinkMode,
    local_pool: LocalPool,
    config: &Config,
    passphrase: &Passphrase,
    storage: &crate::storage::SqliteStorage,
) -> anyhow::Result<Box<dyn SignalManager + Send>> {
    let path = config.signal_db_path();
    info!(path =% path.display(), "opening signal storage");
    let url = Url::from_file_path(&path)
        .map_err(|_| anyhow!("failed to convert path '{}' to file url", path.display()))?;
    let store = SqliteStore::open_with_passphrase(
        url.as_str(),
        Some(passphrase.as_ref()),
        OnNewIdentity::Trust,
    )
    .await
    .with_context(|| format!("failed to open signal storage at: {}", path.display()))?;

    match mode {
        LinkMode::NewHistory => relink_device(local_pool, config, store, Some(storage)).await,
        LinkMode::Relink => relink_device(local_pool, config, store, None).await,
        LinkMode::Normal | LinkMode::ExistingHistory => {
            match presage::Manager::load_registered(store.clone()).await {
                Ok(manager) => Ok(Box::new(PresageManager::new(
                    manager,
                    config.data_dir.clone(),
                    local_pool,
                ))),
                Err(presage::Error::NotYetRegisteredError) if mode == LinkMode::Normal => {
                    relink_device(local_pool, config, store, None).await
                }
                Err(error) if mode == LinkMode::ExistingHistory => {
                    Err(error).context("cannot reopen the linked history device")
                }
                Err(error) => Err(error).context(
                    "error loading manager. Try again later or run with --relink to force relink",
                ),
            }
        }
    }
}

async fn relink_device(
    local_pool: LocalPool,
    config: &Config,
    store: SqliteStore,
    history: Option<&crate::storage::SqliteStorage>,
) -> anyhow::Result<Box<dyn SignalManager + Send>> {
    // explicit relink => link device
    let device_name = config
        .device_name
        .clone()
        .map(String::from)
        .unwrap_or_else(|| {
            let at_hostname = hostname::get()
                .ok()
                .and_then(|hostname| {
                    hostname
                        .to_string_lossy()
                        .split('.')
                        .find(|s| !s.is_empty())
                        .map(|s| format!("@{s}"))
                })
                .unwrap_or_default();
            format!("gurk{at_hostname}")
        });
    let device_name = if history.is_some() {
        format!("{device_name} (history)")
    } else {
        device_name
    };
    println!("Linking new device with device name: {device_name}");

    let (tx, rx) = oneshot::channel();

    let link_task = async move {
        presage::Manager::link_secondary_device(
            store,
            SignalServers::Production,
            device_name.clone(),
            tx,
        )
        .await
        .map_err(anyhow::Error::from)
    };

    let tempdir = tempfile::tempdir().context("failed to create tempdir")?;
    let path = tempdir.path().join("qrcode.png");
    let qrcode_task = gen_qr_code(rx, &path, history.is_some());

    let (manager, _) = tokio::try_join!(link_task, qrcode_task)?;
    drop(tempdir);
    if let Some(storage) = history {
        crate::history::receive(&manager, storage).await?;
    }

    Ok(Box::new(PresageManager::new(
        manager,
        config.data_dir.clone(),
        local_pool,
    )))
}

async fn gen_qr_code(rx: oneshot::Receiver<Url>, path: &Path, history: bool) -> anyhow::Result<()> {
    let mut url = rx.await.map_err(|e| anyhow!("error linking device {e}"))?;

    if history {
        url.query_pairs_mut().append_pair("capabilities", "backup5");
        println!("Choose Transfer Message History on your phone when linking.");
    }
    let qr = qrcode::QrCode::new(url.to_string())?;

    // Save QR code as PNG
    let image = qr.render::<Luma<u8>>().build();
    if let Err(error) = image.save(&path) {
        error!(%error, "failed to generate PNG QR code");
    } else {
        println!("QR code saved to {}", path.display());
    }

    // Print QR code as text
    let text = qr
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .build();
    println!("{text}");

    Ok(())
}
