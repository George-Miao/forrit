mod api;

use std::collections::{HashMap, HashSet};

pub(crate) use api::router;
use forrit_core::model::{PartialEntry, WithId};
use forrit_notify::Outcome;
use mongodb::{
    Collection, Database, IndexModel,
    bson::{DateTime, Document, doc, oid::ObjectId},
    options::IndexOptions,
};
use salvo::oapi::ToSchema;
use serde::{Deserialize, Serialize};

const DAY: i64 = 86_400_000;
const LEASE: i64 = 120_000;
const SETTINGS: &str = "notification-settings";

#[derive(Clone)]
pub(crate) struct Notifier {
    notices: Collection<Notice>,
    settings: Collection<Settings>,
    feeds: Collection<mongodb::bson::Document>,
    config: Option<forrit_config::ConfigHandle>,
}

impl std::fmt::Debug for Notifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notifier").finish_non_exhaustive()
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
struct Destination {
    id: String,
    kind: String,
    endpoint: String,
    target: String,
    sender: String,
    credential: String,
}

impl Destination {
    fn transport(&self) -> forrit_notify::Destination<'_> {
        forrit_notify::Destination {
            kind: &self.kind,
            endpoint: &self.endpoint,
            target: &self.target,
            sender: &self.sender,
            credential: &self.credential,
        }
    }
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum Mode {
    #[default]
    All,
    Fallback,
}

#[derive(Default, Deserialize, Serialize)]
struct Settings {
    mode: Mode,
    destinations: Vec<Destination>,
    always: Vec<String>,
    order: Vec<String>,
}

impl From<&forrit_config::NotificationPolicy> for Settings {
    fn from(policy: &forrit_config::NotificationPolicy) -> Self {
        Self {
            mode: match policy.mode {
                forrit_config::NotificationMode::All => Mode::All,
                forrit_config::NotificationMode::Fallback => Mode::Fallback,
            },
            destinations: policy
                .destinations
                .iter()
                .map(|d| Destination {
                    id: d.id.clone(),
                    kind: d.kind.clone(),
                    endpoint: d.endpoint.clone(),
                    target: d.target.clone(),
                    sender: d.sender.clone(),
                    credential: d.credential.clone(),
                })
                .collect(),
            always: policy.always.clone(),
            order: policy.order.clone(),
        }
    }
}

pub(crate) fn validate_policy(policy: &forrit_config::NotificationPolicy) -> Result<(), &'static str> {
    Settings::from(policy).validate(false)
}

