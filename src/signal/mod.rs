mod attachment;
pub(crate) mod history;
mod r#impl;
mod local_pool;
mod manager;
pub mod test;

use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, anyhow};
use futures_channel::oneshot;
use image::Luma;
use presage::{
    libsignal_service::configuration::SignalServers, manager::Registered,
    model::identity::OnNewIdentity, store::Store,
};
use presage_store_sqlite::SqliteStore;
use qrcode::render::unicode::Dense1x2;
use tracing::error;
use url::Url;

use crate::{
    config::{Config, GURK_DB_NAME, SIGNAL_DB_NAME},
    passphrase::Passphrase,
    storage::{HistoryAction, SqliteStorage},
    ui,
};

use self::r#impl::PresageManager;
pub use self::local_pool::LocalPool;
pub use self::manager::{Attachment, Recipient, ResolvedGroup, SignalManager};

pub(crate) type Manager = presage::Manager<SqliteStore, Registered>;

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
    let current = match Manager::load_registered(store.clone()).await {
        Ok(manager) => {
            // On upgrade, only the existing registration can identify the old database.
            storage
                .bind_account(manager.registration_data().service_ids.aci)
                .await?;
            Some(manager)
        }
        Err(presage::Error::NotYetRegisteredError) => None,
        Err(error) => return Err(error).context("cannot load Signal registration"),
    };
    let manager = match current {
        Some(manager) if mode != LinkMode::Relink => {
            if mode == LinkMode::History {
                transfer(config, passphrase, storage, &manager).await?;
            }
            manager
        }
        _ => {
            if let Some(owner) = storage.account().await? {
                store.close().await?;
                anyhow::ensure!(
                    mode != LinkMode::History,
                    "relink this account before importing history"
                );
                relink(config, passphrase, owner).await?
            } else {
                anyhow::ensure!(
                    storage.is_empty_history().await?,
                    "cannot verify the account for existing history; restore the original Signal registration or use a new --data-dir"
                );
                let history = mode == LinkMode::History
                    || (mode == LinkMode::Normal && ui::history::offer_transfer()?);
                let kind = if history {
                    LinkKind::WithHistory
                } else {
                    LinkKind::Plain
                };
                let manager = link(config, store, kind).await?;
                storage
                    .bind_account(manager.registration_data().service_ids.aci)
                    .await?;
                if history {
                    crate::history::receive(&manager, storage).await?;
                }
                manager
            }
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

async fn relink(
    config: &Config,
    passphrase: &Passphrase,
    owner: uuid::Uuid,
) -> anyhow::Result<Manager> {
    // Presage clears registration before it displays the QR code. Never link in the active store.
    let temp = tempfile::tempdir_in(&config.data_dir)?;
    let staged = temp.path().join(SIGNAL_DB_NAME);
    let store = open_store(&staged, passphrase).await?;
    let device = link(config, store, LinkKind::Plain).await?;
    if device.registration_data().service_ids.aci != owner {
        if !matches!(
            tokio::time::timeout(Duration::from_secs(15), device.unlink_self()).await,
            Ok(Ok(()))
        ) {
            eprintln!("Remove the new Gurk device from Linked Devices on the other phone.");
        }
        device.store().close().await?;
        anyhow::bail!("different Signal account; kept the previous registration");
    }
    device.store().close().await?;
    let verified = Manager::load_registered(open_store(&staged, passphrase).await?).await?;
    verified.store().close().await?;
    anyhow::ensure!(
        verified.registration_data().service_ids.aci == owner,
        "invalid staged registration"
    );

    // Both pools have closed under the data directory lock. Never pair a new database
    // with an old WAL, or leave uncheckpointed pages behind in the staging directory.
    let active = config.signal_db_path();
    for path in [&active, &staged] {
        anyhow::ensure!(
            path.symlink_metadata()?.is_file(),
            "expected a regular Signal database"
        );
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = path.as_os_str().to_owned();
            sidecar.push(suffix);
            anyhow::ensure!(
                !Path::new(&sidecar).try_exists()?,
                "Signal database still in use; cannot relink"
            );
        }
    }
    std::fs::rename(&staged, &active).context("cannot activate the new registration")?;
    std::fs::File::open(&config.data_dir)?.sync_all()?;
    Ok(Manager::load_registered(open_store(&active, passphrase).await?).await?)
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
    let dir = temp.path().canonicalize()?;
    let path = dir.join(GURK_DB_NAME);
    let url = Url::from_file_path(&path).map_err(|_| anyhow!("invalid staging path"))?;
    let incoming = SqliteStorage::open(&url, passphrase).await?;
    let store = open_store(&dir.join(SIGNAL_DB_NAME), passphrase).await?;
    println!("Link a temporary device. If interrupted, unlink only that device on your phone.");
    let device = link(config, store, LinkKind::TemporaryTransfer).await?;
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
    if !matches!(
        tokio::time::timeout(Duration::from_secs(15), device.unlink_self()).await,
        Ok(Ok(()))
    ) {
        eprintln!("Remove the temporary transfer device from Linked Devices on your phone.");
    }
    device.store().close().await?;
    incoming.close().await;
    if result? {
        ui::history::apply_history(storage, &path, passphrase, action).await?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LinkKind {
    Plain,
    WithHistory,
    TemporaryTransfer,
}

async fn link(config: &Config, store: SqliteStore, kind: LinkKind) -> anyhow::Result<Manager> {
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
    let device_name = if kind == LinkKind::TemporaryTransfer {
        format!("{device_name} (temporary transfer)")
    } else {
        device_name
    };
    println!("Linking {device_name}…");

    let (tx, rx) = oneshot::channel();

    let link_task = async move {
        presage::Manager::link_secondary_device(store, SignalServers::Production, device_name, tx)
            .await
            .map_err(anyhow::Error::from)
    };

    let tempdir = tempfile::tempdir().context("failed to create tempdir")?;
    let path = tempdir.path().join("qrcode.png");
    let qrcode_task = gen_qr_code(rx, &path, kind != LinkKind::Plain);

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

    let image = qr.render::<Luma<u8>>().build();
    if let Err(error) = image.save(&path) {
        error!(%error, "failed to generate PNG QR code");
    } else {
        println!("QR code saved to {}", path.display());
    }

    let text = qr
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .build();
    println!("{text}");

    Ok(())
}
