//! SRTs made on request against a loopback NNTP server: what requests answer, what is
//! stored and listed, and the playback gate.

use std::fmt::Write as _;
use std::time::Duration;

use infinidysk_core::{BlobId, ItemKind};
use infinidysk_db::{HealthState, JobStatus};
use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_queue::{Queue, Submission};
use infinidysk_stream::Budget;
use infinidysk_testkit::{Article, GeneratedMkv, LoopbackServer, MkvSpec, SubtitleSpec, post};
use infinidysk_vfs::{Delivery, Node, Origin, Vfs};

use super::*;

const ARTICLE: usize = 512;
const VIDEO: &str = "/content/tv/job/job.mkv";
const FOLDER: &str = "/content/tv/job";

/// The NZB of one file posted as `articles`, `len` bytes in `ARTICLE`-byte articles.
fn nzb(articles: &[Article], len: usize) -> Vec<u8> {
    let mut xml = String::from(
        "<?xml version=\"1.0\"?>\n<nzb>\n<file poster=\"p\" date=\"0\" subject=\"Clip.mkv\">\
         <groups><group>a.b</group></groups><segments>",
    );
    for (i, a) in articles.iter().enumerate() {
        let payload = ARTICLE.min(len - i * ARTICLE);
        let bytes = payload + payload / 50 + 1;
        write!(
            xml,
            "<segment bytes=\"{bytes}\" number=\"{}\">{}</segment>",
            i + 1,
            a.message_id
        )
        .unwrap();
    }
    xml.push_str("</segments></file>\n</nzb>\n");
    xml.into_bytes()
}

fn client(server: &LoopbackServer) -> Arc<Client> {
    let config = PoolConfig {
        max_connections: 5,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    Arc::new(Client::new([Provider {
        pool: Pool::new(endpoint, config, Downloads::new(32)).unwrap(),
        key: "p0".to_owned(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]))
}

/// A generated MKV imported without SRTs, with a request service and a listing over it.
struct Fixture {
    file: GeneratedMkv,
    server: LoopbackServer,
    db: Db,
    /// Lists SRTs; reads no article (its client has no provider).
    vfs: Arc<Vfs>,
    subtitles: Arc<Subtitles>,
    video: Item,
}

impl Fixture {
    async fn new(spec: &MkvSpec, on_request: bool) -> Self {
        let file = spec.generate();
        let articles = post("s", "Clip.mkv", &file.data, ARTICLE);
        let xml = nzb(&articles, file.data.len());
        let server = LoopbackServer::start(articles).await.unwrap();
        let path = std::env::temp_dir().join(format!(
            "infinidysk-subtitles-on-request-{}.sqlite",
            ItemId::new()
        ));
        let db = Db::connect(&format!("sqlite:{}", path.display()))
            .await
            .unwrap();
        let queue = Queue::new(db.clone(), client(&server));
        let submission = Submission {
            file_name: "job.nzb",
            category: "tv",
            priority: 0,
            post_processing: 0,
        };
        let job = queue.enqueue(&submission, &xml).await.unwrap();
        assert!(queue.process_next().await);
        let history = db.history_entry(job).await.unwrap().unwrap();
        assert_eq!(
            history.status,
            JobStatus::Completed,
            "{:?}",
            history.fail_message
        );
        let video = db.item_by_path(VIDEO).await.unwrap().unwrap();
        assert_eq!(db.subtitle(video.id).await.unwrap(), None);
        let vfs = Arc::new(
            Vfs::new(
                db.clone(),
                Arc::new(Client::new([])),
                Budget::new(1),
                0,
                "/mnt",
            )
            .with_subtitles(),
        );
        let subtitles = Arc::new(Subtitles::new(
            db.clone(),
            client(&server),
            Arc::new(crate::app::playback(&vfs)),
            on_request,
        ));
        Self {
            file,
            server,
            db,
            vfs,
            subtitles,
            video,
        }
    }

    /// The state of `id` once it is no longer being made.
    async fn settled(&self, id: ItemId) -> State {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match self.subtitles.state(id).await.unwrap() {
                    State::Making => tokio::time::sleep(Duration::from_millis(10)).await,
                    state => return state,
                }
            }
        })
        .await
        .unwrap()
    }

    async fn names(&self, path: &str) -> Vec<String> {
        let node = self.vfs.lookup(path).await.unwrap().unwrap();
        self.vfs
            .list(&node)
            .await
            .unwrap()
            .iter()
            .map(Node::name)
            .collect()
    }

    /// A file named `name` beside the video, on a copy of the video's metadata.
    async fn sibling(&self, name: &str) -> Item {
        let folder = self.db.item_by_path(FOLDER).await.unwrap().unwrap();
        let meta = self
            .db
            .blob(self.video.meta_blob.unwrap())
            .await
            .unwrap()
            .unwrap();
        let mut item = Item::child(&folder, name, ItemKind::NzbFile).unwrap();
        let copy = BlobId::new();
        item.meta_blob = Some(copy);
        item.size = self.video.size;
        self.db
            .insert(&[item.clone()], &[(copy, &meta[..])])
            .await
            .unwrap();
        item
    }

    async fn stored(&self) -> Vec<u8> {
        let subtitle = self.db.subtitle(self.video.id).await.unwrap().unwrap();
        blob::decode_subtitle(&self.db.blob(subtitle.blob).await.unwrap().unwrap()).unwrap()
    }
}

