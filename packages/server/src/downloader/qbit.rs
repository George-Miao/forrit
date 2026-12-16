use std::{
    borrow::Cow,
    cell::OnceCell,
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use backon::Retryable;
use camino::Utf8PathBuf;
use forrit_config::QbittorrentConfig;
use forrit_core::{IntoStream, model::DownloadState};
use futures::{StreamExt, future::try_join_all};
use mongodb::bson::oid::ObjectId;
use qbit_rs::{
    Qbit,
    model::{AddTorrentArg, Credential, GetTorrentListArg, State as TorrentState, SyncData, Torrent, TorrentSource},
};
use ractor::{Actor, ActorProcessingErr, ActorRef, concurrency::JoinHandle};
use tap::Pipe;
use tracing::{debug, info, warn};

use crate::{
    downloader::{DownloadManager, Jobs, Message},
    util::{normalize_title, retry_backoff, timestamp},
};

pub struct QbitActor {
    qbit: Qbit,
    config: Arc<QbittorrentConfig>,
    manager: DownloadManager,
}

impl QbitActor {
    pub fn new(config: Arc<QbittorrentConfig>, manager: DownloadManager) -> Self {
        let qbit = Qbit::new(
            config.url.clone(),
            Credential::new(config.auth.username.to_owned(), config.auth.password.to_owned()),
        );

        QbitActor { qbit, config, manager }
    }
}

fn normalize_hash(mut hash: String) -> String {
    hash.make_ascii_lowercase();
    if hash.trim().len() != hash.len() {
        return hash.trim().to_owned();
    }
    hash
}

enum Identity {
    Hash(String),
    LegacyName(String),
}

fn entry_hash(hash: Option<String>) -> Option<String> {
    hash.map(normalize_hash)
        .filter(|hash| hash.bytes().any(|byte| byte != b'0'))
}

#[derive(Default)]
struct SyncedTorrent {
    name: Option<String>,
    state: Option<TorrentState>,
    v1: Option<String>,
    v2: Option<String>,
}

impl SyncedTorrent {
    fn merge(&mut self, torrent: Torrent) {
        if torrent.name.is_some() {
            self.name = torrent.name;
        }
        if torrent.state.is_some() {
            self.state = torrent.state;
        }
        if torrent.infohash_v1.is_some() {
            self.v1 = entry_hash(torrent.infohash_v1);
        }
        if torrent.infohash_v2.is_some() {
            self.v2 = entry_hash(torrent.infohash_v2);
        }
    }
}

// The sync key is normally the v1 hash. Only build secondary indexes when
// needed, and never infer a v2 hash from a SHA-1 digest or prefix.
struct Snapshot<'a> {
    torrents: &'a HashMap<String, SyncedTorrent>,
    aliases: OnceCell<HashMap<&'a str, &'a SyncedTorrent>>,
    names: OnceCell<HashMap<&'a str, Option<&'a str>>>,
}

impl<'a> Snapshot<'a> {
    fn new(torrents: &'a HashMap<String, SyncedTorrent>) -> Self {
        Self {
            torrents,
            aliases: OnceCell::new(),
            names: OnceCell::new(),
        }
    }

    fn get(&self, hash: &str) -> Option<&SyncedTorrent> {
        if let Some(torrent) = self.torrents.get(hash) {
            return Some(torrent);
        }
        let aliases = self.aliases.get_or_init(|| {
            let mut aliases = HashMap::new();
            for (key, torrent) in self.torrents {
                for alias in [&torrent.v1, &torrent.v2].into_iter().flatten() {
                    if alias != key {
                        aliases.insert(alias.as_str(), torrent);
                    }
                }
            }
            aliases
        });
        aliases.get(hash).copied()
    }

    fn names(&self) -> &HashMap<&'a str, Option<&'a str>> {
        self.names.get_or_init(|| {
            let mut names = HashMap::new();
            for (hash, torrent) in self.torrents {
                if let Some(name) = torrent.name.as_deref() {
                    names
                        .entry(name)
                        .and_modify(|entry| *entry = None)
                        .or_insert(Some(hash.as_str()));
                }
            }
            names
        })
    }

