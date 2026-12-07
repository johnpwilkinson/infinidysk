//! English SRT files made at import from an MKV's own subtitle blocks, against a loopback
//! NNTP server: what is stored, listed and read, and which articles the import fetches.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use infinidysk_core::subtitle::SRT_SUFFIX;
use infinidysk_core::{JobId, blob, media};
use infinidysk_db::{Db, HealthState, HealthStatus, Item, JobStatus, Recheck, Subtitle};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_queue::{Queue, Submission};
use infinidysk_stream::Budget;
use infinidysk_testkit::{Article, GeneratedMkv, LoopbackServer, MkvSpec, SubtitleSpec, post};
use infinidysk_vfs::{Delivery, Node, Origin, Vfs};
use tokio::io::AsyncReadExt as _;

/// Small articles, so a block's articles are a small share of the file's.
const ARTICLE: usize = 512;
const PREFIX: &str = "s";
const MOUNT: &str = "/mnt";
const VIDEO: &str = "/content/tv/job/job.mkv";
const SRT: &str = "/content/tv/job/job.en.srt";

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

/// A queue on `server` with its own SQLite database.
async fn queue(server: &LoopbackServer) -> Queue {
    let client = client(server);
    let path = std::env::temp_dir().join(format!(
        "infinidysk-subtitles-{}.sqlite",
        infinidysk_core::ItemId::new()
    ));
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    Queue::new(db, Arc::new(client))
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
    job: JobId,
    elapsed: Duration,
    /// BODY commands sent, answered or not.
    bodies: usize,
}

/// Imports `posted` on a fresh server, with SRTs made when `subtitles`.
async fn import(posted: &Posted, subtitles: bool) -> Imported {
    import_from(posted, posted.articles.clone(), subtitles).await
}

/// Imports `posted` from a fresh server holding only `articles`; the job must complete.
async fn import_from(posted: &Posted, articles: Vec<Article>, subtitles: bool) -> Imported {
    let server = LoopbackServer::start(articles).await.unwrap();
    let queue = queue(&server).await;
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
    let started = Instant::now();
    let id = queue.enqueue(&job, &posted.xml).await.unwrap();
    assert!(queue.process_next().await);
    let elapsed = started.elapsed();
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
        bodies: server.body_commands(),
        server,
        db,
        video,
        job: id,
        elapsed,
    }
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

fn vfs(db: &Db, subtitles: bool) -> Vfs {
    let vfs = Vfs::new(
        db.clone(),
        Arc::new(Client::new([])),
        Budget::new(1),
        0,
        MOUNT,
    );
    if subtitles { vfs.with_subtitles() } else { vfs }
}

async fn names(vfs: &Vfs, path: &str) -> Vec<String> {
    let node = vfs.lookup(path).await.unwrap().unwrap();
    vfs.list(&node)
        .await
        .unwrap()
        .iter()
        .map(Node::name)
        .collect()
}

async fn read(vfs: &Vfs, node: &Node) -> Vec<u8> {
    let origin = Origin {
        delivery: Delivery::WebDav,
        client: "test".into(),
        player: None,
    };
    let mut handle = vfs.open(node, origin).await.unwrap().unwrap();
    let mut out = Vec::new();
    handle.read_to_end(&mut out).await.unwrap();
    out
}

async fn stored(db: &Db, subtitle: Subtitle) -> Vec<u8> {
    blob::decode_subtitle(&db.blob(subtitle.blob).await.unwrap().unwrap()).unwrap()
}

fn english_and_others() -> MkvSpec {
    MkvSpec::text_subtitles(vec![
        SubtitleSpec::new(Some("ger"), Some("de"), false),
        SubtitleSpec::new(Some("eng"), Some("en"), false),
        SubtitleSpec::new(Some("fre"), Some("fr"), false),
    ])
}

