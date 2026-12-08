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
use infinidysk_core::track_filter::{
    CuesVariant, Keep, Mode, NoPatch, Outcome, work_out, work_out_cues,
};
use infinidysk_core::{ItemId, media};
use infinidysk_db::{Db, Item, JobStatus};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_queue::{Queue, Submission};
use infinidysk_testkit::mkv::DEFAULT_TIMESTAMP_SCALE;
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

/// Imports `xml` as job `job` (its files take the job's name) with the track filter and
/// its hiding switched on or off.
async fn import(
    server: &LoopbackServer,
    path: &Path,
    job: &str,
    xml: &[u8],
    track_filter: bool,
    hide: bool,
) -> Queue {
    let queue = queue_at(server, path).await;
    if track_filter {
        queue.enable_track_filter();
    }
    if hide {
        queue.enable_track_filter_hiding();
    }
    run(queue, job, xml).await
}

/// Imports `xml` as job `job` with the track filter on, its trim serving `cues`.
async fn import_cues(
    server: &LoopbackServer,
    path: &Path,
    job: &str,
    xml: &[u8],
    cues: CuesVariant,
) -> Queue {
    let queue = queue_at(server, path).await;
    queue.enable_track_filter();
    queue.update_rules(|rules| rules.cues = cues);
    run(queue, job, xml).await
}