impl Settings {
    fn validate(&self, allow_clear: bool) -> Result<(), &'static str> {
        let mut known = HashSet::new();
        for d in &self.destinations {
            if d.id.is_empty() || !known.insert(&d.id) {
                return Err("Destination IDs must be unique and not empty");
            }
            if !matches!(
                d.kind.as_str(),
                "ntfy" | "telegram" | "discord" | "gotify" | "slack" | "pushover" | "smtp" | "webhook"
            ) {
                return Err("Unsupported notification provider");
            }
            if matches!(d.kind.as_str(), "discord" | "slack") && !d.endpoint.is_empty() {
                return Err("Put incoming webhook URLs in the credential field");
            }
            if !d.endpoint.is_empty() {
                let url = url::Url::parse(&d.endpoint).map_err(|_| "Invalid destination endpoint")?;
                if url.password().is_some()
                    || !url.username().is_empty()
                    || url.query().is_some()
                    || url.fragment().is_some()
                    || (if d.kind == "smtp" {
                        !matches!(url.scheme(), "smtps" | "smtp")
                    } else {
                        !matches!(url.scheme(), "http" | "https")
                    })
                    || url.host().is_none()
                {
                    return Err("Use a supported endpoint without credentials, query, or fragment");
                }
            }
            if !(d.transport().is_valid() || allow_clear && d.credential.is_empty()) {
                return Err("Invalid destination address or credentials");
            }
        }
        let mut selected = HashSet::new();
        if self
            .always
            .iter()
            .chain(&self.order)
            .any(|id| !known.contains(id) || !selected.insert(id))
            || selected.len() != known.len()
        {
            return Err("Place every destination in exactly one routing list");
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct Notice {
    #[serde(rename = "_id")]
    id: ObjectId,
    subscription: ObjectId,
    hash: String,
    title: String,
    entry_id: ObjectId,
    created_at: DateTime,
    expires: DateTime,
    read: bool,
    tasks: Vec<Delivery>,
    fallback: bool,
    next: Option<DateTime>,
    cursor: usize,
}

struct Claim<'a> {
    notices: &'a Collection<Notice>,
    notice: Notice,
    token: ObjectId,
}

fn lease_deadline() -> Document {
    doc! { "$add": ["$$NOW", LEASE] }
}

#[derive(Deserialize, Serialize)]
struct Delivery {
    destination: String,
    fingerprint: String,
    always: bool,
    state: State,
    since: i64,
    due: i64,
    attempts: u32,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Pending,
    Sending,
    Sent,
    Failed,
    Uncertain,
    Cancelled,
}

fn fingerprint(destination: &Destination) -> String {
    use sha1::Digest;
    hex::encode(sha1::Sha1::digest(
        serde_json::to_vec(destination).expect("destination fields serialize"),
    ))
}

impl Notifier {
    pub(crate) async fn new(db: &Database, config: forrit_config::ConfigHandle) -> mongodb::error::Result<Self> {
        let notices = db.collection::<Notice>("notification");
        notices
            .create_indexes([
                IndexModel::builder()
                    .keys(doc! { "subscription": 1, "hash": 1 })
                    .options(IndexOptions::builder().unique(true).build())
                    .build(),
                IndexModel::builder()
                    .keys(doc! { "expires": 1 })
                    .options(IndexOptions::builder().expire_after(std::time::Duration::ZERO).build())
                    .build(),
                IndexModel::builder().keys(doc! { "next": 1 }).build(),
            ])
            .await?;
        let mut notifier = Self::from_db(db);
        notifier.config = Some(config);
        Ok(notifier)
    }

    pub(crate) fn from_db(db: &Database) -> Self {
        Self {
            notices: db.collection("notification"),
            settings: db.collection("notification_settings"),
            feeds: db.collection("notification_feed"),
            config: None,
        }
    }

    pub(crate) async fn has_baseline(&self, feed: &str) -> mongodb::error::Result<bool> {
        Ok(self.feeds.find_one(doc! { "_id": feed }).await?.is_some())
    }

    pub(crate) async fn record_baseline(&self, feed: &str) -> mongodb::error::Result<()> {
        self.feeds
            .update_one(doc! { "_id": feed }, doc! { "$set": { "ready": true } })
            .upsert(true)
            .await?;
        Ok(())
    }

    async fn settings(&self) -> mongodb::error::Result<Settings> {
        if let Some(settings) = self.settings.find_one(doc! { "_id": SETTINGS }).await? {
            return Ok(settings);
        }
        let Some(config) = &self.config else {
            return Ok(Settings::default());
        };
        let snapshot = config.snapshot();
        Ok(Settings::from(&snapshot.config().notifications))
    }

