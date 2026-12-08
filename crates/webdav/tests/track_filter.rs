//! `/view` serves a file's stored track-filter patch while the switch is on.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::ops::Range;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use infinidysk_core::mkv::{Reader, Step};
use infinidysk_core::track_filter::{Mode, Outcome, Patch, work_out};
use infinidysk_core::{
    BlobId, FileMeta, ItemId, ItemKind, JobId, NzbFile, Segment, Segments, blob,
};
use infinidysk_db::{Db, HistoryEntry, Item, JobStatus, QueueEntry};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_queue::Queue;
use infinidysk_stream::{Budget, Cache};
use infinidysk_testkit::{LoopbackServer, MkvSpec, post};
use infinidysk_vfs::Vfs;
use infinidysk_webdav::{Access, Auth, WebDav, router};
use tower::ServiceExt;

const ARTICLE: usize = 4000;
const VIEW: &str = "/view/content/tv/job/a.mkv?downloadKey=key";

fn patch_of(data: &[u8], mode: Mode) -> Patch {
    let read = match Reader::new(data.len() as u64).next(0, data) {
        Ok(Step::Done(mkv)) => Ok(mkv),
        Ok(Step::Need(range)) => panic!("the whole file is in the buffer, yet {range:?}"),
        Err(error) => Err(error),
    };
    work_out(read, mode).unwrap()
}

