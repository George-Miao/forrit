//! Download module
//!
//! Download torrents

use std::sync::Arc;

use backon::Retryable;
use camino::Utf8PathBuf;
use forrit_config::{Config, DownloaderConfig, DownloaderType};
use forrit_core::model::{DownloadState, Job, WithId};
use futures::TryStreamExt;
use mongodb::bson::{doc, oid::ObjectId};
use ractor::{Actor, ActorCell};
use serde::Deserialize;
use tracing::warn;
use url::Url;

use crate::{
    db::{Collections, MongoResult, Storage, impl_resource},
    downloader::qbit::QbitActor,
    resolver,
    sourcer::EntryStorage,
    util::{Boom, retry_backoff},
};
pub const NAME: &str = "downloader";

mod qbit;

impl_resource!(Job, field(subscription_id, meta_id, entry_id, state, name),);

pub fn job_added(job_id: ObjectId) {
    ractor::registry::where_is(NAME.to_owned()).map(|sub| sub.send_message(Message::NewDownloadAdded(job_id)));
}

impl Storage<Job> {
    pub async fn get_by_entry(&self, entry_id: ObjectId) -> MongoResult<Vec<WithId<Job>>> {
        self.get
            .find(doc! { JobIdx::ENTRY_ID: entry_id })
            .await?
            .try_collect()
            .await
    }
}

enum Jobs {
    Startup,
    New(ObjectId),
    Missing(Vec<ObjectId>),
}

#[derive(Debug, Deserialize)]
struct DownloadEntry {
    title: String,
    torrent: Url,
    info_hash: Option<String>,
}

#[derive(Deserialize)]
struct StoredJob {
    #[serde(flatten)]
    download: Job,

    entry: Option<DownloadEntry>,
}

impl DownloadEntry {
    async fn prepare(self, download: &Job) -> Prepared {
        let meta = try { resolver::get_one(download.meta_id?).await? };
        let path = if let Some(meta) = &meta {
            download.get_path(meta)
        } else {
            self.title.as_str().into()
        };

        Prepared {
            torrent: self.torrent,
            path,
        }
    }
}

/// A prepared download job
#[derive(Debug)]
pub struct Prepared {
    torrent: Url,
    path: Utf8PathBuf,
}

#[derive(Debug, Clone)]
pub struct DownloadManager {
    jobs: Storage<Job>,
    entry: EntryStorage,
    config: Arc<DownloaderConfig>,
}

impl DownloadManager {
    fn new(db: &Collections, config: Arc<DownloaderConfig>) -> Self {
        Self {
            entry: db.entry.clone(),
            jobs: db.jobs.clone(),
            config,
        }
    }

    async fn load_jobs(&self, jobs: Jobs) -> MongoResult<Vec<WithId<StoredJob>>> {
        let pending = DownloadState::Pending.to_str();
        let downloading = DownloadState::Downloading.to_str();
        let filter = match jobs {
            Jobs::Startup => doc! { JobIdx::STATE: { "$in": [pending, downloading] } },
            Jobs::New(id) => doc! { "_id": id, JobIdx::STATE: pending },
            Jobs::Missing(ids) => doc! { "_id": { "$in": ids }, JobIdx::STATE: downloading },
        };

        // Load only the entry fields needed by the downloader, including for
        // jobs that share an entry. Keep orphaned jobs so we can reconcile them
        // too.
        (|| async {
            self.jobs
                .get
                .aggregate([
                    doc! { "$match": &filter },
                    doc! { "$lookup": {
                        "from": self.entry.get.name(),
                        "localField": JobIdx::ENTRY_ID,
                        "foreignField": "_id",
                        "pipeline": [{ "$project": { "_id": 0, "info_hash": 1, "title": 1, "torrent": 1 } }],
                        "as": "entry",
                    } },
                    doc! { "$unwind": { "path": "$entry", "preserveNullAndEmptyArrays": true } },
                ])
                .with_type::<WithId<StoredJob>>()
                .await?
                .try_collect()
                .await
        })
        .retry(retry_backoff())
        .notify(|error, delay| {
            warn!(%error, ?delay, "Failed to load download jobs, retrying");
        })
        .await
    }

    async fn update_state(&self, ids: &[ObjectId], state: DownloadState) -> MongoResult<()> {
        if ids.is_empty() {
            return Ok(());
        }

        (|| async {
            self.jobs
                .set
                .update_many(
                    doc! {
                        "_id": { "$in": ids },
                        JobIdx::STATE: { "$in": [DownloadState::Pending.to_str(), DownloadState::Downloading.to_str()] },
                    },
                    doc! { "$set": { JobIdx::STATE: state.to_str() } },
                )
                .await
        })
        .retry(retry_backoff())
        .notify(|error, delay| {
            warn!(%error, ?delay, count = ids.len(), "Failed to update download state, retrying");
        })
        .await?;
        Ok(())
    }
}

pub async fn start(db: &Collections, supervisor: ActorCell, config: &Config) -> ActorCell {
    let config = Arc::new(config.downloader.clone());
    let manager = DownloadManager::new(db, config.clone());

    match &config.ty {
        DownloaderType::Disabled => {
            warn!("Downloader is disabled in the configuration");
            start_dummy(supervisor).await
        }
        DownloaderType::Transmission(_) => todo!("Transmission downloader is not yet implemented"),
        DownloaderType::Qbittorrent(qb_conf) => {
            let actor = QbitActor::new(Arc::new(qb_conf.clone()), manager);
            Actor::spawn_linked(Some(NAME.to_owned()), actor, (), supervisor)
                .await
                .boom("Failed to start qBittorrent downloader")
                .0
                .get_cell()
        }
    }
}

async fn start_dummy(supervisor: ActorCell) -> ActorCell {
    Actor::spawn_linked(Some(NAME.to_owned()), DummyDownloader {}, (), supervisor)
        .await
        .boom("Failed to spawn dummy downloader actor")
        .0
        .get_cell()
}

#[derive(Debug)]
pub enum Message {
    /// A new download job is added
    NewDownloadAdded(ObjectId),

    /// Periodically rename files
    Rename,

    /// Periodically check download status
    Check,
}

struct DummyDownloader;

impl Actor for DummyDownloader {
    type Arguments = ();
    type Msg = Message;
    type State = ();

    async fn pre_start(
        &self,
        _: ractor::ActorRef<Self::Msg>,
        _: Self::Arguments,
    ) -> Result<Self::State, ractor::ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _: ractor::ActorRef<Self::Msg>,
        message: Self::Msg,
        _: &mut Self::State,
    ) -> Result<(), ractor::ActorProcessingErr> {
        match message {
            Message::NewDownloadAdded(job_id) => {
                warn!(job_id=%job_id, "Downloader is disabled, cannot process new download job");
            }
            Message::Rename => {
                // No-op
            }
            Message::Check => {
                // No-op
            }
        }
        Ok(())
    }
}