/// Imports `xml` as job `job` and checks it completed.
async fn run(queue: Queue, job: &str, xml: &[u8]) -> Queue {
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
async fn the_trim_is_worked_out_by_default_survives_a_restart_and_goes_with_its_file() {
    logs();
    let mkv = MkvSpec::many_subtitles(34, 1025).generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let srt = posted("s", "Clip.srt", vec![b'x'; 3000]);
    let server = LoopbackServer::start([clip.articles.clone(), srt.articles.clone()].concat())
        .await
        .unwrap();
    let path = temp_db();
    let job = "tf-patch";
    let queue = import(&server, &path, job, &nzb(&[&clip, &srt]), true, false).await;
    let db = queue.db().clone();

    let expected = Outcome::from(work_out(read_whole(&mkv.data), Mode::Trim));
    assert!(
        matches!(&expected, Outcome::Patch(p) if p.mode == Mode::Trim && p.hidden.is_empty()),
        "{expected:?}"
    );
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
    assert!(lines[0].contains("mode=Trim"), "{lines:#?}");
    assert!(lines[0].contains("edits=1"), "{lines:#?}");
    assert!(lines[0].contains("hidden=0"), "{lines:#?}");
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
async fn with_hiding_on_many_subtitles_get_the_hiding_patch() {
    logs();
    let mkv = MkvSpec::many_subtitles(34, 1025).generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    let path = temp_db();
    let job = "tf-hide";
    let queue = import(&server, &path, job, &nzb(&[&clip]), true, true).await;
    let db = queue.db();

    let expected = Outcome::from(work_out(read_whole(&mkv.data), Mode::Hide));
    assert!(
        matches!(&expected, Outcome::Patch(p) if p.mode == Mode::Hide && p.hidden.len() == 32),
        "{expected:?}"
    );
    let video = file(db, job, ".mkv").await;
    assert_eq!(stored(db, &video).await, Some(expected));
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(" DEBUG "), "{lines:#?}");
    assert!(lines[0].contains("mode=Hide"), "{lines:#?}");
    assert!(lines[0].contains("hidden=32"), "{lines:#?}");
    assert!(lines[0].contains("blocks="), "{lines:#?}");
    remove_set(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn many_subtitles_without_a_hiding_patch_get_the_trim_and_warn_only_with_hiding_on() {
    logs();
    let spec = MkvSpec {
        statistics: false,
        ..MkvSpec::many_subtitles(10, 1025)
    };
    let mkv = spec.generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    let xml = nzb(&[&clip]);

    let no = work_out(read_whole(&mkv.data), Mode::Hide).unwrap_err();
    assert!(matches!(no, NoPatch::NoFrameCount { .. }), "{no}");
    let trim = Outcome::from(work_out(read_whole(&mkv.data), Mode::Trim));
    assert!(
        matches!(&trim, Outcome::Patch(p) if p.mode == Mode::Trim),
        "{trim:?}"
    );

    let path = temp_db();
    let job = "tf-hide-fallback";
    let queue = import(&server, &path, job, &xml, true, true).await;
    let video = file(queue.db(), job, ".mkv").await;
    assert_eq!(stored(queue.db(), &video).await.as_ref(), Some(&trim));
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 2, "{lines:#?}");
    let warnings: Vec<&String> = lines.iter().filter(|l| l.contains(" WARN ")).collect();
    assert_eq!(warnings.len(), 1, "{lines:#?}");
    assert!(warnings[0].contains(&no.to_string()), "{lines:#?}");
    assert!(
        lines
            .iter()
            .any(|l| l.contains(" DEBUG ") && l.contains("mode=Trim")),
        "{lines:#?}"
    );
    remove_set(&path);

    let path = temp_db();
    let job = "tf-hide-off";
    let queue = import(&server, &path, job, &xml, true, false).await;
    let video = file(queue.db(), job, ".mkv").await;
    assert_eq!(stored(queue.db(), &video).await.as_ref(), Some(&trim));
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(" DEBUG "), "{lines:#?}");
    assert!(lines[0].contains("mode=Trim"), "{lines:#?}");
    remove_set(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn with_hiding_on_few_subtitles_get_the_trim_and_log_only_at_debug() {
    logs();
    let mkv = MkvSpec::many_subtitles(8, 1025).generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    let path = temp_db();
    let job = "tf-few";
    let queue = import(&server, &path, job, &nzb(&[&clip]), true, true).await;
    let db = queue.db();

    assert_eq!(
        work_out(read_whole(&mkv.data), Mode::Hide),
        Err(NoPatch::FewSubtitles { subtitles: 8 })
    );
    let expected = Outcome::from(work_out(read_whole(&mkv.data), Mode::Trim));
    assert!(
        matches!(&expected, Outcome::Patch(p) if p.mode == Mode::Trim),
        "{expected:?}"
    );
    let video = file(db, job, ".mkv").await;
    assert_eq!(stored(db, &video).await, Some(expected));
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(" DEBUG "), "{lines:#?}");
    assert!(lines[0].contains("mode=Trim"), "{lines:#?}");
    remove_set(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_subtitle_cue_points_store_the_reason_and_warn_only_when_hiding_was_wanted() {
    logs();
    let spec = MkvSpec {
        cue_subtitles: false,
        ..MkvSpec::many_subtitles(10, 1025)
    };
    let mkv = spec.generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    let xml = nzb(&[&clip]);

    let no = work_out(read_whole(&mkv.data), Mode::Trim).unwrap_err();
    assert_eq!(no, NoPatch::NoSubtitleCues);
    let expected = Outcome::NoPatch {
        reason: "the Cues hold no cue points of subtitle tracks".into(),
    };

    let path = temp_db();
    let job = "tf-uncued";
    let queue = import(&server, &path, job, &xml, true, false).await;
    let video = file(queue.db(), job, ".mkv").await;
    assert_eq!(stored(queue.db(), &video).await.as_ref(), Some(&expected));
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(" DEBUG "), "{lines:#?}");
    assert!(lines[0].contains(&no.to_string()), "{lines:#?}");
    remove_set(&path);

    // With hiding on, the hiding patch was wanted for more than 8 subtitle tracks: one
    // warning with its reason, and the trim's reason stored and logged at debug.
    let hide = work_out(read_whole(&mkv.data), Mode::Hide).unwrap_err();
    let path = temp_db();
    let job = "tf-uncued-hide";
    let queue = import(&server, &path, job, &xml, true, true).await;
    let video = file(queue.db(), job, ".mkv").await;
    assert_eq!(stored(queue.db(), &video).await.as_ref(), Some(&expected));
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 2, "{lines:#?}");
    let warnings: Vec<&String> = lines.iter().filter(|l| l.contains(" WARN ")).collect();
    assert_eq!(warnings.len(), 1, "{lines:#?}");
    assert!(warnings[0].contains(&hide.to_string()), "{lines:#?}");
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
    let queue = import(&server, &path, "tf-mp4-off", &xml, false, false).await;
    let off = server.body_commands() - before;
    let video = file(queue.db(), "tf-mp4-off", ".mp4").await;
    assert_eq!(stored(queue.db(), &video).await, None);
    remove_set(&path);

    let path = temp_db();
    let before = server.body_commands();
    let queue = import(&server, &path, "tf-mp4", &xml, true, false).await;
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
    let queue = import(&server, &path, job, &nzb(&[&clip]), true, false).await;
    let db = queue.db();

    let no = work_out(read_whole(&data), Mode::Trim).unwrap_err();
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
    let queue = import(&server, &path, job, &nzb(&[&clip]), true, false).await;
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
async fn with_the_flag_off_nothing_is_worked_out_or_logged_whatever_hiding_says() {
    logs();
    let mkv = MkvSpec::many_subtitles(34, 1025).generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    let xml = nzb(&[&clip]);
    for (job, hide) in [("tf-off", false), ("tf-off-hide", true)] {
        let path = temp_db();
        let queue = import(&server, &path, job, &xml, false, hide).await;
        let db = queue.db();

        let video = file(db, job, ".mkv").await;
        assert_eq!(stored(db, &video).await, None, "{job}");
        assert_eq!(outcome_blobs(db).await, 0, "{job}");
        assert_eq!(filter_lines(&video.name), Vec::<String>::new(), "{job}");
        remove_set(&path);
    }
}

/// The track-filter WARN line of a Cues variant that cannot apply.
const VARIANT_WARNING: &str = "track filter: the Cues variant cannot apply; the trim is served";

#[tokio::test(flavor = "multi_thread")]
async fn a_cues_variant_is_stored_as_a_trim_patch_and_logged() {
    logs();
    let mkv = MkvSpec {
        clusters: 20,
        ..MkvSpec::many_subtitles(10, 1025)
    }
    .generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    let every = CuesVariant {
        keep: Keep::Every { every_ms: 10_000 },
        lean: true,
    };
    let path = temp_db();
    let job = "tf-cues-every";
    let queue = import_cues(&server, &path, job, &nzb(&[&clip]), every).await;
    let db = queue.db();

    let read = read_whole(&mkv.data).unwrap();
    let expected = Outcome::from(work_out_cues(
        &read,
        &every,
        mkv.data.len() as u64,
        Some(DEFAULT_TIMESTAMP_SCALE),
    ));
    let trim = Outcome::from(work_out(Ok(read), Mode::Trim));
    assert!(
        matches!(&expected, Outcome::Patch(p) if p.mode == Mode::Trim),
        "{expected:?}"
    );
    assert_ne!(expected, trim);
    let video = file(db, job, ".mkv").await;
    assert_eq!(stored(db, &video).await, Some(expected));
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(" DEBUG "), "{lines:#?}");
    assert!(lines[0].contains("mode=Trim"), "{lines:#?}");
    assert!(lines[0].contains("cues=every(10000ms)+lean"), "{lines:#?}");
    remove_set(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_budget_over_no_time_falls_back_to_the_trim_with_one_warning() {
    logs();
    // One Cluster: the only video cue point left by the trim is at 0.
    let mkv = MkvSpec {
        clusters: 1,
        ..MkvSpec::many_subtitles(10, 1025)
    }
    .generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    let budget = CuesVariant {
        keep: Keep::Budget { max_ms: 15_000 },
        lean: false,
    };
    let read = read_whole(&mkv.data).unwrap();
    let no = work_out_cues(
        &read,
        &budget,
        mkv.data.len() as u64,
        Some(DEFAULT_TIMESTAMP_SCALE),
    )
    .unwrap_err();
    assert_eq!(no, NoPatch::Variant("the Cues span no time"));
    let trim = Outcome::from(work_out(Ok(read), Mode::Trim));
    assert!(matches!(&trim, Outcome::Patch(_)), "{trim:?}");

    let path = temp_db();
    let job = "tf-cues-budget";
    let queue = import_cues(&server, &path, job, &nzb(&[&clip]), budget).await;
    let video = file(queue.db(), job, ".mkv").await;
    assert_eq!(stored(queue.db(), &video).await, Some(trim));
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 2, "{lines:#?}");
    let warnings: Vec<&String> = lines.iter().filter(|l| l.contains(" WARN ")).collect();
    assert_eq!(warnings.len(), 1, "{lines:#?}");
    assert!(warnings[0].contains(VARIANT_WARNING), "{lines:#?}");
    assert!(
        warnings[0].contains("variant=budget(max:15000ms)"),
        "{lines:#?}"
    );
    assert!(warnings[0].contains(&no.to_string()), "{lines:#?}");
    assert!(
        lines
            .iter()
            .any(|l| l.contains(" DEBUG ") && l.contains("cues=trim ")),
        "{lines:#?}"
    );
    remove_set(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_time_variant_on_a_file_whose_info_is_unreadable_falls_back_to_the_trim() {
    logs();
    let mut mkv = MkvSpec {
        clusters: 20,
        ..MkvSpec::many_subtitles(10, 1025)
    }
    .generate();
    // The Info body's first byte is no element ID. The reader never reads that body.
    let info = read_whole(&mkv.data).unwrap().info.unwrap();
    mkv.data[usize::try_from(info.start).unwrap()] = 0x00;
    let read = read_whole(&mkv.data).unwrap();
    let every = CuesVariant {
        keep: Keep::Every { every_ms: 10_000 },
        lean: false,
    };
    let no = work_out_cues(&read, &every, mkv.data.len() as u64, None).unwrap_err();
    let trim = Outcome::from(work_out(Ok(read), Mode::Trim));
    assert!(matches!(&trim, Outcome::Patch(_)), "{trim:?}");

    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    let path = temp_db();
    let job = "tf-cues-no-scale";
    let queue = import_cues(&server, &path, job, &nzb(&[&clip]), every).await;
    let video = file(queue.db(), job, ".mkv").await;
    assert_eq!(stored(queue.db(), &video).await, Some(trim));
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 3, "{lines:#?}");
    let warnings: Vec<&String> = lines.iter().filter(|l| l.contains(" WARN ")).collect();
    assert_eq!(warnings.len(), 1, "{lines:#?}");
    assert!(warnings[0].contains(VARIANT_WARNING), "{lines:#?}");
    assert!(warnings[0].contains(&no.to_string()), "{lines:#?}");
    assert!(
        lines.iter().any(|l| l.contains(" DEBUG ")
            && l.contains("the TimestampScale could not be read")
            && l.contains("reason=")),
        "{lines:#?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains(" DEBUG ") && l.contains("cues=trim ")),
        "{lines:#?}"
    );
    remove_set(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_variant_that_changes_nothing_stores_the_trim_s_outcome_quietly() {
    logs();
    let mkv = MkvSpec {
        cue_subtitles: false,
        ..MkvSpec::many_subtitles(10, 1025)
    }
    .generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    // A keyframe every 2 s: one per second keeps every point.
    let every = CuesVariant {
        keep: Keep::Every { every_ms: 1000 },
        lean: false,
    };
    let read = read_whole(&mkv.data).unwrap();
    assert_eq!(
        work_out_cues(
            &read,
            &every,
            mkv.data.len() as u64,
            Some(DEFAULT_TIMESTAMP_SCALE)
        ),
        Err(NoPatch::CuesUnchanged)
    );
    let expected = Outcome::from(work_out(Ok(read), Mode::Trim));
    assert_eq!(
        expected,
        Outcome::NoPatch {
            reason: NoPatch::NoSubtitleCues.to_string()
        }
    );

    let path = temp_db();
    let job = "tf-cues-unchanged";
    let queue = import_cues(&server, &path, job, &nzb(&[&clip]), every).await;
    let video = file(queue.db(), job, ".mkv").await;
    assert_eq!(stored(queue.db(), &video).await, Some(expected));
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(" DEBUG "), "{lines:#?}");
    remove_set(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_budget_is_worked_out_on_the_file_s_size() {
    logs();
    let mkv = MkvSpec {
        clusters: 20,
        ..MkvSpec::many_subtitles(10, 1025)
    }
    .generate();
    let clip = posted("c", "Clip.mkv", mkv.data.clone());
    let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
    let budget = CuesVariant {
        keep: Keep::Budget { max_ms: 15_000 },
        lean: false,
    };
    let read = read_whole(&mkv.data).unwrap();
    let expected = Outcome::from(work_out_cues(
        &read,
        &budget,
        mkv.data.len() as u64,
        Some(DEFAULT_TIMESTAMP_SCALE),
    ));
    assert!(
        matches!(&expected, Outcome::Patch(p) if p.mode == Mode::Trim),
        "{expected:?}"
    );
    assert_ne!(expected, Outcome::from(work_out(Ok(read), Mode::Trim)));

    let path = temp_db();
    let job = "tf-cues-budget-ok";
    let queue = import_cues(&server, &path, job, &nzb(&[&clip]), budget).await;
    let video = file(queue.db(), job, ".mkv").await;
    assert_eq!(stored(queue.db(), &video).await, Some(expected));
    let lines = filter_lines(&video.name);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains(" DEBUG "), "{lines:#?}");
    assert!(lines[0].contains("cues=budget(max:15000ms)"), "{lines:#?}");
    remove_set(&path);
}

#[tokio::test(flavor = "multi_thread")]
async fn with_hiding_on_the_cues_variant_is_never_used() {
    logs();
    let every = CuesVariant {
        keep: Keep::Every { every_ms: 4000 },
        lean: true,
    };
    for (subtitles, mode, job) in [
        (34, Mode::Hide, "tf-cues-hide"),
        (8, Mode::Trim, "tf-cues-hide-few"),
    ] {
        let mkv = MkvSpec::many_subtitles(subtitles, 1025).generate();
        let clip = posted("c", "Clip.mkv", mkv.data.clone());
        let server = LoopbackServer::start(clip.articles.clone()).await.unwrap();
        let read = read_whole(&mkv.data).unwrap();
        let expected = Outcome::from(work_out(Ok(read.clone()), mode));
        assert!(
            matches!(&expected, Outcome::Patch(p) if p.mode == mode),
            "{expected:?}"
        );
        // The variant would have served other Cues.
        let variant = work_out_cues(
            &read,
            &every,
            mkv.data.len() as u64,
            Some(DEFAULT_TIMESTAMP_SCALE),
        );
        assert_ne!(Outcome::from(variant), expected);

        let path = temp_db();
        let queue = queue_at(&server, &path).await;
        queue.enable_track_filter();
        queue.enable_track_filter_hiding();
        queue.update_rules(|rules| rules.cues = every);
        let queue = run(queue, job, &nzb(&[&clip])).await;
        let video = file(queue.db(), job, ".mkv").await;
        assert_eq!(stored(queue.db(), &video).await, Some(expected), "{job}");
        let lines = filter_lines(&video.name);
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(lines[0].contains(" DEBUG "), "{lines:#?}");
        assert!(lines[0].contains(&format!("mode={mode:?}")), "{lines:#?}");
        if mode == Mode::Trim {
            assert!(lines[0].contains("cues=trim "), "{lines:#?}");
        }
        remove_set(&path);
    }
}
