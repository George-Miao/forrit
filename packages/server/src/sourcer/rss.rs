use std::sync::Arc;

use backon::Retryable;
use chrono::DateTime;
use forrit_config::RssConfig;
use forrit_core::{IntoStream, model::EntryBase};
use futures::StreamExt;
use ractor::{Actor, ActorProcessingErr, ActorRef, concurrency::JoinHandle};
use reqwest::Client;
use tap::Pipe;
use tracing::{debug, info, instrument, warn};
use url::Url;

use crate::{
    dispatcher::new_entry,
    sourcer::{EntryStorage, PartialEntry, SourcerMessage},
    util::{get_torrent_info, retry_backoff},
};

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
        channel
            .into_items()
            .into_iter()
            .filter_map(prepare_item)
            .into_stream()
            .for_each_concurrent(None, |item| async {
                let Some(partial) = self.handle_item(item).await else {
                    return;
                };
                let partial = self.entry.upsert(partial).await.expect("db error");
                if partial.meta_id.is_some() {
                    new_entry(partial, notify);
                }
            })
            .await;

        if regular && !notify {
            self.notifier.record_baseline(&feed).await?;
        }
        Ok(())
    }

    #[instrument(skip_all, fields(title = &item.title, guid = item.guid.as_ref().map(|x| &x.value)))]
    async fn handle_item(&self, item: rss::Item) -> Option<PartialEntry> {
        let guid = item.guid?;
        let link = if let Some(link) = item.link {
            link.parse().ok()
        } else if guid.permalink {
            guid.value.parse().ok()
        } else {
            None
        };
        let title = item.title?;
        let (torrent, mime_type) = prepare_enclosure(item.enclosure?, self.config.deny_non_torrent)?;

        if self.entry.contains_release(&guid.value).await.expect("db error") {
            debug!("Entry already exists");
            return None;
        }

        let info = match get_torrent_info(torrent.as_str()).await {
            Ok(info) => info,
            Err(error) => {
                debug!(%error, "Failed to get torrent info");
                return None;
            }
        };

        let resolved = crate::resolver::resolve(title.to_owned()).await;
        let pub_date = try { DateTime::parse_from_rfc2822(item.pub_date?.as_str()).ok()? };
        let elements = resolved
            .elements
            .iter()
            .map(|x| (format!("{:?}", x.category), x.value.clone()))
            .collect();

        let base = EntryBase {
            sourcer: self.name.clone(),
            guid: guid.value,
            link,
            description: item.description,
            title,
            pub_date,
            info_hash: info.info_hash,
            torrent_name: info.name,
            torrent,
            size: info.size,
            mime_type,
            group: resolved.group,
            elements,
        };

        let (meta_title, meta_id) = if let Some(meta) = resolved.meta {
            (Some(meta.inner.into_proper_title()), Some(meta.id))
        } else {
            (None, None)
        };

        Some(PartialEntry {
            base,
            meta_title,
            meta_id,
        })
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
    use mongodb::Client as MongoClient;
    use ractor::Actor;
    use reqwest::Client;
    use tokio::{io::AsyncWriteExt, net::TcpListener, sync::oneshot};
    use url::Url;

    use super::{RssActor, prepare_enclosure};
    use crate::{db::Storage, search::BsonEntry, sourcer::EntryStorage};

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