    pub(crate) async fn record(&self, sub: ObjectId, entry: &WithId<PartialEntry>) -> mongodb::error::Result<()> {
        let settings = self.settings().await?;
        let now = DateTime::now();
        let fallback = matches!(settings.mode, Mode::Fallback);
        let tasks: Vec<_> = settings
            .always
            .iter()
            .map(|id| (id, true))
            .chain(settings.order.iter().map(|id| (id, !fallback)))
            .filter_map(|(id, always)| {
                let destination = settings.destinations.iter().find(|d| &d.id == id)?;
                Some(Delivery {
                    destination: id.clone(),
                    fingerprint: fingerprint(destination),
                    always,
                    state: State::Pending,
                    since: 0,
                    due: now.timestamp_millis(),
                    attempts: 0,
                })
            })
            .collect();
        let notice = Notice {
            id: ObjectId::new(),
            subscription: sub,
            hash: entry.base.info_hash.clone(),
            title: entry.base.title.clone(),
            entry_id: entry.id,
            created_at: now,
            expires: DateTime::from_millis(now.timestamp_millis() + 30 * DAY),
            read: false,
            next: (!tasks.is_empty()).then_some(now),
            tasks,
            fallback,
            cursor: 0,
        };
        self.notices
            .update_one(
                doc! { "subscription": sub, "hash": &notice.hash },
                doc! { "$setOnInsert": mongodb::bson::serialize_to_document(&notice)? },
            )
            .upsert(true)
            .await?;
        Ok(())
    }

    pub(crate) async fn run(self) {
        let mut ticks = tokio::time::interval(std::time::Duration::from_secs(2));
        loop {
            ticks.tick().await;
            if let Err(error) = self.deliver().await {
                tracing::warn!(%error, "Notification delivery cycle failed");
            }
        }
    }

    async fn claim(&self) -> mongodb::error::Result<Option<Claim<'_>>> {
        let token = ObjectId::new();
        let notice = self
            .notices
            .find_one_and_update(
                // Bound the index scan, but never reclaim before MongoDB's
                // lease clock.
                doc! { "next": { "$lte": DateTime::now() }, "$expr": { "$lte": ["$next", "$$NOW"] } },
                vec![doc! { "$set": { "claim": token, "next": lease_deadline() } }],
            )
            .sort(doc! { "next": 1 })
            .await?;
        Ok(notice.map(|notice| Claim {
            notices: &self.notices,
            notice,
            token,
        }))
    }

    async fn deliver(&self) -> mongodb::error::Result<()> {
        let Some(claim) = self.claim().await? else {
            return Ok(());
        };
        claim.deliver(&self.settings().await?).await
    }
}

