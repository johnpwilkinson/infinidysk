//! The track-filter step of an import, end to end through the queue: what it stores for
//! each file and what it logs.
//!
//! Its own test binary: tracing caches which callsites are on per process, and the import
//! logs from tasks on other threads, so the subscriber is the process-wide default. Tests
//! run at once, so each one reads only the lines that name its own files.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use infinidysk_core::blob::{self, Blob, Kind};
use infinidysk_core::mkv::{Mkv, Reader, Step};
use infinidysk_core::track_filter::{Mode, NoPatch, Outcome, work_out};
use infinidysk_core::{ItemId, media};
use infinidysk_db::{Db, Item, JobStatus};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_queue::{Queue, Submission};
use infinidysk_testkit::{Article, LoopbackServer, MkvSpec, post};

/// Small articles, so the head, the Cues and the Tags of a generated file lie in different
/// articles.
const ARTICLE: usize = 4000;

/// Collects formatted log output.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    /// Every line logged so far that names `file`.
    fn naming(&self, file: &str) -> Vec<String> {
        let field = format!("file={file}");
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|line| line.split_whitespace().any(|word| word == field))
            .map(str::to_owned)
            .collect()
    }
}

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The process-wide log, at DEBUG, installed by the first test that asks.
fn logs() -> &'static Captured {
    static LOGS: OnceLock<Captured> = OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = Captured::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::set_global_default(subscriber).unwrap();
        logs
    })
}

/// The track-filter lines that name `file`.
fn filter_lines(file: &str) -> Vec<String> {
    logs()
        .naming(file)
        .into_iter()
        .filter(|line| line.contains("track filter"))
        .collect()
}

/// What the Matroska reader makes of `data` read whole.
fn read_whole(data: &[u8]) -> Result<Mkv, infinidysk_core::mkv::Error> {
    match Reader::new(data.len() as u64).next(0, data) {
        Ok(Step::Done(mkv)) => Ok(mkv),
        Ok(Step::Need(range)) => panic!("the whole file is in the buffer, yet {range:?}"),
        Err(error) => Err(error),
    }
}

/// `len` bytes of `fill` behind a Matroska signature, as the other import tests post.
fn fake_mkv(len: usize, fill: u8) -> Vec<u8> {
    let mut data = vec![fill; len];
    data[..4].copy_from_slice(&[0x1A, 0x45, 0xDF, 0xA3]);
    data
}

/// `len` bytes of `fill` behind an MP4 `ftyp` box header.
fn fake_mp4(len: usize, fill: u8) -> Vec<u8> {
    let mut data = vec![fill; len];
    data[..8].copy_from_slice(&[0, 0, 0, 0x20, b'f', b't', b'y', b'p']);
    data
}

/// One posted file: its subject, data and articles.
struct Posted {
    subject: &'static str,
    data: Vec<u8>,
    articles: Vec<Article>,
}

fn posted(prefix: &str, subject: &'static str, data: Vec<u8>) -> Posted {
    let articles = post(prefix, subject, &data, ARTICLE);
    Posted {
        subject,
        data,
        articles,
    }
}

/// An NZB listing `files`, `bytes` padded like yEnc overhead.
fn nzb(files: &[&Posted]) -> Vec<u8> {
    let mut xml = String::from("<?xml version=\"1.0\"?>\n<nzb>\n");
    for file in files {
        write!(
            xml,
            "<file poster=\"p\" date=\"0\" subject=\"{}\"><groups><group>a.b</group></groups><segments>",
            file.subject
        )
        .unwrap();
        for (i, a) in file.articles.iter().enumerate() {
            let payload = ARTICLE.min(file.data.len() - i * ARTICLE);
            let bytes = payload + payload / 50 + 1;
            write!(
                xml,
                "<segment bytes=\"{bytes}\" number=\"{}\">{}</segment>",
                i + 1,
                a.message_id
            )
            .unwrap();
        }
        xml.push_str("</segments></file>\n");
    }
    xml.push_str("</nzb>\n");
    xml.into_bytes()
}

fn temp_db() -> PathBuf {
    std::env::temp_dir().join(format!("infinidysk-queue-{}.sqlite", ItemId::new()))
}