    fn should_submit(&self, hash: Option<&str>, submitted: &mut HashSet<String>) -> bool {
        let Some(hash) = hash else { return true };
        if submitted.contains(hash) || self.get(hash).is_some() {
            return false;
        }
        submitted.insert(hash.to_owned())
    }
}

#[derive(Default)]
struct Downloads {
    // Neither a display name nor a torrent hash uniquely identifies a job.
    jobs: HashMap<ObjectId, Identity>,
    torrents: HashMap<String, SyncedTorrent>,

    // Separate add messages can arrive before the next sync acknowledges them.
    submitted: HashSet<String>,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct Changes {
    finished: Vec<ObjectId>,
    failed: Vec<ObjectId>,
    missing: Vec<ObjectId>,
}

impl Downloads {
    fn update(&mut self, data: SyncData) {
        self.submitted.clear();
        if data.full_update == Some(true) {
            self.torrents.clear();
        }
        for hash in data.torrents_removed.into_iter().flatten() {
            self.torrents.remove(&normalize_hash(hash));
        }
        for (hash, torrent) in data.torrents.into_iter().flatten() {
            self.torrents.entry(normalize_hash(hash)).or_default().merge(torrent);
        }
    }

    fn changes(&mut self) -> Changes {
        let snapshot = Snapshot::new(&self.torrents);
        let mut changes = Changes::default();
        self.jobs.retain(|&id, identity| {
            let torrent = match identity {
                Identity::Hash(hash) => snapshot.get(hash),
                // Bind a legacy job once. An ambiguous name proves neither
                // completion nor absence, so leave the job alone.
                Identity::LegacyName(name) => match snapshot.names().get(name.as_str()) {
                    Some(Some(hash)) => {
                        *identity = Identity::Hash((*hash).to_owned());
                        snapshot.get(hash)
                    }
                    Some(None) => return true,
                    None => None,
                },
            };

            use TorrentState::*;
            match torrent {
                None => changes.missing.push(id),
                Some(torrent) => match torrent.state {
                    Some(Error | MissingFiles) => changes.failed.push(id),
                    Some(Uploading | PausedUP | QueuedUP | StalledUP | CheckingUP | ForcedUP) => {
                        changes.finished.push(id);
                    }
                    _ => return true,
                },
            }
            false
        });
        changes
    }
}

async fn default_save_path(qbit: &Qbit) -> Result<Utf8PathBuf, qbit_rs::Error> {
    (|| qbit.get_default_save_path())
        .retry(retry_backoff())
        .notify(|error, delay| {
            warn!(%error, ?delay, "Failed to log in to qBittorrent, retrying");
        })
        .await
        .map(|path| path.try_into().expect("Non utf-8 path"))
}

pub struct State {
    check_id: i64,
    downloads: Downloads,
    savepath: Utf8PathBuf,
    rename_job: Option<JoinHandle<()>>,
    check_job: JoinHandle<()>,
}

impl Actor for QbitActor {
    type Arguments = ();
    type Msg = super::Message;
    type State = State;

    async fn pre_start(&self, this: ActorRef<Message>, _: Self::Arguments) -> Result<Self::State, ActorProcessingErr> {
        info!("QBit actor starting");
        let savepath = if let Some(savepath) = self.config.savepath.clone() {
            savepath
        } else {
            info!("No save path provided, using default save path");
            default_save_path(&self.qbit).await?
        };

        let rename_job = if self.manager.config.rename.enable {
            ractor::time::send_interval(self.manager.config.rename.interval, this.get_cell(), || Message::Rename)
                .pipe(Some)
        } else {
            None
        };
        let check_job = ractor::time::send_interval(self.config.check_interval, this.get_cell(), || Message::Check);

        Ok(State {
            check_id: 0,
            downloads: Downloads::default(),
            savepath,
            rename_job,
            check_job,
        })
    }

    async fn post_start(&self, _: ActorRef<Message>, state: &mut Self::State) -> Result<(), ActorProcessingErr> {
        self.load_jobs(Jobs::Startup, state).await
    }

