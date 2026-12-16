use std::sync::Arc;

use backon::Retryable;
use chrono::DateTime;
use forrit_config::RssConfig;
use forrit_core::{IntoStream, model::EntryBase};
use futures::{Stream, StreamExt, TryStreamExt};
use ractor::{Actor, ActorProcessingErr, ActorRef, concurrency::JoinHandle};
use reqwest::Client;
use tap::Pipe;
use tracing::{debug, info, instrument, warn};
use url::Url;

use crate::{
    db::{CrudError, CrudResult},
    dispatcher::new_entry,
    sourcer::{EntryStorage, PartialEntry, SourcerMessage},
    util::{get_torrent_info, retry_backoff},
};

const GUID_BATCH_SIZE: usize = 64;
const MAX_CONCURRENT_ITEMS: usize = 8;

struct Release {
    guid: rss::Guid,
    title: String,
    link: Option<String>,
    description: Option<String>,
    pub_date: Option<String>,
    torrent: Url,
    mime_type: String,
}

#[derive(Clone)]
pub struct RssActor {
    client: Client,
    config: Arc<RssConfig>,
    entry: EntryStorage,
    notifier: crate::notifier::Notifier,
    name: String,
}

pub struct State {
    update_job: JoinHandle<()>,
}

fn prepare_enclosure(enclosure: rss::Enclosure, deny_non_torrent: bool) -> Option<(Url, String)> {
    if enclosure.mime_type != "application/x-bittorrent" {
        info!(
            mime_type = enclosure.mime_type,
            deny_non_torrent, "Non-torrent enclosure"
        );
        if deny_non_torrent {
            return None;
        }
    }
    let Ok(torrent) = Url::parse(&enclosure.url) else {
        debug!("Failed to parse torrent URL");
        return None;
    };
    Some((torrent, enclosure.mime_type))
}

fn release_batches(items: impl Iterator<Item = rss::Item>, deny_non_torrent: bool) -> impl Stream<Item = Vec<Release>> {
    items
        .filter_map(move |item| {
            let guid = item.guid?;
            let title = item.title?;
            let (torrent, mime_type) = prepare_enclosure(item.enclosure?, deny_non_torrent)?;
            Some(Release {
                guid,
                title,
                link: item.link,
                description: item.description,
                pub_date: item.pub_date,
                torrent,
                mime_type,
            })
        })
        .into_stream()
        .chunks(GUID_BATCH_SIZE)
}

fn pending_releases(
    entry: &EntryStorage,
    items: impl Iterator<Item = rss::Item>,
    deny_non_torrent: bool,
) -> impl Stream<Item = CrudResult<Release>> {
    release_batches(items, deny_non_torrent)
        .then(move |batch| async move {
            let guids = batch.iter().map(|item| item.guid.value.as_str());
            let resolved = entry.resolved_guids(guids).await?;
            let pending = batch
                .into_iter()
                .filter(move |item| !resolved.contains(&item.guid.value));
            Ok::<_, CrudError>(pending.map(Ok).into_stream())
        })
        .try_flatten()
}

impl RssActor {
    pub(crate) fn new(
        config: Arc<RssConfig>,
        client: Client,
        entry: EntryStorage,
        notifier: crate::notifier::Notifier,
        name: String,
    ) -> Self {
        Self {
            client,
            config,
            entry,
            notifier,
            name,
        }
    }

    pub async fn load_url(&self, url: &str) -> Result<(), ActorProcessingErr> {
        self.load_url_with(url, false, Some).await
    }

    pub async fn load_url_with(
        &self,
        url: &str,
        regular: bool,
        prepare_item: impl Fn(rss::Item) -> Option<rss::Item>,
    ) -> Result<(), ActorProcessingErr> {
        let bytes = self.client.get(url).send().await?.error_for_status()?.bytes().await?;

        let channel = rss::Channel::read_from(&bytes[..])?;
        let feed = format!("{}:{}", self.name, self.config.url);
        let notify = regular && self.notifier.has_baseline(&feed).await?;
        let items = channel.into_items().into_iter().filter_map(prepare_item);
        pending_releases(&self.entry, items, self.config.deny_non_torrent)
            .try_for_each_concurrent(MAX_CONCURRENT_ITEMS, |item| self.handle_item(item, notify))
            .await?;

        if regular && !notify {
            self.notifier.record_baseline(&feed).await?;
        }
        Ok(())
    }