impl Claim<'_> {
    async fn deliver(mut self, settings: &Settings) -> mongodb::error::Result<()> {
        let destinations: HashMap<_, _> = settings.destinations.iter().map(|d| (&d.id, d)).collect();
        let time = DateTime::now().timestamp_millis();
        let notice = &mut self.notice;
        for task in &mut notice.tasks {
            if task.state == State::Sending {
                task.state = State::Uncertain;
            } else if task.state == State::Pending {
                if !destinations
                    .get(&task.destination)
                    .is_some_and(|d| fingerprint(d) == task.fingerprint)
                {
                    task.state = State::Cancelled;
                } else if time >= notice.created_at.timestamp_millis() + DAY {
                    task.state = State::Failed;
                }
            }
        }
        if let Some(index) = notice.choose(time) {
            if !self.mark_sending(index).await? {
                return Ok(());
            }
            let notice = &mut self.notice;
            let task = &mut notice.tasks[index];
            let destination = destinations[&task.destination];
            let body = format!("{}\nRelease entry: {}", notice.title, notice.entry_id);
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                destination.transport().send("New release", &body),
            )
            .await
            .unwrap_or(Outcome::Uncertain);
            task.state = match result {
                Outcome::Sent => State::Sent,
                Outcome::Permanent => State::Failed,
                Outcome::Uncertain => State::Uncertain,
                Outcome::Temporary => {
                    task.attempts += 1;
                    let now = DateTime::now().timestamp_millis();
                    let delay = (5_000 * (1_i64 << task.attempts.min(6))).min(300_000);
                    task.due = now + delay;
                    if !task.always {
                        task.due = task.due.min(task.since + 600_000);
                    }
                    State::Pending
                }
            };
        }
        self.finish().await
    }

    async fn mark_sending(&mut self, index: usize) -> mongodb::error::Result<bool> {
        let now = DateTime::now().timestamp_millis();
        let task = &mut self.notice.tasks[index];
        if task.since == 0 {
            task.since = now;
        }
        task.state = State::Sending;
        let owned = self.save_schedule(doc! { "next": lease_deadline() }).await?;
        // The worker can also be suspended while awaiting the renewal response.
        Ok(owned && DateTime::now().timestamp_millis() < now + LEASE)
    }

    async fn finish(mut self) -> mongodb::error::Result<()> {
        let next = self.notice.schedule(DateTime::now().timestamp_millis());
        // A late completion belongs to an old claim. Leave the new schedule
        // alone.
        self.save_schedule(doc! { "next": next.map(DateTime::from_millis), "claim": "$$REMOVE" })
            .await?;
        Ok(())
    }

    async fn save_schedule(&self, mut fields: Document) -> mongodb::error::Result<bool> {
        // A destination ID starting with '$' is data, not a pipeline
        // expression.
        fields.insert(
            "tasks",
            doc! { "$literal": mongodb::bson::serialize_to_bson(&self.notice.tasks)? },
        );
        fields.insert("cursor", self.notice.cursor as i64);
        let result = self
            .notices
            .update_one(
                doc! { "_id": self.notice.id, "claim": self.token, "$expr": { "$gt": ["$next", "$$NOW"] } },
                vec![doc! { "$set": fields }],
            )
            .await?;
        Ok(result.matched_count == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice() -> Notice {
        let created_at = DateTime::from_millis(1);
        Notice {
            id: ObjectId::new(),
            subscription: ObjectId::new(),
            hash: String::new(),
            title: String::new(),
            entry_id: ObjectId::new(),
            created_at,
            expires: created_at,
            read: false,
            tasks: ["first", "second", "always"]
                .into_iter()
                .map(|destination| Delivery {
                    destination: destination.into(),
                    fingerprint: String::new(),
                    always: destination == "always",
                    state: State::Pending,
                    since: 0,
                    due: 1,
                    attempts: 0,
                })
                .collect(),
            fallback: true,
            next: Some(created_at),
            cursor: 0,
        }
    }

    #[test]
    fn fallback_holds_priority_during_retry_window_then_advances() {
        let mut notice = notice();
        notice.tasks[2].state = State::Sent;
        assert_eq!(notice.choose(1), Some(0));
        notice.tasks[0].since = 1;
        notice.tasks[0].due = 10;
        assert_eq!(notice.choose(9), None);
        assert_eq!(notice.schedule(9), Some(10));
        assert_eq!(notice.choose(600_001), Some(1));
        notice.tasks[1].state = State::Failed;
        assert_eq!(notice.choose(600_002), None);
        assert_eq!(notice.schedule(600_002), Some(900_001));
        assert_eq!(notice.choose(900_001), Some(0));
    }

    #[test]
    fn uncertain_fallback_does_not_stop_independent_delivery() {
        let mut notice = notice();
        notice.tasks[0].state = State::Uncertain;
        assert_eq!(notice.choose(1), Some(2));
        assert!(notice.tasks[1].state == State::Cancelled);
    }

    fn webhook(id: &str) -> Destination {
        Destination {
            id: id.into(),
            kind: "webhook".into(),
            endpoint: "http://127.0.0.1:1".into(),
            target: String::new(),
            sender: String::new(),
            credential: String::new(),
        }
    }

    #[tokio::test]
    #[ignore = "requires an isolated MongoDB instance via FORRIT_TEST_MONGODB_URL"]
    async fn fences_stale_claims_before_send_and_on_completion() {
        let client = mongodb::Client::with_uri_str(std::env::var("FORRIT_TEST_MONGODB_URL").unwrap())
            .await
            .unwrap();
        let db = client.database(&format!("notifications_test_{}", ObjectId::new()));
        let store = Notifier::from_db(&db);
        let mut pending = notice();
        pending.created_at = DateTime::now();
        pending.expires = DateTime::from_millis(pending.created_at.timestamp_millis() + 30 * DAY);
        let retry = DateTime::from_millis(pending.created_at.timestamp_millis() + DAY / 2);
        pending.tasks[2].destination = "$always".into();
        pending.tasks[2].due = retry.timestamp_millis();
        let mut settings = Settings::default();
        for task in &mut pending.tasks {
            let destination = webhook(&task.destination);
            task.fingerprint = fingerprint(&destination);
            settings.destinations.push(destination);
        }
        let id = pending.id;
        store.notices.insert_one(pending).await.unwrap();
        let rows = store.notices.clone_with_type::<Document>();
        let row = || rows.find_one(doc! { "_id": id });
        let expire = || {
            rows.update_one(
                doc! { "_id": id },
                doc! { "$set": { "next": DateTime::from_millis(1) } },
            )
        };

        let mut expired = store.claim().await.unwrap().unwrap();
        assert!(store.claim().await.unwrap().is_none());
        expire().await.unwrap();
        assert!(!expired.mark_sending(0).await.unwrap());

        // The old worker resumes before sending, while its successor holds a
        // live lease.
        let mut old = store.claim().await.unwrap().unwrap();
        expire().await.unwrap();
        let mut sender = store.claim().await.unwrap().unwrap();
        assert_ne!(old.token, sender.token);
        let before = row().await.unwrap().unwrap();
        assert!(!old.mark_sending(0).await.unwrap());
        assert_eq!(row().await.unwrap().unwrap(), before);

        // The sender stalls after persisting Sending. A new worker takes over.
        assert!(sender.mark_sending(0).await.unwrap());
        expire().await.unwrap();
        let recovery = store.claim().await.unwrap().unwrap();
        assert_ne!(sender.token, recovery.token);
        assert!(recovery.notice.tasks[0].state == State::Sending);
        rows.update_one(doc! { "_id": id }, doc! { "$set": { "read": true } })
            .await
            .unwrap();
        let before = row().await.unwrap().unwrap();
        sender.notice.tasks[0].state = State::Sent;
        sender.finish().await.unwrap();
        assert_eq!(row().await.unwrap().unwrap(), before);

        recovery.deliver(&settings).await.unwrap();
        let saved = store.notices.find_one(doc! { "_id": id }).await.unwrap().unwrap();
        assert!(saved.tasks[0].state == State::Uncertain);
        assert!(saved.tasks[1].state == State::Cancelled);
        assert_eq!(saved.tasks[2].destination, "$always");
        assert_eq!(saved.next, Some(retry));
        assert!(saved.read);
        assert!(!row().await.unwrap().unwrap().contains_key("claim"));
        db.drop().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires an isolated MongoDB instance via FORRIT_TEST_MONGODB_URL"]
    async fn persists_baseline_and_deduplicates_torrent_releases() {
        use forrit_config::{ConfigHandle, camino::Utf8Path, load_config};
        use forrit_core::model::EntryBase;

        let client = mongodb::Client::with_uri_str(std::env::var("FORRIT_TEST_MONGODB_URL").unwrap())
            .await
            .unwrap();
        let db = client.database(&format!("notifications_test_{}", ObjectId::new()));
        let mut layers = None;
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                "[resolver]\ntmdb_api_key = 'test'\n[database]\n[downloader]\ntype = 'disabled'\n",
            )?;
            layers = Some(load_config(Some(Utf8Path::new("config.toml"))).unwrap());
            Ok(())
        });
        let config = ConfigHandle::new(layers.unwrap(), serde_json::json!({}), 0).unwrap();
        let store = Notifier::new(&db, config.clone()).await.unwrap();
        assert!(!store.has_baseline("feed-a").await.unwrap());
        store.record_baseline("feed-a").await.unwrap();
        let store = Notifier::new(&db, config).await.unwrap();
        assert!(store.has_baseline("feed-a").await.unwrap());
        assert!(!store.has_baseline("feed-b").await.unwrap());

        let subscription = ObjectId::new();
        let mut entry = WithId {
            id: ObjectId::new(),
            inner: PartialEntry {
                meta_id: Some(subscription),
                meta_title: None,
                base: EntryBase {
                    sourcer: "feed-a".into(),
                    guid: "first".into(),
                    title: "Episode 1".into(),
                    description: None,
                    torrent: "https://example.invalid/torrent".parse().unwrap(),
                    info_hash: "release-a".into(),
                    torrent_name: "Episode 1".into(),
                    size: 1,
                    mime_type: "application/x-bittorrent".into(),
                    pub_date: None,
                    link: None,
                    group: None,
                    elements: Default::default(),
                },
            },
        };
        store.record(subscription, &entry).await.unwrap();
        entry.id = ObjectId::new();
        entry.inner.base.sourcer = "feed-b".into();
        store.record(subscription, &entry).await.unwrap();
        assert_eq!(store.notices.count_documents(doc! {}).await.unwrap(), 1);
        entry.inner.base.info_hash = "release-b".into();
        store.record(subscription, &entry).await.unwrap();
        assert_eq!(store.notices.count_documents(doc! {}).await.unwrap(), 2);

        let interrupted = webhook("interrupted");
        store
            .settings
            .replace_one(doc! { "_id": SETTINGS }, Settings {
                mode: Mode::Fallback,
                order: vec![interrupted.id.clone()],
                destinations: vec![interrupted.clone()],
                always: vec![],
            })
            .upsert(true)
            .await
            .unwrap();
        entry.inner.base.info_hash = "interrupted-release".into();
        store.record(subscription, &entry).await.unwrap();
        let filter = doc! { "hash": "interrupted-release" };
        let mut interrupted_notice = store.notices.find_one(filter.clone()).await.unwrap().unwrap();
        interrupted_notice.tasks[0].state = State::Sending;
        store
            .notices
            .replace_one(filter.clone(), interrupted_notice)
            .await
            .unwrap();
        store.deliver().await.unwrap();
        let recovered = store.notices.find_one(filter).await.unwrap().unwrap();
        assert!(recovered.tasks[0].state == State::Uncertain);
        assert!(recovered.next.is_none());
        db.drop().await.unwrap();
    }
}