    async fn handle(
        &self,
        _: ActorRef<Message>,
        msg: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match msg {
            Message::NewDownloadAdded(id) => self.load_jobs(Jobs::New(id), state).await?,
            Message::Rename => self.rename().await,
            Message::Check => self.check(state).await?,
        }
        Ok(())
    }

    async fn post_stop(&self, _: ActorRef<Self::Msg>, state: &mut Self::State) -> Result<(), ActorProcessingErr> {
        info!("QBit actor stopping");
        if let Some(ref handle) = state.rename_job {
            handle.abort()
        }
        state.check_job.abort();
        Ok(())
    }
}

impl QbitActor {
    async fn load_jobs(&self, query: Jobs, state: &mut State) -> Result<(), ActorProcessingErr> {
        let startup = matches!(query, Jobs::Startup);
        let jobs = self.manager.load_jobs(query).await?;
        // A pending job may already exist in qBittorrent after a restart.
        if state.check_id == 0 && jobs.iter().any(|job| job.download.state == DownloadState::Pending) {
            self.refresh(state).await?;
        }
        let snapshot = Snapshot::new(&state.downloads.torrents);
        for job in jobs {
            let (id, job) = job.split();
            let Some(mut entry) = job.entry else {
                warn!(%id, "Entry not found for download job");
                self.manager.update_state(&[id], DownloadState::Failed).await?;
                continue;
            };
            let hash = entry_hash(entry.info_hash.take());
            let pending = job.download.state == DownloadState::Pending;
            if (!startup || pending) && snapshot.should_submit(hash.as_deref(), &mut state.downloads.submitted) {
                if !pending {
                    warn!(%id, "Download is missing from qBittorrent, resubmitting");
                }
                let prepared = entry.prepare(&job.download).await;
                let path = state.savepath.join(prepared.path);
                self.add_torrent(id, prepared.torrent, path).await?;
            }
            if pending {
                self.manager.update_state(&[id], DownloadState::Downloading).await?;
            }
            let identity = hash.map_or(Identity::LegacyName(job.download.name), Identity::Hash);
            state.downloads.jobs.insert(id, identity);
        }
        Ok(())
    }

    async fn add_torrent(&self, id: ObjectId, url: url::Url, path: Utf8PathBuf) -> Result<(), qbit_rs::Error> {
        (|| {
            let arg = AddTorrentArg::builder()
                .source(TorrentSource::Urls {
                    urls: vec![url.clone()].into(),
                })
                .savepath(path.to_string())
                .build();
            self.qbit.add_torrent(arg)
        })
        .retry(retry_backoff())
        .notify(|error, delay| {
            warn!(%error, ?delay, %id, "Failed to add torrent, retrying");
        })
        .await
    }

    async fn refresh(&self, state: &mut State) -> Result<(), qbit_rs::Error> {
        let check_id = state.check_id;
        let maindata = (|| self.qbit.sync(check_id))
            .retry(retry_backoff())
            .notify(|error, delay| {
                warn!(%error, ?delay, "Failed to check download status, retrying");
            })
            .await?;
        state.check_id = maindata.rid;
        state.downloads.update(maindata);
        Ok(())
    }

    async fn check(&self, state: &mut State) -> Result<(), ActorProcessingErr> {
        self.refresh(state).await?;
        let changes = state.downloads.changes();
        self.manager
            .update_state(&changes.finished, DownloadState::Finished)
            .await?;
        self.manager
            .update_state(&changes.failed, DownloadState::Failed)
            .await?;
        if !changes.missing.is_empty() {
            self.load_jobs(Jobs::Missing(changes.missing), state).await?;
        }

        Ok(())
    }

    fn should_rename(&self, torrent: &Torrent) -> bool {
        const ONE_HOUR: Duration = Duration::from_secs(3600);
        (|| {
            let added = timestamp(torrent.added_on? as _)
                .elapsed()
                .unwrap_or_else(|_| Duration::from_secs(0));
            Some(added < ONE_HOUR)
        })()
        .unwrap_or(false)
    }

