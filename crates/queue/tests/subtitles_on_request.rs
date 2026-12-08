//! English SRT files made on request, after the import, against a loopback NNTP server:
//! the same SRT and the same reads as at import, reads counted as health work, and no new
//! read while playback is open.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use infinidysk_core::subtitle::{Reader, Step};
use infinidysk_core::{FileMeta, blob};
use infinidysk_db::{Db, Item, JobStatus};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode, Workload};
use infinidysk_queue::import::{OnRequest, Playing, Unmade, on_request};
use infinidysk_queue::{Queue, Submission};
use infinidysk_testkit::{Article, GeneratedMkv, LoopbackServer, MkvSpec, SubtitleSpec, post};

/// Small articles, so a block's articles are a small share of the file's.
const ARTICLE: usize = 512;
const PREFIX: &str = "s";
const VIDEO: &str = "/content/tv/job/job.mkv";

/// One NZB `<file>` per posted `(subject, articles, file length, article size)`, `bytes`
/// padded like yEnc overhead.
fn nzb(files: &[(&str, &[Article], usize, usize)]) -> Vec<u8> {
    let mut xml = String::from("<?xml version=\"1.0\"?>\n<nzb>\n");
    for (subject, articles, len, size) in files {
        write!(
            xml,
            "<file poster=\"p\" date=\"0\" subject=\"{subject}\"><groups><group>a.b</group></groups><segments>"
        )
        .unwrap();
        for (i, a) in articles.iter().enumerate() {
            let id = &a.message_id;
            let payload = (*size).min(len - i * size);
            let bytes = payload + payload / 50 + 1;
            write!(
                xml,
                "<segment bytes=\"{bytes}\" number=\"{}\">{id}</segment>",
                i + 1
            )
            .unwrap();
        }
        xml.push_str("</segments></file>\n");
    }
    xml.push_str("</nzb>\n");
    xml.into_bytes()
}

