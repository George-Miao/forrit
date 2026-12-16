use std::collections::HashSet;

use forrit_config::Config;
use forrit_core::model::{
    Download, DownloadState, EntryBase, Job, PartialEntry, SubscribeGroups, Subscription, WithId,
};
use futures::{Stream, TryStreamExt, future::ready, stream};
use mongodb::bson::{doc, oid::ObjectId};
use ractor::{Actor, ActorCell, ActorProcessingErr};
use regex::{Regex, RegexSet};
use tracing::{debug, info, warn};

mod api;
pub use api::dispatcher_api;

use crate::{
    ACTOR_ERR, RECV_ERR, SEND_ERR,
    db::{Collections, CrudHandler, MongoResult, Storage},
    downloader::{self, JobIdx},
    resolver::MetaStorage,
    sourcer::{BsonEntryIdx, EntryStorage},
    util::{ActorCellExt, Boom},
};

const REFRESH_BATCH_SIZE: usize = 64;

fn actor() -> ActorCell {
    ractor::registry::where_is(SubscriptionActor::NAME.to_owned()).expect(ACTOR_ERR)
}

fn is_globally_excluded(filters: &RegexSet, title: &str) -> bool {
    filters.is_match(title)
}

/// Manually trigger a download job for an entry
pub async fn download_entry(entry: WithId<PartialEntry>) -> WithId<Job> {
    actor()
        .call(|port| Message::DownloadEntry { entry, port }, None)
        .await
        .expect(SEND_ERR)
        .expect(RECV_ERR)
}

pub(crate) fn new_entry(entry: WithId<PartialEntry>, notify: bool) {
    actor()
        .send_message(Message::NewEntry { entry, notify })
        .expect(SEND_ERR);
}

pub fn refresh_subscription(meta_id: ObjectId) {
    actor()
        .send_message(Message::RefreshSubscription { meta_id })
        .expect(SEND_ERR);
}

pub async fn start(db: &Collections, supervisor: ActorCell, config: &Config) -> ActorCell {
    let global_exclude =
        RegexSet::new(&config.subscription.exclude).expect("Invalid global subscription exclude filter");
    Actor::spawn_linked(
        Some(SubscriptionActor::NAME.to_owned()),
        SubscriptionActor {
            meta: db.meta.clone(),
            entry: db.entry.clone(),
            job: db.jobs.clone(),
            notifier: db.notifier.clone(),
            global_exclude,
        },
        (),
        supervisor,
    )
    .await
    .boom("Failed to spawn subscription actor")
    .0
    .get_cell()
}

#[derive(Debug)]
pub enum Message {
    NewEntry {
        entry: WithId<PartialEntry>,
        notify: bool,
    },
    RefreshSubscription {
        meta_id: ObjectId,
    },
    DownloadEntry {
        entry: WithId<PartialEntry>,
        port: ractor::RpcReplyPort<WithId<Job>>,
    },
}

#[derive(Debug, Clone)]
struct SubscriptionActor {
    meta: MetaStorage,
    entry: EntryStorage,
    job: Storage<Job>,
    global_exclude: RegexSet,
    notifier: crate::notifier::Notifier,
}

/// A failed job permits a retry only when it is the newest job for that entry.
async fn covered_entries(jobs: &Storage<Job>, ids: impl Iterator<Item = ObjectId>) -> MongoResult<HashSet<ObjectId>> {
    #[derive(serde::Deserialize)]
    struct LatestJob {
        #[serde(rename = "_id")]
        entry_id: ObjectId,
        state: DownloadState,
    }

    jobs.get
        .aggregate([
            doc! { "$match": { JobIdx::ENTRY_ID: { "$in": ids.collect::<Vec<_>>() } } },
            doc! { "$sort": { "_id": -1 } },
            doc! { "$group": { "_id": "$entry_id", "state": { "$first": "$state" } } },
        ])
        .with_type::<LatestJob>()
        .await?
        .try_filter(|job| ready(job.state.not_error()))
        .map_ok(|job| job.entry_id)
        .try_collect()
        .await
}

impl SubscriptionActor {
    pub const NAME: &'static str = "subscription";

    fn sub_wants_entry(&self, sub: &Subscription, entry: &EntryBase) -> bool {
        if is_globally_excluded(&self.global_exclude, &entry.title) {
            debug!(?entry.title, "Entry matches a global exclude filter");
            return false;
        }

        if let SubscribeGroups::Groups(vec) = &sub.groups
            && let Some(g) = &entry.group
            && !vec.contains(g)
        {
            return false;
        };

        if sub.min_size.is_some_and(|min| entry.size < min) || sub.max_size.is_some_and(|max| entry.size > max) {
            return false;
        }
        if let Some(include) = &sub.include {
            let Ok(regex) = Regex::new(include) else {
                warn!(pattern = include, "Ignoring subscription with invalid include regex");
                return false;
            };
            if !regex.is_match(&entry.title) {
                debug!(?entry.title, pattern = include, "Entry does not match include regex");
                return false;
            }
        }
        if let Some(exclude) = &sub.exclude {
            let Ok(regex) = Regex::new(exclude) else {
                warn!(pattern = exclude, "Ignoring subscription with invalid exclude regex");
                return false;
            };
            if regex.is_match(&entry.title) {
                debug!(?entry.title, pattern = exclude, "Entry matches exclude regex");
                return false;
            }
        }

        true
    }