    async fn rename(&self) {
        let res = GetTorrentListArg::builder()
            .sort("added_on".to_owned())
            .limit(100)
            .reverse(true)
            .build()
            .pipe(|arg| self.qbit.get_torrent_list(arg))
            .await;
        let list = match res {
            Ok(list) => list,
            Err(error) => {
                warn!(%error, "Failed to get torrent list");
                return;
            }
        };
        list.into_iter()
            .filter_map(|x| self.should_rename(&x).then_some(x.hash?))
            .into_stream()
            .for_each_concurrent(None, |hash| async move {
                if let Err(error) = self.rename_one(&hash).await {
                    warn!(%hash, %error, "Failed to rename torrent");
                }
            })
            .await;
    }

    async fn rename_one(&self, hash: &str) -> Result<(), qbit_rs::Error> {
        let files = self.qbit.get_torrent_contents(&hash, None).await?;
        if files.is_empty() {
            debug!("Did not find any files to rename");
            return Ok(());
        }
        files
            .into_iter()
            .filter_map(|x| {
                let old = &x.name;
                if let Cow::Owned(new) = normalize_title(old, &self.manager.config.rename.format) {
                    info!("Renaming qbit file {old} -> {new}");
                    Some((x.name, new))
                } else {
                    debug!("Skip renaming qbit file {old}");
                    None
                }
            })
            .map(|(old, new)| async { self.qbit.rename_file(&hash, old, new).await })
            .pipe(try_join_all)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, time::Duration};

    use camino::Utf8PathBuf;
    use mongodb::bson::oid::ObjectId;
    use qbit_rs::{Qbit, model::Credential};
    use serde_json::{from_value, json};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    use url::Url;

    use super::{Changes, Downloads, Identity, Snapshot, default_save_path, entry_hash};

    async fn respond(listener: &TcpListener, status: &str, header: Option<&str>, body: &str) -> String {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        loop {
            let mut chunk = [0; 1024];
            let read = stream.read(&mut chunk).await.unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }

        let header = header.map_or_else(String::new, |header| format!("{header}\r\n"));
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{header}\r\n{body}",
            body.len(),
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        String::from_utf8(request).unwrap()
    }

    fn qbit(address: std::net::SocketAddr) -> Qbit {
        Qbit::new(
            Url::parse(&format!("http://{address}")).unwrap(),
            Credential::new("user", "password"),
        )
    }

    #[tokio::test]
    async fn retries_failed_login_before_loading_default_save_path() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let request = respond(&listener, "403 Forbidden", None, "").await;
            assert!(request.starts_with("POST /api/v2/auth/login "));

            let request = respond(&listener, "200 OK", Some("Set-Cookie: SID=test"), "Ok.").await;
            assert!(request.starts_with("POST /api/v2/auth/login "));