    #[instrument(skip_all, fields(title = item.title, guid = item.guid.value))]
    async fn handle_item(&self, item: Release, notify: bool) -> CrudResult<()> {
        let info = match get_torrent_info(item.torrent.as_str()).await {
            Ok(info) => info,
            Err(error) => {
                debug!(%error, "Failed to get torrent info");
                return Ok(());
            }
        };

        let link = if let Some(link) = item.link {
            link.parse().ok()
        } else if item.guid.permalink {
            item.guid.value.parse().ok()
        } else {
            None
        };
        let resolved = crate::resolver::resolve(item.title.clone()).await;
        let pub_date = try { DateTime::parse_from_rfc2822(item.pub_date?.as_str()).ok()? };
        let elements = resolved
            .elements
            .iter()
            .map(|x| (format!("{:?}", x.category), x.value.clone()))
            .collect();

        let base = EntryBase {
            sourcer: self.name.clone(),
            guid: item.guid.value,
            link,
            description: item.description,
            title: item.title,
            pub_date,
            info_hash: info.info_hash,
            torrent_name: info.name,
            torrent: item.torrent,
            size: info.size,
            mime_type: item.mime_type,
            group: resolved.group,
            elements,
        };

        let (meta_title, meta_id) = if let Some(meta) = resolved.meta {
            (Some(meta.inner.into_proper_title()), Some(meta.id))
        } else {
            (None, None)
        };

        let partial = self
            .entry
            .upsert(PartialEntry {
                base,
                meta_title,
                meta_id,
            })
            .await?;
        if partial.meta_id.is_some() {
            new_entry(partial, notify);
        }
        Ok(())
    }
}

impl Actor for RssActor {
    type Arguments = ();
    type Msg = SourcerMessage;
    type State = State;

    async fn pre_start(
        &self,
        this: ActorRef<Self::Msg>,
        _: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        info!("RSS actor starting");

        this.send_message(SourcerMessage::Update)?;
        ractor::time::send_interval(self.config.update_interval, this.get_cell(), || SourcerMessage::Update)
            .pipe(|update_job| State { update_job })
            .pipe(Ok)
    }

    async fn post_stop(&self, _: ActorRef<Self::Msg>, state: &mut Self::State) -> Result<(), ActorProcessingErr> {
        state.update_job.abort();
        Ok(())
    }