    /// Filter before looking up jobs so excluded releases never enter a batch.
    async fn find_subscribed<'a>(
        &'a self,
        meta_id: ObjectId,
        sub: &'a Subscription,
    ) -> MongoResult<impl Stream<Item = MongoResult<WithId<PartialEntry>>> + 'a> {
        let entries = self.entry.get.find(doc! { BsonEntryIdx::META_ID: meta_id }).await?;
        Ok(entries
            .try_filter(move |entry| ready(self.sub_wants_entry(sub, entry)))
            .try_chunks(REFRESH_BATCH_SIZE)
            .map_err(|error| error.1)
            .and_then(move |batch| async move {
                let covered = covered_entries(&self.job, batch.iter().map(|entry| entry.id)).await?;
                let wanted = batch.into_iter().filter(move |entry| !covered.contains(&entry.id));
                Ok(stream::iter(wanted.map(Ok)))
            })
            .try_flatten())
    }

    async fn refresh_subscription(&self, meta_id: ObjectId) -> Result<(), ActorProcessingErr> {
        let Some(sub) = self
            .meta
            .get(meta_id)
            .await
            .expect("db error")
            .and_then(|x| x.inner.subscription)
        else {
            warn!(%meta_id, "Subscription not found when refreshing subscription");
            return Ok(());
        };
        self.find_subscribed(meta_id, &sub)
            .await?
            .map_err(ActorProcessingErr::from)
            .try_for_each_concurrent(REFRESH_BATCH_SIZE, |entry| async {
                self.download_one(entry, Some(&sub)).await?;
                Ok(())
            })
            .await
    }

    async fn download_one(
        &self,
        entry: WithId<PartialEntry>,
        sub: Option<&Subscription>,
    ) -> Result<WithId<Job>, ActorProcessingErr> {
        let (subscription_id, directory_override) = sub
            .map(|sub| (entry.meta_id, sub.directory.clone()))
            .unwrap_or((None, None));

        let WithId {
            id: entry_id,
            inner: entry,
        } = entry;

        let download = Download {
            meta_id: entry.meta_id,
            subscription_id,
            entry_id,
            directory_override,
        };

        let job = Job {
            name: entry.base.torrent_name,
            state: DownloadState::Pending,
            download,
        };

        let job = self.job.insert(job).await?;

        downloader::job_added(job.id);

        Ok(job)
    }
}

impl Actor for SubscriptionActor {
    type Arguments = ();
    type Msg = Message;
    type State = ();

    async fn pre_start(
        &self,
        _: ractor::ActorRef<Self::Msg>,
        _: Self::Arguments,
    ) -> Result<Self::State, ractor::ActorProcessingErr> {
        info!("Subscription actor starting");
        Ok(())
    }

    async fn handle(
        &self,
        _: ractor::ActorRef<Self::Msg>,
        message: Self::Msg,
        _: &mut Self::State,
    ) -> Result<(), ractor::ActorProcessingErr> {
        match message {
            Message::NewEntry { entry, notify } => {
                let Some(meta_id) = entry.meta_id else {
                    return Ok(());
                };
                debug!(?entry, "New entry");
                let Some(sub) = self
                    .meta
                    .get_by_oid(meta_id)
                    .await
                    .expect("db error")
                    .and_then(|x| x.inner.subscription)
                else {
                    return Ok(());
                };

                if !self.sub_wants_entry(&sub, &entry) {
                    return Ok(());
                }

                if notify {
                    self.notifier.record(meta_id, &entry).await?;
                }
                self.download_one(entry, Some(&sub)).await?;
            }
            Message::DownloadEntry { entry, port } => {
                let res = self.download_one(entry, None).await.expect("db error");
                port.send(res).ok();
            }
            Message::RefreshSubscription { meta_id } => {
                tokio::spawn({
                    let this = self.clone();
                    async move { this.refresh_subscription(meta_id).await }
                });
            }
        };

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use mongodb::{
        Client,
        bson::{Document, doc, oid::ObjectId},
    };
    use regex::RegexSet;

    use super::{Storage, covered_entries, is_globally_excluded};

    #[tokio::test]
    #[ignore = "requires an isolated MongoDB instance via FORRIT_TEST_MONGODB_URL"]
    async fn only_the_latest_job_controls_subscription_retries() {
        let client = Client::with_uri_str(std::env::var("FORRIT_TEST_MONGODB_URL").unwrap())
            .await
            .unwrap();
        let collection = client
            .database("forrit_test")
            .collection::<Document>(&ObjectId::new().to_hex());
        let jobs = Storage::new(collection.clone_with_type()).await.unwrap();
        let [missing, retry, done, running, cancelled, unrelated] = std::array::from_fn(|_| ObjectId::new());
        let job = |n, id: ObjectId, state: &str| doc! { "_id": ObjectId::from_bytes([n; 12]), "entry_id": id, "state": state };
        collection
            .insert_many([
                job(4, done, "finished"),
                job(3, retry, "failed"),
                job(2, done, "failed"),
                job(1, retry, "finished"),
                job(5, running, "downloading"),
                job(6, cancelled, "cancelled"),
                job(7, unrelated, "pending"),
            ])
            .await
            .unwrap();
        let ids = [missing, retry, done, running, cancelled];
        let covered = covered_entries(&jobs, ids.into_iter()).await.unwrap();
        assert_eq!(covered, [done, running, cancelled].into());
        collection.drop().await.unwrap();
    }

    #[test]
    fn applies_global_exclude_filters_to_entry_titles() {
        let filters = RegexSet::new([r"\bCAM\b", r"\b720p\b"]).unwrap();

        assert!(is_globally_excluded(&filters, "Show 01 720p"));
        assert!(!is_globally_excluded(&filters, "Show 01 1080p"));
    }
}