/// A queue on `server` with its SQLite database at `path`.
async fn queue_at(server: &LoopbackServer, path: &Path) -> Queue {
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 5,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Client::new([Provider {
        pool: Pool::new(endpoint, config, Downloads::new(32)).unwrap(),
        key: "p0".to_owned(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]);
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    Queue::new(db, Arc::new(client))
}

/// Imports `xml` as job `job` (its files take the job's name) with the track filter on or
/// off.
async fn import(server: &LoopbackServer, path: &Path, job: &str, xml: &[u8], on: bool) -> Queue {
    let queue = queue_at(server, path).await;
    if on {
        queue.enable_track_filter();
    }
    let file_name = format!("{job}.nzb");
    let submission = Submission {
        file_name: &file_name,
        category: "tv",
        priority: 0,
        post_processing: 0,
    };
    let id = queue.enqueue(&submission, xml).await.unwrap();
    assert!(queue.process_next().await);
    let history = queue.db().history_entry(id).await.unwrap().unwrap();
    assert_eq!(
        history.status,
        JobStatus::Completed,
        "{:?}",
        history.fail_message
    );
    queue
}

/// The job folder's files, by name.
async fn files(db: &Db, job: &str) -> Vec<Item> {
    let dir = db
        .item_by_path(&format!("/content/tv/{job}"))
        .await
        .unwrap()
        .unwrap();
    db.children(dir.id).await.unwrap()
}

/// The job's one file with extension `ext`.
async fn file(db: &Db, job: &str, ext: &str) -> Item {
    let mut found: Vec<Item> = files(db, job)
        .await
        .into_iter()
        .filter(|item| item.name.ends_with(ext))
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    found.remove(0)
}

/// The outcome stored for `item`, decoded.
async fn stored(db: &Db, item: &Item) -> Option<Outcome> {
    let raw = db.track_filter(item.id).await.unwrap()?;
    Some(blob::decode_track_filter(&raw).unwrap())
}

/// How many stored blobs are track-filter outcomes.
async fn outcome_blobs(db: &Db) -> usize {
    let mut count = 0;
    for id in db.blob_ids().await.unwrap() {
        let raw = db.blob(id).await.unwrap().unwrap();
        if Blob::parse(&raw).is_ok_and(|b| b.kind == Kind::TrackFilter) {
            count += 1;
        }
    }
    count
}

fn remove_set(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn many_subtitles_get_a_patch_that_survives_a_restart_and_goes_with_its_file() {
    logs();
    let mkv = MkvSpec::many_subtitles(34, 1025).generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let srt = posted("s", "Clip.srt", vec![b'x'; 3000]);
    let server = LoopbackServer::start([clip.articles.clone(), srt.articles.clone()].concat())
        .await
        .unwrap();
    let path = temp_db();
    let job = "tf-patch";
    let queue = import(&server, &path, job, &nzb(&[&clip, &srt]), true).await;
    let db = queue.db().clone();

    let expected = Outcome::from(work_out(read_whole(&mkv.data), Mode::Hide));
    assert!(matches!(&expected, Outcome::Patch(p) if p.hidden.len() == 32));
    let video = file(&db, job, ".mkv").await;
    assert_eq!(stored(&db, &video).await.as_ref(), Some(&expected));
    let sidecar = file(&db, job, ".srt").await;
    assert_eq!(
        stored(&db, &sidecar).await,
        None,
        "only video is worked out"
    );

    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(" DEBUG "), "{lines:#?}");
    assert!(lines[0].contains("hidden=32"), "{lines:#?}");
    assert!(lines[0].contains("blocks="), "{lines:#?}");
    assert_eq!(filter_lines(&sidecar.name), Vec::<String>::new());

    // Restart: the outcome reads back from the file.
    db.close().await;
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    assert_eq!(stored(&db, &video).await.as_ref(), Some(&expected));

    // A sibling's deletion and the NZB cleanup leave it.
    db.set_nzb_retention_days(0);
    db.delete_item(sidecar.id).await.unwrap();
    db.delete_expired_nzbs().await.unwrap();
    assert_eq!(stored(&db, &video).await.as_ref(), Some(&expected));
    assert_eq!(outcome_blobs(&db).await, 1);

    // Deleting the file deletes its outcome.
    db.delete_item(video.id).await.unwrap();
    assert_eq!(outcome_blobs(&db).await, 0);
    db.close().await;
    remove_set(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn many_subtitles_without_a_patch_warn_once_with_the_reason() {
    logs();
    let spec = MkvSpec {
        cue_subtitles: false,
        ..MkvSpec::many_subtitles(10, 1025)
    };
    let mkv = spec.generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    let path = temp_db();
    let job = "tf-uncued";
    let queue = import(&server, &path, job, &nzb(&[&clip]), true).await;
    let db = queue.db();

    let no = work_out(read_whole(&mkv.data), Mode::Hide).unwrap_err();
    assert!(matches!(no, NoPatch::CueCountDiffers { .. }), "{no}");
    let video = file(db, job, ".mkv").await;
    assert_eq!(
        stored(db, &video).await,
        Some(Outcome::NoPatch {
            reason: no.to_string()
        })
    );
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(" WARN "), "{lines:#?}");
    assert!(lines[0].contains(&no.to_string()), "{lines:#?}");
    remove_set(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn few_subtitles_get_no_patch_and_log_only_at_debug() {
    logs();
    let mkv = MkvSpec::many_subtitles(8, 1025).generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    let path = temp_db();
    let job = "tf-few";
    let queue = import(&server, &path, job, &nzb(&[&clip]), true).await;
    let db = queue.db();

    let video = file(db, job, ".mkv").await;
    assert_eq!(
        stored(db, &video).await,
        Some(Outcome::NoPatch {
            reason: NoPatch::FewSubtitles { subtitles: 8 }.to_string()
        })
    );
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(" DEBUG "), "{lines:#?}");
    assert!(lines[0].contains("reason="), "{lines:#?}");
    remove_set(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_video_that_is_not_matroska_is_decided_from_bytes_already_held() {
    logs();
    let clip = posted("c", "Clip.mp4", fake_mp4(5 * ARTICLE, 7));
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    let xml = nzb(&[&clip]);

    let path = temp_db();
    let before = server.body_commands();
    let queue = import(&server, &path, "tf-mp4-off", &xml, false).await;
    let off = server.body_commands() - before;
    let video = file(queue.db(), "tf-mp4-off", ".mp4").await;
    assert_eq!(stored(queue.db(), &video).await, None);
    remove_set(&path);

    let path = temp_db();
    let before = server.body_commands();
    let queue = import(&server, &path, "tf-mp4", &xml, true).await;
    assert_eq!(
        server.body_commands() - before,
        off,
        "no request beyond the import's own"
    );
    let db = queue.db();
    let video = file(db, "tf-mp4", ".mp4").await;
    assert_eq!(
        stored(db, &video).await,
        Some(Outcome::NoPatch {
            reason: "not a Matroska file: no EBML header".into()
        })
    );
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(" DEBUG "), "{lines:#?}");
    remove_set(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_matroska_file_stores_the_reader_s_reason() {
    logs();
    let data = fake_mkv(5 * ARTICLE, 1);
    let clip = posted("c", "Clip.mkv", data.clone());
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    let path = temp_db();
    let job = "tf-unreadable";
    let queue = import(&server, &path, job, &nzb(&[&clip]), true).await;
    let db = queue.db();

    let no = work_out(read_whole(&data), Mode::Hide).unwrap_err();
    assert!(
        matches!(no, NoPatch::Unreadable(_) | NoPatch::NotMatroska(_)),
        "{no}"
    );
    let video = file(db, job, ".mkv").await;
    assert_eq!(
        stored(db, &video).await,
        Some(Outcome::NoPatch {
            reason: no.to_string()
        })
    );
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(" DEBUG "), "{lines:#?}");
    remove_set(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cues_article_missing_everywhere_stores_the_reason_and_the_import_completes() {
    logs();
    let mkv = MkvSpec::many_subtitles(34, 1025).generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    // A Cues article neither the STAT sample nor the import's last-byte read touches.
    let n = clip.articles.len();
    let sampled = media::sample(n, media::SAMPLE_PERCENT);
    let first = usize::try_from(mkv.cues.start).unwrap() / ARTICLE;
    let last = usize::try_from(mkv.cues.end - 1).unwrap() / ARTICLE;
    let gone = (first..=last)
        .find(|i| *i > 0 && *i + 1 < n && !sampled.contains(i))
        .expect("the Cues span an article the import does not read");
    let mut served = clip.articles.clone();
    served.remove(gone);
    let server = LoopbackServer::start(served).await.unwrap();
    let path = temp_db();
    let job = "tf-missing";
    let queue = import(&server, &path, job, &nzb(&[&clip]), true).await;
    let db = queue.db();

    let video = file(db, job, ".mkv").await;
    let Some(Outcome::NoPatch { reason }) = stored(db, &video).await else {
        panic!("a file that could not be read is stored with the reason");
    };
    assert!(
        reason.starts_with("the file could not be read: "),
        "{reason}"
    );
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(" DEBUG "), "{lines:#?}");
    assert!(lines[0].contains("reason="), "{lines:#?}");
    remove_set(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn with_the_flag_off_nothing_is_worked_out_or_logged() {
    logs();
    let mkv = MkvSpec::many_subtitles(34, 1025).generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    let path = temp_db();
    let job = "tf-off";
    let queue = import(&server, &path, job, &nzb(&[&clip]), false).await;
    let db = queue.db();

    let video = file(db, job, ".mkv").await;
    assert_eq!(stored(db, &video).await, None);
    assert_eq!(outcome_blobs(db).await, 0);
    assert_eq!(filter_lines(&video.name), Vec::<String>::new());
    remove_set(&path);
}