/// `/view` over `data`, stored with `patch` through the queue path, with the switch
/// `on` or off.
async fn setup(data: &[u8], patch: &Patch, on: bool) -> (LoopbackServer, Router) {
    let articles = post("a", "a.mkv", data, ARTICLE);
    let server = LoopbackServer::start(articles.clone()).await.unwrap();
    let endpoint = Endpoint::new(
        "127.0.0.1",
        server.addr().port(),
        TlsMode::Plain,
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let config = PoolConfig {
        max_connections: 4,
        pipeline_depth: 4,
        idle_timeout: Duration::from_secs(5),
        min_connections: 0,
    };
    let client = Arc::new(Client::new([Provider {
        pool: Pool::new(endpoint, config, Downloads::new(32)).unwrap(),
        key: String::new(),
        name: String::new(),
        priority: 0,
        backbone: None,
    }]));

    let path = std::env::temp_dir().join(format!("infinidysk-webdav-tf-{}.sqlite", ItemId::new()));
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
    let job = Item::child(&tv, "job", ItemKind::Directory).unwrap();
    db.insert(std::slice::from_ref(&tv), &[]).await.unwrap();
    let meta = FileMeta::Nzb(NzbFile {
        segments: Segments {
            items: articles
                .iter()
                .enumerate()
                .map(|(i, a)| Segment {
                    id: a.message_id.clone(),
                    size: u32::try_from(ARTICLE.min(data.len() - i * ARTICLE)).unwrap(),
                    fallbacks: Vec::new(),
                })
                .collect(),
            sizes_trusted: true,
            ..Segments::default()
        },
        proof: None,
    });
    let mut file = Item::child(&job, "a.mkv", ItemKind::NzbFile).unwrap();
    let (meta_id, filter_id) = (BlobId::new(), BlobId::new());
    file.size = Some(meta.size());
    file.meta_blob = Some(meta_id);
    let encoded = blob::encode_meta(&meta).unwrap();
    let filter = blob::encode_track_filter(&Outcome::Patch(patch.clone())).unwrap();

    let id = JobId::new();
    let xml = b"<nzb></nzb>".to_vec();
    let queued = QueueEntry {
        id,
        created_at: 1,
        file_name: "job.nzb".into(),
        job_name: "job".into(),
        category: "tv".into(),
        priority: 0,
        post_processing: 3,
        nzb_blob: BlobId::new(),
        nzb_size: xml.len() as u64,
        total_bytes: 0,
        paused: false,
        retry_at: None,
        attempts: 0,
        stuck_count: 0,
        last_error: None,
        content_hash: None,
    };
    db.enqueue(&queued, &blob::encode_nzb(&xml).unwrap())
        .await
        .unwrap();
    let history = HistoryEntry {
        id,
        created_at: 1,
        file_name: "job.nzb".into(),
        job_name: "job".into(),
        category: "tv".into(),
        status: JobStatus::Completed,
        total_bytes: 0,
        download_seconds: 0,
        fail_message: None,
        download_dir: Some(job.id),
        nzb_blob: None,
        storage: None,
    };
    assert!(
        db.finish_job(
            &history,
            &[job, file.clone()],
            &[(meta_id, &encoded), (filter_id, &filter)],
            &[],
            &[(file.id, filter_id)],
            &[],
        )
        .await
        .unwrap()
    );

    let vfs = Vfs::new(
        db.clone(),
        Arc::clone(&client),
        Budget::new(1 << 22),
        1 << 20,
        "/mnt",
    )
    .with_cache(Arc::new(Cache::new(true, 1 << 22)));
    let vfs = Arc::new(if on { vfs.with_track_filter() } else { vfs });
    let dav = WebDav {
        vfs,
        queue: Arc::new(Queue::new(db, client)),
        access: RwLock::new(Access {
            auth: Auth::Basic {
                user: "user".into(),
                password: "pass".into(),
            },
            download_key: Some("key".into()),
            link_key: None,
            strm_key: None,
            previous_strm: Vec::new(),
            legacy_strm: None,
            trusted_proxies: Vec::new(),
        }),
    };
    (server, router(Arc::new(dav)))
}

/// A GET of `/view`, whole or of the inclusive byte `range`: its status and body.
async fn view(app: &Router, range: Option<Range<usize>>) -> (StatusCode, Vec<u8>) {
    let mut request = Request::builder().method("GET").uri(VIEW);
    if let Some(range) = range {
        request = request.header("range", format!("bytes={}-{}", range.start, range.end - 1));
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body.to_vec())
}

#[tokio::test(flavor = "multi_thread")]
async fn view_serves_the_patch_only_with_the_switch() {
    let file = MkvSpec::many_subtitles(34, 1025).generate();
    let source = &file.data;
    let cues = usize::try_from(file.cues.start).unwrap()..usize::try_from(file.cues.end).unwrap();
    for mode in [Mode::Trim, Mode::Hide] {
        let patch = patch_of(source, mode);
        let mut patched = source.clone();
        patch.apply(&mut patched);
        assert!(&patched != source);

        // Starting and ending inside the Cues edit, and in hide mode inside a TrackEntry
        // edit too.
        let mut ranges = vec![
            cues.start + 10..cues.end + 100,
            cues.start - 100..cues.start + 10,
        ];
        if mode == Mode::Hide {
            let edit = patch
                .edits
                .iter()
                .find(|e| e.at < file.cues.start)
                .unwrap()
                .range();
            let (start, end) = (
                usize::try_from(edit.start).unwrap(),
                usize::try_from(edit.end).unwrap(),
            );
            ranges.extend([start + 3..end + 50, start - 50..start + 3]);
        }
        let ranges: Vec<Range<usize>> = ranges
            .into_iter()
            .map(|r| r.start..r.end.min(source.len()))
            .collect();

        let (_server, app) = setup(source, &patch, true).await;
        let (status, body) = view(&app, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body == patched, "{mode:?}: whole");
        for range in &ranges {
            let (status, body) = view(&app, Some(range.clone())).await;
            assert_eq!(status, StatusCode::PARTIAL_CONTENT);
            assert!(body == patched[range.clone()], "{mode:?}: {range:?}");
        }

        let (_server, app) = setup(source, &patch, false).await;
        let (status, body) = view(&app, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body == *source, "{mode:?}: switch off");
        for range in &ranges {
            let (_, body) = view(&app, Some(range.clone())).await;
            assert!(body == source[range.clone()], "{mode:?}: off {range:?}");
        }
    }
}