/// A client with `server` as its one provider.
fn client(server: &LoopbackServer) -> Client {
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
    Client::new([Provider {
        pool: Pool::new(endpoint, config, Downloads::new(32)).unwrap(),
        key: "p0".to_owned(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }])
}

/// A queue on `server` with its own SQLite database, and its client.
async fn queue(server: &LoopbackServer) -> (Queue, Arc<Client>) {
    let client = Arc::new(client(server));
    let path = std::env::temp_dir().join(format!(
        "infinidysk-subtitles-on-request-{}.sqlite",
        infinidysk_core::ItemId::new()
    ));
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    (Queue::new(db, Arc::clone(&client)), client)
}

/// A generated file posted in `article`-byte articles.
struct Posted {
    file: GeneratedMkv,
    articles: Vec<Article>,
    article: usize,
    xml: Vec<u8>,
}

fn posted(spec: &MkvSpec, article: usize) -> Posted {
    let file = spec.generate();
    let articles = post(PREFIX, "Clip.mkv", &file.data, article);
    let xml = nzb(&[("Clip.mkv", &articles, file.data.len(), article)]);
    Posted {
        file,
        articles,
        article,
        xml,
    }
}

/// What one import did.
struct Imported {
    server: LoopbackServer,
    db: Db,
    /// Message ids of the bodies fetched, once per fetch.
    served: Vec<String>,
    video: Item,
    /// The queue's client.
    client: Arc<Client>,
}

/// Imports `posted` on a fresh server, with SRTs made at import when `subtitles`.
async fn import(posted: &Posted, subtitles: bool) -> Imported {
    let server = LoopbackServer::start(posted.articles.clone())
        .await
        .unwrap();
    let (queue, client) = queue(&server).await;
    if subtitles {
        queue.enable_subtitles();
    }
    let db = queue.db().clone();
    let job = Submission {
        file_name: "job.nzb",
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue.enqueue(&job, &posted.xml).await.unwrap();
    assert!(queue.process_next().await);
    let history = db.history_entry(id).await.unwrap().unwrap();
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    let video = db.item_by_path(VIDEO).await.unwrap().unwrap();
    Imported {
        served: server.served(),
        server,
        db,
        video,
        client,
    }
}

/// The stored metadata of `imported`'s video.
async fn meta(imported: &Imported) -> FileMeta {
    let id = imported.video.meta_blob.unwrap();
    blob::decode_meta(&imported.db.blob(id).await.unwrap().unwrap()).unwrap()
}

/// Message ids of the articles holding any byte of `ranges`.
fn articles_over(posted: &Posted, ranges: &[Range<u64>]) -> BTreeSet<String> {
    let article = posted.article as u64;
    ranges
        .iter()
        .filter(|r| r.start < r.end)
        .flat_map(|r| r.start / article..=(r.end - 1) / article)
        .map(|index| format!("{PREFIX}-{index}@loopback"))
        .collect()
}

/// Bytes of the bodies `served` fetched, counting each fetch.
fn fetched(posted: &Posted, served: &[String]) -> u64 {
    served
        .iter()
        .map(|id| {
            let index: usize = id
                .strip_prefix(&format!("{PREFIX}-"))
                .and_then(|rest| rest.strip_suffix("@loopback"))
                .unwrap()
                .parse()
                .unwrap();
            posted
                .article
                .min(posted.file.data.len() - index * posted.article) as u64
        })
        .sum()
}

/// Every range the reader asks for when it reads `data` in memory.
fn reader_ranges(data: &[u8]) -> Vec<Range<u64>> {
    let len = data.len() as u64;
    let mut reader = Reader::new(len);
    let mut read = Vec::new();
    let mut asked = Vec::new();
    loop {
        match reader.next(&read) {
            Step::Done(_) => return asked,
            Step::Need(ranges) => {
                read = ranges
                    .iter()
                    .map(|r| {
                        let (start, end) = (r.start.min(len), r.end.min(len));
                        let bytes = data
                            [usize::try_from(start).unwrap()..usize::try_from(end).unwrap()]
                            .to_vec();
                        (r.start, bytes)
                    })
                    .collect();
                asked.extend(ranges.iter().map(|r| r.start..r.end));
            }
        }
    }
}

fn never() -> Playing {
    Arc::new(|| false)
}

fn english_and_others() -> MkvSpec {
    MkvSpec::text_subtitles(vec![
        SubtitleSpec::new(Some("ger"), Some("de"), false),
        SubtitleSpec::new(Some("eng"), Some("en"), false),
        SubtitleSpec::new(Some("fre"), Some("fr"), false),
    ])
}

/// Bytes `client` fetched for `workload`.
fn bytes(client: &Client, workload: Workload) -> u64 {
    client.stats()[0].workloads[workload as usize].bytes
}

/// What making an SRT on request did.
struct Made {
    result: Result<OnRequest, Unmade>,
    /// Message ids of the bodies fetched, once per fetch.
    served: Vec<String>,
    client: Arc<Client>,
}

/// Makes `imported`'s SRT on request on its own server, with a client of its own.
async fn make(imported: &Imported, playing: Playing) -> Made {
    let before = imported.server.served().len();
    let client = Arc::new(client(&imported.server));
    let made = on_request(&client, VIDEO, &meta(imported).await, playing).await;
    let served = imported.server.served()[before..].to_vec();
    Made {
        result: made,
        served,
        client,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_srt_made_on_request_is_the_one_made_at_import_from_the_same_reads() {
    let posted = posted(&english_and_others(), ARTICLE);
    let baseline = import(&posted, false).await;
    let at_import = import(&posted, true).await;
    let later = import(&posted, false).await;

    // The on-request mode's import is an import without SRTs; that the mode makes it one
    // is tested in `crates/infinidysk/tests/subtitles_on_request.rs`.
    let sorted = |served: &[String]| {
        let mut served = served.to_vec();
        served.sort();
        served
    };
    assert_eq!(sorted(&later.served), sorted(&baseline.served));
    assert_eq!(later.db.subtitle(later.video.id).await.unwrap(), None);

    let Made {
        result: made,
        served,
        client,
    } = make(&later, never()).await;
    let made = made.unwrap();
    // Read as health work, which the segment cache does not keep; the import as queue work.
    assert!(bytes(&client, Workload::Health) > 0);
    assert_eq!(bytes(&client, Workload::Queue), 0);
    assert!(bytes(&later.client, Workload::Queue) > 0);
    assert_eq!(bytes(&later.client, Workload::Health), 0);
    let stored = at_import
        .db
        .subtitle(at_import.video.id)
        .await
        .unwrap()
        .unwrap();
    let stored =
        blob::decode_subtitle(&at_import.db.blob(stored.blob).await.unwrap().unwrap()).unwrap();
    assert_eq!(made.srt.text.as_bytes(), stored);
    assert_eq!(made.srt.text, posted.file.srt(4));
    assert_eq!(made.srt.track, 4);

    // On request, exactly the articles of the reader's ranges are fetched; at import, the
    // articles beyond what the import reads anyway are among them.
    let ranges = reader_ranges(&posted.file.data);
    let wanted = articles_over(&posted, &ranges);
    let on_request: BTreeSet<String> = served.iter().cloned().collect();
    assert_eq!(on_request, wanted);
    // At import the same articles are read: fetched by the subtitle step or by the import
    // before it.
    let at_import_served: BTreeSet<&String> = at_import.served.iter().collect();
    for id in &wanted {
        assert!(
            at_import_served.contains(id),
            "{id} of the reader's ranges was not fetched at import"
        );
    }
    let read_anyway: BTreeSet<&String> = baseline.served.iter().collect();
    for id in at_import
        .served
        .iter()
        .filter(|id| !read_anyway.contains(id))
    {
        assert!(
            wanted.contains(id),
            "{id} is not an article of the reader's ranges"
        );
    }
    assert_eq!(
        made.read_bytes,
        ranges.iter().map(|r| r.end - r.start).sum::<u64>()
    );
    // The same bytes are fetched for the SRT in both modes: at import, those of the
    // reader's articles (fetched by the subtitle step, or by the import before it); on
    // request, those of every fetch, so an article fetched twice counts twice.
    let for_the_srt_at_import: Vec<String> = at_import
        .served
        .iter()
        .filter(|id| wanted.contains(*id))
        .cloned()
        .collect();
    assert_eq!(
        fetched(&posted, &served),
        fetched(&posted, &for_the_srt_at_import),
        "fetched more than once on request: {:?}",
        served
            .iter()
            .filter(|id| served.iter().filter(|other| other == id).count() > 1)
            .collect::<BTreeSet<_>>()
    );
    println!(
        "fetched on request {} bytes, at import {} bytes beyond the import's own {} \
         (file {} bytes, {} rounds)",
        fetched(&posted, &served),
        fetched(&posted, &at_import.served) - fetched(&posted, &baseline.served),
        fetched(&posted, &baseline.served),
        posted.file.data.len(),
        made.rounds
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn no_article_is_fetched_while_playback_is_open() {
    let posted = posted(&english_and_others(), ARTICLE);
    let later = import(&posted, false).await;
    let open = Arc::new(AtomicBool::new(true));
    let playing: Playing = {
        let open = Arc::clone(&open);
        Arc::new(move || open.load(Ordering::SeqCst))
    };
    let before = later.server.body_commands();
    let client = Arc::new(client(&later.server));
    let meta = meta(&later).await;
    let task = tokio::spawn(async move { on_request(&client, VIDEO, &meta, playing).await });

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        later.server.body_commands(),
        before,
        "an article was asked for while playback was open"
    );
    assert!(!task.is_finished());

    open.store(false, Ordering::SeqCst);
    let made = tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(made.srt.text, posted.file.srt(4));
    assert!(later.server.body_commands() > before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_without_english_text_gets_the_readers_reason() {
    let posted = posted(
        &MkvSpec::text_subtitles(vec![
            SubtitleSpec::new(Some("ger"), Some("de"), false),
            SubtitleSpec::new(Some("eng"), Some("en"), false).codec("S_HDMV/PGS"),
        ]),
        ARTICLE,
    );
    let later = import(&posted, false).await;
    let Err(Unmade::Reader(reason)) = make(&later, never()).await.result else {
        panic!("the reader gave no reason");
    };
    assert!(
        reason.contains("no English text subtitle track"),
        "{reason}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn no_new_read_starts_once_playback_opens_mid_make() {
    const FREE_CALLS: usize = 3;
    let posted = posted(&english_and_others(), ARTICLE);
    let later = import(&posted, false).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let blocked = Arc::new(AtomicBool::new(false));
    let released = Arc::new(AtomicBool::new(false));
    // Free for the first few reads, then playing until released.
    let playing: Playing = {
        let (calls, blocked, released) = (
            Arc::clone(&calls),
            Arc::clone(&blocked),
            Arc::clone(&released),
        );
        Arc::new(move || {
            if calls.fetch_add(1, Ordering::SeqCst) < FREE_CALLS || released.load(Ordering::SeqCst)
            {
                return false;
            }
            blocked.store(true, Ordering::SeqCst);
            true
        })
    };
    let before = later.server.body_commands();
    let client = Arc::new(client(&later.server));
    let meta = meta(&later).await;
    let task = tokio::spawn(async move { on_request(&client, VIDEO, &meta, playing).await });

    tokio::time::timeout(Duration::from_secs(30), async {
        while !blocked.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // Reads already started finish.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let during = later.server.body_commands();
    assert!(during > before, "the make read before playback opened");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        later.server.body_commands(),
        during,
        "a read started while playback was open"
    );
    assert!(!task.is_finished());

    released.store(true, Ordering::SeqCst);
    let made = tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(made.srt.text, posted.file.srt(4));
    assert!(calls.load(Ordering::SeqCst) > FREE_CALLS);
}