fn english_and_others() -> MkvSpec {
    MkvSpec::text_subtitles(vec![
        SubtitleSpec::new(Some("ger"), Some("de"), false),
        SubtitleSpec::new(Some("eng"), Some("en"), false),
        SubtitleSpec::new(Some("fre"), Some("fr"), false),
    ])
}

#[test]
fn the_modes_follow_both_experiments() {
    let modes = |english: bool, on_request: bool| {
        Modes::of(|name| {
            (name == ENGLISH_SUBTITLES && english)
                || (name == ENGLISH_SUBTITLES_ON_REQUEST && on_request)
        })
    };
    let off = Modes {
        at_import: false,
        listed: false,
        on_request: false,
    };
    assert_eq!(modes(false, false), off);
    assert_eq!(modes(false, true), off);
    assert_eq!(
        modes(true, false),
        Modes {
            at_import: true,
            listed: true,
            on_request: false,
        }
    );
    assert_eq!(
        modes(true, true),
        Modes {
            at_import: false,
            listed: true,
            on_request: true,
        }
    );
}

#[test]
fn states_answer_as_the_api_documents() {
    let json = |state: State| serde_json::to_value(state).unwrap();
    assert_eq!(
        json(State::Stored { size_bytes: 7 }),
        serde_json::json!({"state": "stored", "size_bytes": 7})
    );
    assert_eq!(json(State::Making), serde_json::json!({"state": "making"}));
    assert_eq!(
        json(State::Refused {
            reason: NOT_MKV.to_owned()
        }),
        serde_json::json!({"state": "refused", "reason": NOT_MKV})
    );
    assert_eq!(
        json(State::NotAsked),
        serde_json::json!({"state": "not_asked"})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_makes_stores_and_lists_the_srt_once() {
    let f = Fixture::new(&english_and_others(), true).await;
    let id = f.video.id;
    assert_eq!(f.subtitles.state(id).await.unwrap(), State::NotAsked);
    assert_eq!(f.names(FOLDER).await, ["job.mkv"]);

    // Holding the turn keeps the make waiting, so the second request finds it.
    let turn = Arc::clone(&f.subtitles.turn).acquire_owned().await.unwrap();
    assert_eq!(f.subtitles.request(id).await.unwrap(), Taken::Started);
    assert_eq!(
        f.subtitles.request(id).await.unwrap(),
        Taken::Already(State::Making)
    );
    assert_eq!(f.subtitles.state(id).await.unwrap(), State::Making);
    drop(turn);

    let srt = f.file.srt(4);
    assert_eq!(
        f.settled(id).await,
        State::Stored {
            size_bytes: srt.len() as u64
        }
    );
    assert_eq!(f.stored().await, srt.as_bytes());
    assert_eq!(f.names(FOLDER).await, ["job.mkv", "job.en.srt"]);
    let served = f.server.served().len();
    assert_eq!(
        f.subtitles.request(id).await.unwrap(),
        Taken::Already(State::Stored {
            size_bytes: srt.len() as u64
        })
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        f.server.served().len(),
        served,
        "a stored SRT is not made again"
    );

    let unknown = ItemId::new();
    assert!(matches!(
        f.subtitles.request(unknown).await,
        Err(Refusal::NotFound)
    ));
    assert!(matches!(
        f.subtitles.state(unknown).await,
        Err(Refusal::NotFound)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_that_cannot_get_an_srt_are_refused_with_the_reason() {
    let f = Fixture::new(&english_and_others(), true).await;
    let bodies = f.server.body_commands();

    let text = f.sibling("job.txt").await;
    let folder = f.db.item_by_path(FOLDER).await.unwrap().unwrap();
    for item in [&text, &folder] {
        assert!(
            matches!(f.subtitles.request(item.id).await, Err(Refusal::Bad(reason)) if reason == NOT_MKV)
        );
        assert_eq!(
            f.subtitles.state(item.id).await.unwrap(),
            State::Refused {
                reason: NOT_MKV.to_owned()
            }
        );
    }

    f.sibling("JOB.en.srt").await;
    assert!(matches!(
        f.subtitles.request(f.video.id).await,
        Err(Refusal::Conflict(reason)) if reason == NAME_TAKEN
    ));
    assert_eq!(
        f.subtitles.state(f.video.id).await.unwrap(),
        State::Refused {
            reason: NAME_TAKEN.to_owned()
        }
    );
    // Give a make that should not have started time to ask for an article.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.server.body_commands(), bodies);
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_are_refused_while_the_mode_is_off() {
    let f = Fixture::new(&english_and_others(), false).await;
    assert!(matches!(
        f.subtitles.request(f.video.id).await,
        Err(Refusal::Off)
    ));
    assert_eq!(
        f.subtitles.state(f.video.id).await.unwrap(),
        State::NotAsked
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_srt_waits_while_the_video_plays() {
    let f = Fixture::new(&english_and_others(), true).await;
    let node = f.vfs.lookup(VIDEO).await.unwrap().unwrap();
    let origin = Origin {
        delivery: Delivery::WebDav,
        client: "test".into(),
        player: None,
    };
    let handle = f.vfs.open(&node, origin).await.unwrap().unwrap();
    assert!(!f.vfs.sessions().open().is_empty());
    let bodies = f.server.body_commands();

    assert_eq!(
        f.subtitles.request(f.video.id).await.unwrap(),
        Taken::Started
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        f.server.body_commands(),
        bodies,
        "an article was asked for during playback"
    );
    assert_eq!(f.subtitles.state(f.video.id).await.unwrap(), State::Making);

    drop(handle);
    let srt = f.file.srt(4);
    assert_eq!(
        f.settled(f.video.id).await,
        State::Stored {
            size_bytes: srt.len() as u64
        }
    );
    assert_eq!(f.stored().await, srt.as_bytes());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_without_english_text_ends_refused_with_the_readers_reason() {
    let spec = MkvSpec::text_subtitles(vec![
        SubtitleSpec::new(Some("ger"), Some("de"), false),
        SubtitleSpec::new(Some("eng"), Some("en"), false).codec("S_HDMV/PGS"),
    ]);
    let f = Fixture::new(&spec, true).await;
    assert_eq!(
        f.subtitles.request(f.video.id).await.unwrap(),
        Taken::Started
    );
    let State::Refused { reason } = f.settled(f.video.id).await else {
        panic!("the file got an SRT");
    };
    assert!(
        reason.contains("no English text subtitle track"),
        "{reason}"
    );
    assert_eq!(f.db.subtitle(f.video.id).await.unwrap(), None);
    assert_eq!(f.names(FOLDER).await, ["job.mkv"]);
}

/// The status and error text `refusal` answers with.
async fn refused(refusal: Refusal) -> (StatusCode, String) {
    use axum::response::IntoResponse as _;
    let response = Fail::from(refusal).into_response();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    (status, body["error"].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn requests_answer_with_the_status_the_api_documents() {
    let (status, Json(state)) = answer(Taken::Started);
    assert_eq!((status, state), (StatusCode::ACCEPTED, State::Making));
    let stored = State::Stored { size_bytes: 7 };
    let (status, Json(state)) = answer(Taken::Already(stored.clone()));
    assert_eq!((status, state), (StatusCode::OK, stored));
    let (status, Json(state)) = answer(Taken::Already(State::Making));
    assert_eq!((status, state), (StatusCode::OK, State::Making));

    assert_eq!(
        refused(Refusal::NotFound).await,
        (StatusCode::NOT_FOUND, "not found".to_owned())
    );
    assert_eq!(
        refused(Refusal::Off).await,
        (StatusCode::CONFLICT, OFF.to_owned())
    );
    assert_eq!(
        refused(Refusal::Bad(NOT_MKV.to_owned())).await,
        (StatusCode::BAD_REQUEST, NOT_MKV.to_owned())
    );
    assert_eq!(
        refused(Refusal::Conflict(NAME_TAKEN.to_owned())).await,
        (StatusCode::CONFLICT, NAME_TAKEN.to_owned())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_being_replaced_is_refused() {
    let f = Fixture::new(&english_and_others(), true).await;
    let bodies = f.server.body_commands();
    for state in [HealthState::Hidden, HealthState::Repairing] {
        let folder = f.db.item_by_path(FOLDER).await.unwrap().unwrap();
        let mut item = Item::child(&folder, &format!("{state:?}.mkv"), ItemKind::NzbFile).unwrap();
        let meta = BlobId::new();
        item.meta_blob = Some(meta);
        item.health_state = state;
        f.db.insert(&[item.clone()], &[(meta, b"meta")])
            .await
            .unwrap();
        assert!(matches!(
            f.subtitles.request(item.id).await,
            Err(Refusal::Conflict(reason)) if reason == REPLACED
        ));
        assert_eq!(
            f.subtitles.state(item.id).await.unwrap(),
            State::Refused {
                reason: REPLACED.to_owned()
            }
        );
    }
    assert_eq!(f.server.body_commands(), bodies);
}

/// Waits until no request for `id` is kept.
async fn forgotten(subtitles: &Subtitles, id: ItemId) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while subtitles.asked().contains_key(&id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_make_whose_srt_was_stored_meanwhile_reads_nothing() {
    let f = Fixture::new(&english_and_others(), true).await;
    let id = f.video.id;
    let bodies = f.server.body_commands();
    let turn = Arc::clone(&f.subtitles.turn).acquire_owned().await.unwrap();
    assert_eq!(f.subtitles.request(id).await.unwrap(), Taken::Started);
    let srt = b"1\n00:00:01,000 --> 00:00:02,000\nmeanwhile\n\n";
    let encoded = blob::encode_subtitle(srt).unwrap();
    assert!(
        f.db.store_subtitle(id, &encoded, srt.len() as u64)
            .await
            .unwrap()
    );
    drop(turn);

    forgotten(&f.subtitles, id).await;
    assert_eq!(
        f.subtitles.state(id).await.unwrap(),
        State::Stored {
            size_bytes: srt.len() as u64
        }
    );
    assert_eq!(f.stored().await, srt);
    assert_eq!(f.server.body_commands(), bodies);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_make_for_a_file_deleted_meanwhile_reads_and_stores_nothing() {
    let f = Fixture::new(&english_and_others(), true).await;
    let id = f.video.id;
    let bodies = f.server.body_commands();
    let blobs = f.db.blob_ids().await.unwrap().len();
    let turn = Arc::clone(&f.subtitles.turn).acquire_owned().await.unwrap();
    assert_eq!(f.subtitles.request(id).await.unwrap(), Taken::Started);
    f.db.delete_item(id).await.unwrap();
    let left = f.db.blob_ids().await.unwrap().len();
    assert!(left < blobs, "the file's blobs went with it");
    drop(turn);

    forgotten(&f.subtitles, id).await;
    assert!(matches!(
        f.subtitles.state(id).await,
        Err(Refusal::NotFound)
    ));
    assert_eq!(f.server.body_commands(), bodies);
    assert_eq!(f.db.blob_ids().await.unwrap().len(), left);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_make_checks_the_file_again_when_its_turn_comes() {
    use infinidysk_db::{HealthStatus, Recheck};

    let f = Fixture::new(&english_and_others(), true).await;
    let id = f.video.id;
    let bodies = f.server.body_commands();
    let turn = Arc::clone(&f.subtitles.turn).acquire_owned().await.unwrap();
    assert_eq!(f.subtitles.request(id).await.unwrap(), Taken::Started);
    let status = HealthStatus {
        state: HealthState::Hidden,
        ..HealthStatus::default()
    };
    f.db.set_health(id, &status, Recheck::None).await.unwrap();
    drop(turn);

    assert_eq!(
        f.settled(id).await,
        State::Refused {
            reason: REPLACED.to_owned()
        }
    );
    assert_eq!(f.server.body_commands(), bodies);
    assert_eq!(f.db.subtitle(id).await.unwrap(), None);
}