#[tokio::test(flavor = "multi_thread")]
async fn the_english_track_is_stored_listed_and_read_from_its_own_blocks() {
    let posted = posted(&english_and_others(), ARTICLE);
    let baseline = import(&posted, false).await;
    let on = import(&posted, true).await;
    let db = &on.db;

    // Stored with the video.
    let subtitle = db.subtitle(on.video.id).await.unwrap().unwrap();
    let srt = posted.file.srt(4);
    assert_eq!(String::from_utf8(stored(db, subtitle).await).unwrap(), srt);
    assert_eq!(subtitle.size, srt.len() as u64);

    // Only the head, Tags, Cues and the chosen track's blocks were read beyond what the
    // import reads anyway.
    let mut allowed: BTreeSet<String> = baseline.served.iter().cloned().collect();
    let mut ranges = posted.file.index_reads();
    ranges.extend(block_ranges(&posted.file, 4));
    allowed.extend(articles_over(&posted, &ranges));
    for id in &on.served {
        assert!(
            allowed.contains(id),
            "{id} is not an article of the subtitle's reads"
        );
    }
    let size = posted.file.data.len() as u64;
    let bytes = fetched(&posted, &on.served);
    println!(
        "fetched {bytes} of {size} bytes ({} without SRTs), in {} ms",
        fetched(&posted, &baseline.served),
        on.elapsed.as_millis()
    );
    assert!(bytes < size, "fetched {bytes} of {size} bytes");

    // Listed and read under /content.
    let vfs = vfs(db, true);
    assert_eq!(
        names(&vfs, "/content/tv/job").await,
        ["job.mkv", "job.en.srt"]
    );
    let node = vfs.lookup(SRT).await.unwrap().unwrap();
    assert_eq!(node.name(), "job.en.srt");
    assert_eq!(node.size(), srt.len() as u64);
    assert_eq!(read(&vfs, &node).await, srt.as_bytes());

    // Linked under /completed-symlinks to its /.ids entry, which reads the SRT.
    let target = format!("{MOUNT}/{}.en.srt", on.video.id.ids_path());
    assert_eq!(
        names(&vfs, "/completed-symlinks/tv/job").await,
        ["job.mkv", "job.en.srt"]
    );
    let link = vfs
        .lookup("/completed-symlinks/tv/job/job.en.srt")
        .await
        .unwrap()
        .unwrap();
    let Node::Link { target: found, .. } = &link else {
        panic!("{link:?} is not a link")
    };
    assert_eq!(found, &target);
    let by_id = vfs
        .lookup(target.strip_prefix(MOUNT).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(by_id.name(), format!("{}.en.srt", on.video.id));
    assert_eq!(by_id.size(), srt.len() as u64);
    assert_eq!(read(&vfs, &by_id).await, srt.as_bytes());

    // Listed in its /.ids shard right after the video.
    let shard = on.video.id.ids_path();
    let shard = shard.rsplit_once('/').unwrap().0;
    let listed = names(&vfs, shard).await;
    let at = listed
        .iter()
        .position(|n| *n == on.video.id.to_string())
        .unwrap();
    assert_eq!(listed[at + 1], format!("{}.en.srt", on.video.id));
    // Only its own shard and its id as written find it.
    let id = on.video.id.to_string();
    let (parent, last) = shard.rsplit_once('/').unwrap();
    let other = if last == "0" { "1" } else { "0" };
    let wrong = format!("{parent}/{other}/{id}.en.srt");
    assert!(vfs.lookup(&wrong).await.unwrap().is_none(), "{wrong}");
    let upper = id.to_uppercase();
    assert_ne!(upper, id);
    let upper = format!("{shard}/{upper}.en.srt");
    assert!(vfs.lookup(&upper).await.unwrap().is_none(), "{upper}");

    // A tree without subtitles shows none of it.
    let plain = self::vfs(db, false);
    assert_eq!(names(&plain, "/content/tv/job").await, ["job.mkv"]);
    assert_eq!(
        names(&plain, "/completed-symlinks/tv/job").await,
        ["job.mkv"]
    );
    assert!(plain.lookup(SRT).await.unwrap().is_none());
    assert!(
        plain
            .lookup(target.strip_prefix(MOUNT).unwrap())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !names(&plain, shard)
            .await
            .iter()
            .any(|n| n.ends_with(SRT_SUFFIX))
    );
}

/// Imports `spec`'s file with SRTs on: it completes, nothing is stored or listed, and no
/// block of any subtitle track is fetched.
async fn gets_none(spec: &MkvSpec) {
    let posted = posted(spec, ARTICLE);
    let baseline = import(&posted, false).await;
    let on = import(&posted, true).await;
    assert_eq!(on.db.subtitle(on.video.id).await.unwrap(), None);
    let vfs = vfs(&on.db, true);
    assert_eq!(names(&vfs, "/content/tv/job").await, ["job.mkv"]);
    assert!(vfs.lookup(SRT).await.unwrap().is_none());
    let mut allowed: BTreeSet<String> = baseline.served.iter().cloned().collect();
    allowed.extend(articles_over(&posted, &posted.file.index_reads()));
    for id in &on.served {
        assert!(allowed.contains(id), "{id} was fetched for no SRT");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_without_english_text_imports_without_an_srt() {
    gets_none(&MkvSpec::text_subtitles(vec![
        SubtitleSpec::new(Some("ger"), Some("de"), false),
        SubtitleSpec::new(Some("eng"), Some("en"), false).codec("S_HDMV/PGS"),
    ]))
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cues_that_miss_blocks_import_without_an_srt() {
    gets_none(&MkvSpec {
        uncued_subtitle_clusters: vec![0],
        ..english_and_others()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn flag_off_fetches_and_stores_what_it_did_before() {
    let posted = posted(&english_and_others(), ARTICLE);
    let first = import(&posted, false).await;
    let second = import(&posted, false).await;
    let sorted = |served: &[String]| {
        let mut served = served.to_vec();
        served.sort();
        served
    };
    assert_eq!(sorted(&first.served), sorted(&second.served));
    assert_eq!(first.db.subtitle(first.video.id).await.unwrap(), None);
    let vfs = vfs(&first.db, true);
    assert_eq!(names(&vfs, "/content/tv/job").await, ["job.mkv"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_srt_goes_with_its_item_and_stays_through_the_nzb_cleanup() {
    let posted = posted(&english_and_others(), ARTICLE);
    let on = import(&posted, true).await;
    let db = &on.db;
    let subtitle = db.subtitle(on.video.id).await.unwrap().unwrap();

    db.set_nzb_retention_days(0);
    db.delete_expired_nzbs().await.unwrap();
    assert!(db.blob(subtitle.blob).await.unwrap().is_some());
    assert_eq!(db.subtitle(on.video.id).await.unwrap(), Some(subtitle));

    db.delete_item(on.video.id).await.unwrap();
    assert!(db.item(on.video.id).await.unwrap().is_none());
    assert!(db.blob(subtitle.blob).await.unwrap().is_none());
    assert!(vfs(db, true).lookup(SRT).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_two_hour_track_is_read_whole() {
    // 3,600 clusters of 2 s: two hours, about one subtitle every 4 s.
    let spec = MkvSpec {
        clusters: 3600,
        ..MkvSpec::text_subtitles(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)])
    };
    let posted = posted(&spec, 1024);
    let on = import(&posted, true).await;
    let subtitle = on.db.subtitle(on.video.id).await.unwrap().unwrap();
    let srt = String::from_utf8(stored(&on.db, subtitle).await).unwrap();
    let blocks = posted.file.blocks.iter().filter(|b| b.track == 3).count();
    assert_eq!(srt, posted.file.srt(3));
    assert_eq!(srt.matches(" --> ").count(), blocks);
    let size = posted.file.data.len() as u64;
    let bytes = fetched(&posted, &on.served);
    println!(
        "two hours: {blocks} subtitle blocks, import with SRT {} ms, fetched {bytes} of {size} bytes",
        on.elapsed.as_millis()
    );
    assert!(bytes < size, "fetched {bytes} of {size} bytes");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_block_the_provider_lacks_leaves_the_file_without_an_srt() {
    let posted = posted(&english_and_others(), ARTICLE);
    let baseline = import(&posted, false).await;
    // An article holding a block of the English track that the import's own checks and
    // reads leave alone, so only the subtitle step asks for it.
    let checked = media::sample(posted.articles.len(), media::SAMPLE_PERCENT);
    let article = posted.article as u64;
    let lacking = posted
        .file
        .blocks
        .iter()
        .filter(|b| b.track == 4)
        .map(|b| usize::try_from(b.at / article).unwrap())
        .find(|&i| {
            !checked.contains(&i) && !baseline.served.contains(&format!("{PREFIX}-{i}@loopback"))
        })
        .unwrap();
    let articles: Vec<Article> = posted
        .articles
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != lacking)
        .map(|(_, a)| a.clone())
        .collect();

    // Without SRTs the same posting imports as before: nothing reads that article.
    let off = import_from(&posted, articles.clone(), false).await;
    assert_eq!(off.bodies, off.served.len());

    let on = import_from(&posted, articles, true).await;
    assert!(
        on.bodies > on.served.len(),
        "the subtitle step asked for the article"
    );
    assert_eq!(on.db.subtitle(on.video.id).await.unwrap(), None);
    let vfs = vfs(&on.db, true);
    assert_eq!(names(&vfs, "/content/tv/job").await, ["job.mkv"]);
    assert_eq!(names(&vfs, "/completed-symlinks/tv/job").await, ["job.mkv"]);
    assert!(vfs.lookup(SRT).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_release_with_its_own_srt_of_that_name_keeps_it() {
    let mut posted = posted(&english_and_others(), ARTICLE);
    let own = b"1\n00:00:01,000 --> 00:00:02,000\nThe release's own text\n\n".repeat(20);
    let srt = post("o", "Clip.en.srt", &own, ARTICLE);
    posted.xml = nzb(&[
        (
            "Clip.mkv",
            &posted.articles,
            posted.file.data.len(),
            ARTICLE,
        ),
        ("Clip.en.srt", &srt, own.len(), ARTICLE),
    ]);
    posted.articles.extend(srt);
    let on = import(&posted, true).await;

    assert_eq!(on.db.subtitle(on.video.id).await.unwrap(), None);
    let vfs = vfs(&on.db, true);
    assert_eq!(
        names(&vfs, "/content/tv/job").await,
        ["job.en.srt", "job.mkv"]
    );
    let node = vfs.lookup(SRT).await.unwrap().unwrap();
    assert!(matches!(node, Node::Item(_)), "{node:?}");
    // The real file's bytes come from the provider.
    let served = Vfs::new(
        on.db.clone(),
        Arc::new(client(&on.server)),
        Budget::new(1 << 20),
        1 << 20,
        MOUNT,
    )
    .with_subtitles();
    assert_eq!(read(&served, &node).await, own);
    assert_eq!(
        names(&vfs, "/completed-symlinks/tv/job").await,
        ["job.en.srt", "job.mkv"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_video_shows_no_srt() {
    let posted = posted(&english_and_others(), ARTICLE);
    let on = import(&posted, true).await;
    let db = &on.db;
    assert!(db.subtitle(on.video.id).await.unwrap().is_some());
    let vfs = vfs(db, true);
    let by_id = format!("/{}.en.srt", on.video.id.ids_path());
    assert!(vfs.lookup(&by_id).await.unwrap().is_some());

    let status = HealthStatus {
        state: HealthState::Hidden,
        ..HealthStatus::default()
    };
    db.set_health(on.video.id, &status, Recheck::None)
        .await
        .unwrap();
    assert_eq!(names(&vfs, "/content/tv/job").await, [""; 0]);
    assert_eq!(names(&vfs, "/completed-symlinks/tv/job").await, [""; 0]);
    assert!(vfs.lookup(SRT).await.unwrap().is_none());
    assert!(
        vfs.lookup("/completed-symlinks/tv/job/job.en.srt")
            .await
            .unwrap()
            .is_none()
    );
    assert!(vfs.lookup(&by_id).await.unwrap().is_none());
    let shard = by_id.rsplit_once('/').unwrap().0;
    let listed = names(&vfs, shard).await;
    assert!(
        !listed
            .iter()
            .any(|n| n.starts_with(&on.video.id.to_string())),
        "{listed:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_srt_link_goes_with_the_jobs_history() {
    let posted = posted(&english_and_others(), ARTICLE);
    let on = import(&posted, true).await;
    let vfs = vfs(&on.db, true);
    let link = "/completed-symlinks/tv/job/job.en.srt";
    assert!(vfs.lookup(link).await.unwrap().is_some());

    assert_eq!(on.db.delete_history(&[on.job]).await.unwrap(), 1);
    assert!(vfs.lookup(link).await.unwrap().is_none());
    if let Some(dir) = vfs.lookup("/completed-symlinks/tv/job").await.unwrap() {
        let listed: Vec<String> = vfs
            .list(&dir)
            .await
            .unwrap()
            .iter()
            .map(Node::name)
            .collect();
        assert!(!listed.iter().any(|n| n == "job.en.srt"), "{listed:?}");
    }
    let listed = names(&vfs, "/completed-symlinks/tv").await;
    assert!(!listed.iter().any(|n| n == "job"), "{listed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn of_two_english_tracks_the_unforced_one_is_stored() {
    let spec = MkvSpec::text_subtitles(vec![
        SubtitleSpec::new(Some("eng"), Some("en"), true),
        SubtitleSpec::new(Some("eng"), Some("en"), false),
    ]);
    let posted = posted(&spec, ARTICLE);
    let on = import(&posted, true).await;
    let subtitle = on.db.subtitle(on.video.id).await.unwrap().unwrap();
    let srt = String::from_utf8(stored(&on.db, subtitle).await).unwrap();
    assert_eq!(srt, posted.file.srt(4));
    assert_ne!(srt, posted.file.srt(3));
}

#[tokio::test(flavor = "multi_thread")]
async fn no_article_past_a_blocks_end_is_fetched() {
    let article = 256;
    let posted = posted(
        &MkvSpec::text_subtitles(vec![SubtitleSpec::new(Some("eng"), Some("en"), false)]),
        article,
    );
    let file = &posted.file;
    let mut allowed = file.index_reads();
    allowed.extend(block_ranges(file, 3));
    let wanted = articles_over(&posted, &allowed);
    // A short English block ends near an article's end, and the next article holds other
    // data only: no English block, nor the head, Tags or Cues.
    let edge = file
        .blocks
        .iter()
        .filter(|b| b.track == 3)
        .map(|b| b.at + b.len)
        .find(|&end| {
            let next = end.div_ceil(article as u64);
            article as u64 - end % article as u64 <= 64
                && !wanted.contains(&format!("{PREFIX}-{next}@loopback"))
        });
    assert!(
        edge.is_some(),
        "the file has a block ending before an article of other data"
    );

    let baseline = import(&posted, false).await;
    let on = import(&posted, true).await;
    let mut expected: BTreeSet<String> = baseline.served.iter().cloned().collect();
    expected.extend(wanted);
    for id in &on.served {
        assert!(
            expected.contains(id),
            "{id} holds no English block, head, Tags or Cues"
        );
    }
    let subtitle = on.db.subtitle(on.video.id).await.unwrap().unwrap();
    let srt = String::from_utf8(stored(&on.db, subtitle).await).unwrap();
    assert_eq!(srt, file.srt(3));
}

/// What reading the blocks of `track` may touch: each block from the earliest place its
/// cue allows (behind the shortest Cluster header, a 4-byte ID and a 1-byte size) to the
/// block's true end, and nothing past it.
fn block_ranges(file: &GeneratedMkv, track: u64) -> Vec<Range<u64>> {
    file.blocks
        .iter()
        .filter(|b| b.track == track)
        .map(|b| b.cluster_at + 5 + b.relative..b.at + b.len)
        .collect()
}
