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
use tracing::error;
use url::Url;

use crate::{
    config::Config,
    passphrase::Passphrase,
    storage::{HistoryAction, SqliteStorage},
};
use presage::{manager::Registered, store::Store};

type Manager = presage::Manager<SqliteStore, Registered>;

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
    History,
}

pub async fn ensure_linked_device(
    mode: LinkMode,
    local_pool: LocalPool,
    config: &Config,
    passphrase: &Passphrase,
    storage: &SqliteStorage,
) -> anyhow::Result<Box<dyn SignalManager + Send>> {
    let store = open_store(&config.signal_db_path(), passphrase).await?;
    let manager = if mode == LinkMode::Relink {
        link(config, store, false, false).await?
    } else {
        match Manager::load_registered(store.clone()).await {
            Ok(manager) => {
                if mode == LinkMode::History {
                    transfer(config, passphrase, storage, &manager).await?;
                }
                manager
            }
            Err(presage::Error::NotYetRegisteredError) => {
                let empty = storage.is_empty_history().await?;
                anyhow::ensure!(
                    empty || mode != LinkMode::History,
                    "existing messages without a registration; cannot verify the account for import"
                );
                let history = mode == LinkMode::History || (empty && dialoguer::Confirm::new()
                    .with_prompt("Transfer message history from your phone? (No starts with empty history)")
                    .default(false).interact()?);
                let manager = link(config, store, history, false).await?;
                if history {
                    crate::history::receive(&manager, storage).await?;
                }
                manager
            }
            Err(error) => return Err(error).context("cannot load Signal registration"),
        }
    };
    Ok(Box::new(PresageManager::new(
        manager,
        config.data_dir.clone(),
        local_pool,
    )))
}

async fn open_store(path: &Path, passphrase: &Passphrase) -> anyhow::Result<SqliteStore> {
    let url = Url::from_file_path(path)
        .map_err(|_| anyhow!("failed to convert path '{}' to file url", path.display()))?;
    SqliteStore::open_with_passphrase(
        url.as_str(),
        Some(passphrase.as_ref()),
        OnNewIdentity::Trust,
    )
    .await
    .with_context(|| format!("failed to open signal storage at: {}", path.display()))
}

async fn transfer(
    config: &Config,
    passphrase: &Passphrase,
    storage: &SqliteStorage,
    current: &Manager,
) -> anyhow::Result<()> {
    let Some(action) = HistoryAction::choose()? else {
        return Ok(());
    };
    let temp = tempfile::tempdir_in(&config.data_dir)?;
    let path = temp.path().canonicalize()?.join("gurk.sqlite");
    let url = Url::from_file_path(&path).map_err(|_| anyhow!("invalid staging path"))?;
    let incoming = SqliteStorage::open(&url, passphrase).await?;
    let store = open_store(&temp.path().join("signal.sqlite"), passphrase).await?;
    println!(
        "Link a temporary device for this transfer. If interrupted, remove only the temporary device on your phone."
    );
    let device = link(config, store, true, true).await?;
    let same_account =
        device.registration_data().service_ids.aci == current.registration_data().service_ids.aci;
    anyhow::ensure!(
        !same_account || device.device_id() != current.device_id(),
        "Signal reused the active device ID. Check Linked Devices and relink Gurk before importing"
    );
    let result = if same_account {
        crate::history::receive(&device, &incoming).await
    } else {
        Err(anyhow!(
            "different Signal account; refusing to import history"
        ))
    };
    // Never unlink the existing registration, including on an aborted transfer.
    if !matches!(
        tokio::time::timeout(std::time::Duration::from_secs(15), device.unlink_self()).await,
        Ok(Ok(()))
    ) {
        eprintln!("Remove the temporary transfer device from Linked Devices on your phone.");
    }
    device.store().close().await?;
    incoming.close().await;
    if result? {
        storage.apply_history(&path, passphrase, action).await?;
    }
    Ok(())
}

async fn link(
    config: &Config,
    store: SqliteStore,
    history: bool,
    temporary: bool,
) -> anyhow::Result<Manager> {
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
    let device_name = if temporary {
        format!("{device_name} (temporary transfer)")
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
    let qrcode_task = gen_qr_code(rx, &path, history);

    let (manager, _) = tokio::try_join!(link_task, qrcode_task)?;
    drop(tempdir);
    Ok(manager)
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
