use forrit_config::Config;
use forrit_core::model::{
    Download, DownloadState, EntryBase, Job, PartialEntry, SubscribeGroups, Subscription, WithId,
};
use futures::{Stream, TryStreamExt, future::ready};
use mongodb::bson::{doc, oid::ObjectId};
use ractor::{Actor, ActorCell, ActorProcessingErr};
use regex::{Regex, RegexSet};
use tracing::{debug, info, warn};

mod api;
pub use api::dispatcher_api;

use crate::{
    ACTOR_ERR, RECV_ERR, SEND_ERR,
    db::{Collections, CrudHandler, Storage},
    downloader::{self, JobIdx},
    resolver::MetaStorage,
    sourcer::{BsonEntryIdx, EntryStorage},
    util::{ActorCellExt, Boom},
};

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

    /// Find entries of a given meta_id that are subscribed. By subscribed, we
    /// mean that the entry is
    /// 1. wanted by the subscription, and
    /// 2. has not been downloaded _successfully_ before.
    async fn find_subscribed<'a>(
        &'a self,
        meta_id: ObjectId,
        sub: &'a Subscription,
    ) -> impl Stream<Item = Result<WithId<PartialEntry>, ActorProcessingErr>> + 'a {
        self.entry
            .get
            .find(doc! { BsonEntryIdx::META_ID: meta_id })
            .await
            .expect("db error")
            // Only keep entries that are "wanted" by the subscription
            .try_filter(move |entry| ready(self.sub_wants_entry(sub, entry)))
            .try_filter(|entry| {
                let entry_id = entry.id;
                let job = &self.job;
                async move {
                    // Filter out successfully downloaded entries
                    job.get
                        .find_one(doc! { JobIdx::ENTRY_ID: entry_id })
                        .sort(doc! { "_id": -1 })
                        .await
                        .expect("db error")
                        // Check if the most recent download job of entry is successful. If it is, ignore it.
                        .filter(|x| x.state.not_error())
                        // Keep if recent job is erroneous or if there is no job
                        .is_none()
                }
            })
            .map_err(ActorProcessingErr::from)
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
            .await
            .try_for_each_concurrent(None, |entry| async {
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
    use regex::RegexSet;

    use super::is_globally_excluded;

    #[test]
    fn applies_global_exclude_filters_to_entry_titles() {
        let filters = RegexSet::new([r"\bCAM\b", r"\b720p\b"]).unwrap();

        assert!(is_globally_excluded(&filters, "Show 01 720p"));
        assert!(!is_globally_excluded(&filters, "Show 01 1080p"));
    }
}
