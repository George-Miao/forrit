//! Source module
//!
//! Used to fetch updates of subtitle groups from source websites/feeds.

use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
};

use forrit_config::{Config, RssConfig, SourcerType};
use forrit_core::model::{EntryGroup, ListParam, ListResult, PartialEntry, WithId};
use futures::TryStreamExt;
use mongodb::bson::{Bson, doc, oid::ObjectId};
use ractor::{Actor, ActorCell};
use tap::Pipe;
use tracing::warn;

use crate::{
    REQ,
    db::{Collections, CrudError, CrudResult, MongoResult, Storage, impl_resource},
    search::BsonEntry,
    util::Boom,
};

mod acg_rip;
mod nyaa;
mod rss;

pub type EntryStorage = Storage<PartialEntry, BsonEntry>;

pub(crate) fn sanitize_description(description: &str) -> String {
    ammonia::clean(description)
}

pub async fn start(
    db: &Collections,
    supervisor: ActorCell,
    config: &Config,
    load_history: &BTreeSet<String>,
) -> Vec<ActorCell> {
    let config = &config.sourcer;
    if config.is_empty() {
        warn!("No sourcer enabled, nothing will be fetched nor downloaded.");
    }

    let mut ret = Vec::with_capacity(config.len());

    for (id, conf) in config.iter("rss-") {
        if !conf.enable {
            continue;
        }

        match &conf.ty {
            SourcerType::Rss(rss_conf) => {
                let actor = rss::RssActor::new(
                    Arc::new(rss_conf.clone()),
                    REQ.clone(),
                    db.entry.clone(),
                    db.notifier.clone(),
                    id.clone(),
                );
                let (actor_ref, _) =
                    Actor::spawn_linked(format!("sourcer-{id}").pipe(Some), actor, (), supervisor.clone())
                        .await
                        .boom("Failed to spawn rss actor");
                ret.push(actor_ref.get_cell());
            }
            SourcerType::AcgRip(config) => {
                let rss_url = config.rss_url().to_url();
                tracing::info!("Starting acg-rip sourcer with RSS feed: {rss_url}");
                let rss_config = Arc::new(RssConfig {
                    url: rss_url,
                    update_interval: config.update_interval,
                    deny_non_torrent: config.deny_non_torrent,
                });
                let rss_actor = rss::RssActor::new(
                    rss_config,
                    REQ.clone(),
                    db.entry.clone(),
                    db.notifier.clone(),
                    id.clone(),
                );
                let actor = acg_rip::AcgRipActor::new(Arc::new(config.clone()), rss_actor, load_history.contains(&id));
                let (actor_ref, _) =
                    Actor::spawn_linked(format!("sourcer-{id}").pipe(Some), actor, (), supervisor.clone())
                        .await
                        .boom("Failed to spawn acg-rip actor");
                ret.push(actor_ref.get_cell());
            }
            SourcerType::Nyaa(config) => {
                let rss_url = config.rss_url(std::num::NonZeroU32::MIN);
                tracing::info!(%rss_url, "Starting Nyaa sourcer");
                let rss_config = Arc::new(RssConfig {
                    url: rss_url,
                    update_interval: config.update_interval,
                    deny_non_torrent: false,
                });
                let rss_actor = rss::RssActor::new(
                    rss_config,
                    REQ.clone(),
                    db.entry.clone(),
                    db.notifier.clone(),
                    id.clone(),
                );
                let actor = nyaa::NyaaActor::new(Arc::new(config.clone()), rss_actor, load_history.contains(&id));
                let (actor_ref, _) =
                    Actor::spawn_linked(format!("sourcer-{id}").pipe(Some), actor, (), supervisor.clone())
                        .await
                        .boom("Failed to spawn Nyaa actor");
                ret.push(actor_ref.get_cell());
            }
        }
    }

    ret
}

#[derive(Debug)]
pub enum SourcerMessage {
    LoadHistory,
    Update,
}

impl_resource!(BsonEntry, sort_by bson_pub_date, field(guid, torrent_name, meta_id));

impl EntryStorage {
    pub async fn list_by_meta_id(
        &self,
        meta_id: ObjectId,
        param: ListParam,
    ) -> CrudResult<ListResult<WithId<PartialEntry>>> {
        self.list_by(doc! { BsonEntryIdx::META_ID: meta_id }, param)
            .await?
            .pipe(Ok)
    }

    pub async fn list_groups_of_meta(&self, meta_id: ObjectId) -> MongoResult<Vec<EntryGroup>> {
        self.get
            .aggregate(vec![
                doc! { "$match": { "meta_id": meta_id, "group": { "$type": "string" } } },
                doc! { "$group": { "_id": "$group", "count": { "$sum": 1 } } },
                doc! { "$sort": { "count": -1, "_id": 1 } },
            ])
            .await?
            .map_ok(|document| {
                let name = document.get_str("_id").expect("group name must be a string").to_owned();
                let count = match document.get("count").expect("group count must exist") {
                    Bson::Int32(count) => u64::try_from(*count).expect("group count must be non-negative"),
                    Bson::Int64(count) => u64::try_from(*count).expect("group count must be non-negative"),
                    count => panic!("invalid group count: {count:?}"),
                };
                EntryGroup { name, count }
            })
            .try_collect()
            .await
    }

    // pub async fn get_by_info_hash(&self, info_hash: &str) ->
    // MongoResult<Option<WithId<PartialEntry>>> {     self.get
    //         .find_one(doc! { BsonEntryIdx::INFO_HASH: info_hash }, None)
    //         .await
    // }

    async fn resolved_guids<'a>(&self, guids: impl Iterator<Item = &'a str>) -> MongoResult<HashSet<String>> {
        #[derive(serde::Deserialize)]
        struct Resolved {
            guid: String,
        }

        let guids = Bson::Array(guids.map(Bson::from).collect());
        self.get
            .clone_with_type::<Resolved>()
            .find(doc! { BsonEntryIdx::GUID: { "$in": guids }, BsonEntryIdx::META_ID: { "$ne": null } })
            .projection(doc! { "_id": 0, BsonEntryIdx::GUID: 1 })
            .await?
            .map_ok(|release| release.guid)
            .try_collect()
            .await
    }

    pub(crate) async fn upsert(&self, entry: PartialEntry) -> CrudResult<WithId<PartialEntry>> {
        let mut entry = entry;
        entry.base.description = entry
            .base
            .description
            .take()
            .map(|description| sanitize_description(&description));
        let entry = BsonEntry::try_from(entry).map_err(|error| CrudError::InvalidResource(error.to_string()))?;
        let doc = mongodb::bson::serialize_to_document(&entry)?;

        let saved = self
            .get
            .find_one_and_update(doc! { BsonEntryIdx::GUID: &entry.guid }, doc! { "$set": doc })
            .upsert(true)
            .return_document(mongodb::options::ReturnDocument::After)
            .await?;
        Ok(saved.expect("upsert returns the updated release"))
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_description;

    #[test]
    fn sanitizes_entry_description_html() {
        let sanitized = sanitize_description(
            r#"<p onclick="alert('xss')">Safe <strong>content</strong></p><script>alert('xss')</script><a href="javascript:alert('xss')">bad link</a>"#,
        );

        assert!(sanitized.contains("<p>Safe <strong>content</strong></p>"));
        assert!(!sanitized.contains("onclick"));
        assert!(!sanitized.contains("<script"));
        assert!(!sanitized.contains("javascript:"));
    }
}