impl Notice {
    fn fallback_task(&mut self, now: i64) -> Option<usize> {
        if !self.fallback {
            return None;
        }
        if self
            .tasks
            .iter()
            .any(|t| !t.always && matches!(t.state, State::Sent | State::Uncertain))
        {
            for task in &mut self.tasks {
                if !task.always && task.state == State::Pending {
                    task.state = State::Cancelled;
                }
            }
            return None;
        }
        let len = self.tasks.len();
        for offset in 0..len {
            let i = (self.cursor + offset) % len;
            let task = &mut self.tasks[i];
            if task.always || task.state != State::Pending {
                continue;
            }
            if task.since != 0 && now >= task.since + 600_000 {
                task.since = 0;
                task.due = now + 300_000;
                continue;
            }
            if task.due <= now || task.since != 0 {
                self.cursor = i;
                return Some(i);
            }
        }
        None
    }

    fn choose(&mut self, now: i64) -> Option<usize> {
        let fallback = self.fallback_task(now);
        self.tasks
            .iter()
            .position(|t| t.always && t.state == State::Pending && t.due <= now)
            .or(fallback.filter(|&i| self.tasks[i].due <= now))
    }

    fn schedule(&mut self, now: i64) -> Option<i64> {
        let fallback = self.fallback_task(now);
        self.tasks
            .iter()
            .enumerate()
            .filter(|(i, t)| t.state == State::Pending && (t.always || fallback.is_none() || fallback == Some(*i)))
            .map(|(_, t)| t.due.min(self.created_at.timestamp_millis() + DAY))
            .min()
    }
}