            let request = respond(&listener, "200 OK", None, "/downloads").await;
            assert!(request.starts_with("GET /api/v2/app/defaultSavePath "));
        });

        let path = tokio::time::timeout(Duration::from_secs(20), default_save_path(&qbit(address)))
            .await
            .expect("qBittorrent login retry timed out")
            .expect("qBittorrent login should recover");

        assert_eq!(path, Utf8PathBuf::from("/downloads"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn stops_retrying_login_after_four_attempts() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let request = respond(&listener, "403 Forbidden", None, "").await;
                assert!(request.starts_with("POST /api/v2/auth/login "));
            }
        });

        let result = tokio::time::timeout(Duration::from_secs(20), default_save_path(&qbit(address)))
            .await
            .expect("qBittorrent login retries timed out");

        assert!(result.is_err());
        server.await.unwrap();
    }

    const A: &str = "abcdef0123456789abcdef0123456789abcdef01";
    const B: &str = "1234567890abcdef1234567890abcdef12345678";
    const C: &str = "cccccccccccccccccccccccccccccccccccccccc";

    impl Downloads {
        fn track(&mut self, hash: Option<&str>, name: &str) -> ObjectId {
            let id = ObjectId::new();
            let hash = entry_hash(hash.map(str::to_owned));
            self.jobs.insert(
                id,
                hash.map_or_else(|| Identity::LegacyName(name.into()), Identity::Hash),
            );
            id
        }

        fn apply(&mut self, data: serde_json::Value) -> Changes {
            self.update(from_value(data).unwrap());
            self.changes()
        }
    }

    #[test]
    fn same_name_and_duplicate_hash_jobs_follow_their_own_torrents() {
        let mut downloads = Downloads::default();
        let a = downloads.track(Some(A), "episode");
        let duplicate = downloads.track(Some(&A.to_ascii_uppercase()), "other title");
        let b = downloads.track(Some(B), "episode");
        let missing = downloads.track(Some(C), "episode");

        let changes = downloads.apply(json!({
            "rid": 1, "full_update": true,
            "torrents": {
                (A): {"name": "renamed", "state": "uploading"},
                (B): {"name": "episode", "state": "error"}
            }
        }));
        assert_eq!(HashSet::from_iter(changes.finished), HashSet::from([a, duplicate]));
        assert_eq!(changes.failed, [b]);
        assert_eq!(changes.missing, [missing]);
        assert_eq!(downloads.apply(json!({"rid": 2})), Changes::default());
    }

    #[test]
    fn a_rename_and_nameless_deltas_keep_the_hash_present_until_removed() {
        let mut downloads = Downloads::default();
        let a = downloads.track(Some(A), "episode");
        let b = downloads.track(Some(B), "episode");

        for data in [
            json!({"rid": 1, "full_update": true, "torrents": {
                (A.to_ascii_uppercase()): {"name": "episode", "state": "downloading"},
                (B): {"state": "downloading"}
            }}),
            json!({"rid": 2, "torrents": {(A): {"name": "renamed"}}}),
            json!({"rid": 3, "torrents": {(C): {"name": "episode", "state": "uploading"}}}),
        ] {
            assert_eq!(downloads.apply(data), Changes::default());
        }

        let changes = downloads.apply(json!({
            "rid": 4, "torrents_removed": [A.to_ascii_uppercase()],
            "torrents": {(B): {"state": "missingFiles"}}
        }));
        assert_eq!(changes.missing, [a]);
        assert_eq!(changes.failed, [b]);
        assert!(changes.finished.is_empty());
    }

    #[test]
    fn a_full_reset_discards_old_hashes_and_preserves_cached_completion_for_new_jobs() {
        let mut downloads = Downloads::default();
        let a = downloads.track(Some(A), "same");
        assert_eq!(
            downloads.apply(json!({"rid": 1, "torrents": {(A): {"name": "same"}}})),
            Changes::default()
        );
        let reset = downloads.apply(json!({
            "rid": 2, "full_update": true, "torrents": {(B): {"name": "same", "state": "stalledUP"}}
        }));
        assert_eq!(reset.missing, [a]);
        assert!(reset.finished.is_empty());

        let b = downloads.track(Some(B), "old title");
        assert_eq!(downloads.apply(json!({"rid": 3})).finished, [b]);
    }

    #[test]
    fn legacy_names_bind_only_to_an_unambiguous_hash_and_follow_renames() {
        let mut downloads = Downloads::default();
        let first = downloads.track(None, "episode");
        let second = downloads.track(Some(" "), "episode");
        let placeholder = downloads.track(Some(&"0".repeat(40)), "episode");
        assert_eq!(
            downloads.apply(json!({"rid": 1, "torrents": {
                (A): {"name": "episode", "state": "error"},
                (B): {"name": "episode", "state": "downloading"}
            }})),
            Changes::default()
        );
        assert_eq!(
            downloads.apply(json!({"rid": 2, "torrents_removed": [A]})),
            Changes::default()
        );
        let changes = downloads.apply(json!({
            "rid": 3, "torrents": {
                (A): {"name": "episode", "state": "error"},
                (B): {"name": "renamed", "state": "uploading"}
            }
        }));
        assert_eq!(
            HashSet::from_iter(changes.finished),
            HashSet::from([first, second, placeholder])
        );
        assert!(changes.failed.is_empty());
    }

    #[test]
    fn repeated_adds_wait_for_sync_and_only_missing_hashes_are_retried() {
        let mut downloads = Downloads::default();
        let a = downloads.track(Some(A), "episode");
        let duplicate = downloads.track(Some(A), "episode");
        downloads.track(Some(B), "episode");

        for (hash, submit) in [(A, true), (A, false), (B, true)] {
            let snapshot = Snapshot::new(&downloads.torrents);
            assert_eq!(snapshot.should_submit(Some(hash), &mut downloads.submitted), submit);
        }

        let changes = downloads.apply(json!({"rid": 1, "torrents": {(B): {"name": "episode"}}}));
        assert_eq!(HashSet::from_iter(changes.missing), HashSet::from([a, duplicate]));
        let snapshot = Snapshot::new(&downloads.torrents);
        assert!(snapshot.should_submit(Some(A), &mut downloads.submitted));
        assert!(!snapshot.should_submit(Some(B), &mut downloads.submitted));
    }

    #[test]
    fn explicit_v2_identity_survives_partial_updates_and_removal() {
        let mut downloads = Downloads::default();
        let v2 = format!("{A}abcdef0123456789abcdef01");
        let id = downloads.track(Some(&v2), "episode");
        assert_eq!(
            downloads.apply(json!({"rid": 1, "torrents": {
                (A): {"infohash_v2": v2.to_ascii_uppercase(), "name": "renamed"}
            }})),
            Changes::default()
        );
        assert_eq!(
            downloads.apply(json!({"rid": 2, "torrents": {(A): {"state": "downloading"}}})),
            Changes::default()
        );
        let snapshot = Snapshot::new(&downloads.torrents);
        assert!(!snapshot.should_submit(Some(&v2), &mut downloads.submitted));
        let changes = downloads.apply(json!({
            "rid": 3, "torrents_removed": [A], "torrents": {(B): {"name": "episode", "state": "uploading"}}
        }));
        assert_eq!(changes.missing, [id]);
        assert!(changes.finished.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires an isolated MongoDB instance via FORRIT_TEST_MONGODB_URL"]
    async fn resubmits_only_missing_active_downloads_after_qbittorrent_resets_sync() {
        use std::sync::Arc;

        use forrit_config::{Auth, DownloaderConfig, DownloaderType, QbittorrentConfig, RenameConfig};
        use forrit_core::model::{Download, EntryBase, PartialEntry};

        use super::{DownloadManager, DownloadState, Jobs, QbitActor, State};
        use crate::{db::Storage, downloader::Job};

        let url = std::env::var("FORRIT_TEST_MONGODB_URL").unwrap();
        let client = mongodb::Client::with_uri_str(url).await.unwrap();
        let db = client.database(&format!("forrit_test_{}", ObjectId::new().to_hex()));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let config = QbittorrentConfig {
            url: Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap(),
            auth: Auth {
                username: "test".into(),
                password: "test".into(),
            },
            check_interval: Duration::from_secs(60),
            savepath: Some("/downloads".into()),
        };
        let manager = DownloadManager {
            jobs: Storage::new(db.collection("job")).await.unwrap(),
            entry: Storage::new(db.collection("entry")).await.unwrap(),
            config: Arc::new(DownloaderConfig {
                rename: RenameConfig::default(),
                ty: DownloaderType::Qbittorrent(config.clone()),
            }),
        };
        let entry = |hash: &str| PartialEntry {
            base: EntryBase {
                sourcer: "test".into(),
                guid: hash.into(),
                title: "episode".into(),
                description: None,
                torrent: Url::parse(&format!("http://127.0.0.1/{hash}.torrent")).unwrap(),
                info_hash: hash.into(),
                torrent_name: "episode".into(),
                size: 1,
                mime_type: "application/x-bittorrent".into(),
                pub_date: None,
                link: None,
                group: None,
                elements: Default::default(),
            },
            meta_title: None,
            meta_id: None,
        };
        let a = manager.entry.insert(entry(A)).await.unwrap();
        let b = manager.entry.insert(entry(B)).await.unwrap();
        let c = manager.entry.insert(entry(C)).await.unwrap();
        let new_job = |entry_id, state| Job {
            name: "episode".into(),
            state,
            download: Download {
                entry_id,
                meta_id: None,
                subscription_id: None,
                directory_override: None,
            },
        };
        let active = |entry_id| manager.jobs.insert(new_job(entry_id, DownloadState::Downloading));
        let present = active(a.id).await.unwrap();
        let duplicate = active(a.id).await.unwrap();
        let missing = active(b.id).await.unwrap();
        let also_missing = active(b.id).await.unwrap();
        let cancelled = active(b.id).await.unwrap();
        let orphan = active(ObjectId::new()).await.unwrap();
        let pending = manager
            .jobs
            .insert(new_job(a.id, DownloadState::Pending))
            .await
            .unwrap();
        let actor = QbitActor::new(Arc::new(config), manager);
        let mut state = State {
            check_id: 0,
            downloads: Downloads::default(),
            savepath: "/downloads".into(),
            rename_job: None,
            check_job: tokio::spawn(std::future::pending()),
        };
        let server = tokio::spawn(async move {
            respond(&listener, "200 OK", Some("Set-Cookie: SID=test"), "Ok.").await;
            let data = json!({"rid": 3, "full_update": true, "torrents": {
                (A): {"name": "renamed", "state": "downloading"}
            }});
            let snapshot = respond(&listener, "200 OK", None, &data.to_string()).await;
            assert!(snapshot.starts_with("GET /api/v2/sync/maindata?rid=0 "));
            let add = respond(&listener, "200 OK", None, "Ok.").await;
            assert!(add.starts_with("POST /api/v2/torrents/add "));
            let data = json!({"rid": 17, "full_update": true, "torrents": {
                (A): {"name": "renamed", "state": "downloading"},
                (C): {"name": "episode", "state": "error"}
            }});
            let snapshot = respond(&listener, "200 OK", None, &data.to_string()).await;
            assert!(snapshot.starts_with("GET /api/v2/sync/maindata?rid=3 "));
            let add = respond(&listener, "200 OK", None, "Ok.").await;
            assert!(add.starts_with("POST /api/v2/torrents/add "));
            let data = json!({"rid": 18, "torrents_removed": [C], "torrents": {
                (A): {"state": "uploading"}, (B): {"name": "also renamed", "state": "downloading"}
            }});
            let delta = respond(&listener, "200 OK", None, &data.to_string()).await;
            assert!(delta.starts_with("GET /api/v2/sync/maindata?rid=17 "));
            let data = json!({"rid": 19, "torrents": {(B): {"state": "stoppedUP"}}});
            let delta = respond(&listener, "200 OK", None, &data.to_string()).await;
            assert!(delta.starts_with("GET /api/v2/sync/maindata?rid=18 "));
        });
        let fresh = tokio::time::timeout(Duration::from_secs(10), async {
            actor.load_jobs(Jobs::Startup, &mut state).await.unwrap();
            actor
                .manager
                .update_state(&[cancelled.id], DownloadState::Cancelled)
                .await
                .unwrap();
            let fresh = actor
                .manager
                .jobs
                .insert(new_job(c.id, DownloadState::Pending))
                .await
                .unwrap();
            actor.load_jobs(Jobs::New(fresh.id), &mut state).await.unwrap();
            actor.check(&mut state).await.unwrap();
            actor.check(&mut state).await.unwrap();
            actor.check(&mut state).await.unwrap();
            server.await.unwrap();
            fresh
        })
        .await
        .unwrap();
        for id in [present.id, duplicate.id, pending.id, missing.id, also_missing.id] {
            assert_eq!(
                actor.manager.jobs.get_one(id).await.unwrap().unwrap().state,
                DownloadState::Finished
            );
        }
        for id in [orphan.id, fresh.id] {
            assert_eq!(
                actor.manager.jobs.get_one(id).await.unwrap().unwrap().state,
                DownloadState::Failed
            );
        }
        assert_eq!(
            actor.manager.jobs.get_one(cancelled.id).await.unwrap().unwrap().state,
            DownloadState::Cancelled
        );
        state.check_job.abort();
        db.drop().await.unwrap();
    }
}