    async fn handle(
        &self,
        _: ActorRef<Self::Msg>,
        msg: Self::Msg,
        _: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match msg {
            SourcerMessage::Update => {
                debug!(actor = self.name, "Updating RSS");
                (|| self.load_url_with(self.config.url.as_str(), true, Some))
                    .retry(retry_backoff())
                    .notify(|error, delay| {
                        warn!(
                            actor = self.name,
                            url = %self.config.url,
                            %error,
                            ?delay,
                            "Failed to update RSS feed, retrying"
                        );
                    })
                    .await?;
            }
            SourcerMessage::LoadHistory => {
                // No-op
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use forrit_config::RssConfig;
    use futures::{StreamExt, TryStreamExt};
    use mongodb::{
        Client as MongoClient,
        bson::{Document, doc, oid::ObjectId},
    };
    use ractor::Actor;
    use reqwest::Client;
    use tokio::{io::AsyncWriteExt, net::TcpListener, sync::oneshot};
    use url::Url;

    use super::{GUID_BATCH_SIZE, RssActor, pending_releases, prepare_enclosure, release_batches};
    use crate::{db::Storage, search::BsonEntry, sourcer::EntryStorage};

    fn item(guid: &str) -> rss::Item {
        let mut item = rss::Item::default();
        item.set_guid(rss::Guid {
            value: guid.to_owned(),
            permalink: false,
        });
        item.set_title("episode".to_owned());
        item.set_enclosure(rss::Enclosure {
            url: "https://example.org/release.torrent".to_owned(),
            length: "0".to_owned(),
            mime_type: "application/x-bittorrent".to_owned(),
        });
        item
    }

    #[tokio::test]
    async fn batches_only_valid_releases_and_keeps_the_partial_tail() {
        let mut no_guid = item("no-guid");
        no_guid.guid = None;
        let mut no_title = item("no-title");
        no_title.title = None;
        let mut non_torrent = item("video");
        non_torrent.enclosure.as_mut().unwrap().mime_type = "video/mp4".into();
        let mut invalid = item("invalid");
        invalid.enclosure.as_mut().unwrap().url = "invalid URL".into();
        let rejected = [no_guid, no_title, non_torrent, invalid];
        assert!(release_batches(rejected.into_iter(), true).next().await.is_none());

        let items = (0..GUID_BATCH_SIZE).map(|i| item(&i.to_string())).chain([item("tail")]);
        let mut batches = release_batches(items, true);
        assert_eq!(batches.next().await.unwrap().len(), GUID_BATCH_SIZE);
        let tail = batches.next().await.unwrap();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].guid.value, "tail");
        assert!(batches.next().await.is_none());
    }

    #[tokio::test]
    #[ignore = "requires an isolated MongoDB instance via FORRIT_TEST_MONGODB_URL"]
    async fn skips_only_resolved_releases_across_batches() {
        let url = std::env::var("FORRIT_TEST_MONGODB_URL").unwrap();
        let client = MongoClient::with_uri_str(url).await.unwrap();
        let collection = client
            .database("forrit_test")
            .collection::<Document>(&ObjectId::new().to_hex());
        let entry = EntryStorage::new(collection.clone_with_type()).await.unwrap();
        let resolved = (0..=GUID_BATCH_SIZE).map(|i| i.to_string());
        let rows = resolved
            .clone()
            .map(|guid| doc! { "guid": guid, "meta_id": ObjectId::new() })
            .chain([doc! { "guid": "null", "meta_id": null }, doc! { "guid": "missing" }]);
        collection.insert_many(rows).await.unwrap();

        let items = resolved
            .map(|guid| item(&guid))
            .chain([item("null"), item("missing"), item("new"), item("0")]);
        let pending = pending_releases(&entry, items, true)
            .map_ok(|item| item.guid.value)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        collection.drop().await.unwrap();
        assert_eq!(pending, ["null", "missing", "new"]);
    }

    #[test]
    fn enclosure_requires_exact_torrent_mime_only_when_configured() {
        let url = "https://example.org/release.torrent";
        let enclosure = |mime_type: &str| rss::Enclosure {
            url: url.to_owned(),
            length: "0".to_owned(),
            mime_type: mime_type.to_owned(),
        };

        for mime in ["video/mp4", "application/x-bittorrent; charset=utf-8"] {
            assert!(prepare_enclosure(enclosure(mime), true).is_none());
            let (torrent, mime_type) = prepare_enclosure(enclosure(mime), false).unwrap();
            assert_eq!(torrent.as_str(), url);
            assert_eq!(mime_type, mime);
        }
        assert!(prepare_enclosure(enclosure("application/x-bittorrent"), true).is_some());
    }

    #[tokio::test]
    async fn transient_request_failure_is_retried() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (response_sent, response_received) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            drop(stream);

            let (mut stream, _) = listener.accept().await.unwrap();
            let body = r#"<?xml version="1.0"?><rss version="2.0"><channel><title>test</title><link>http://localhost</link><description>test</description></channel></rss>"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: \
                 close\r\n\r\n{body}",
                body.len(),
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            response_sent.send(()).unwrap();
        });
        let database = MongoClient::with_uri_str("mongodb://127.0.0.1:1")
            .await
            .unwrap()
            .database("forrit_rss_test");
        let collection = database.collection::<BsonEntry>("entry");
        let entry: EntryStorage = Storage {
            get: collection.clone_with_type(),
            set: collection,
        };
        let config = Arc::new(RssConfig {
            url: Url::parse(&format!("http://{address}/feed.xml")).unwrap(),
            update_interval: Duration::from_secs(3600),
            deny_non_torrent: false,
        });
        let notifier = crate::notifier::Notifier::from_db(&database);
        let (actor, handle) = Actor::spawn(
            None,
            RssActor::new(config, Client::new(), entry, notifier, "test".to_owned()),
            (),
        )
        .await
        .unwrap();

        tokio::time::timeout(Duration::from_secs(5), response_received)
            .await
            .expect("sourcer did not retry the request")
            .unwrap();
        server.await.unwrap();
        actor.stop(None);
        handle.await.unwrap();
    }
}
