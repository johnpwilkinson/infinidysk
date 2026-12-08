//! Stored track-filter patches served at read time, over a loopback NNTP server.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::collections::BTreeSet;
use std::io::SeekFrom;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use infinidysk_core::mkv::{Mkv, Reader as MkvReader, Step, TrackKind};
use infinidysk_core::track_filter::{HiddenBlock, Mode, Outcome, Patch, work_out};
use infinidysk_core::{
    BlobId, FileMeta, ItemId, ItemKind, JobId, NzbFile, Segment, Segments, blob,
};
use infinidysk_db::{Db, HistoryEntry, Item, JobStatus, QueueEntry};
use infinidysk_nntp::{Client, Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
use infinidysk_stream::{Budget, Cache};
use infinidysk_testkit::mkv::{CLUSTER_HEADER, TRACK_VIDEO};
use infinidysk_testkit::{Article, Corpus, GeneratedMkv, LoopbackServer, MkvSpec, post};
use infinidysk_vfs::{Delivery, Node, Origin, Reader, Vfs};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// Small articles, so the head, the Clusters and the Cues lie in different articles.
const ARTICLE: usize = 4000;
const VOID: u8 = 0xEC;
const CLUSTER: u32 = 0x1F43_B675;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const MODES: [Mode; 2] = [Mode::Trim, Mode::Hide];

/// What the Matroska reader makes of `data` read whole.
fn read_whole(data: &[u8]) -> Result<Mkv, infinidysk_core::mkv::Error> {
    match MkvReader::new(data.len() as u64).next(0, data) {
        Ok(Step::Done(mkv)) => Ok(mkv),
        Ok(Step::Need(range)) => panic!("the whole file is in the buffer, yet {range:?}"),
        Err(error) => Err(error),
    }
}

fn generated() -> GeneratedMkv {
    MkvSpec::many_subtitles(34, 1025).generate()
}

fn patch_of(data: &[u8], mode: Mode) -> Patch {
    work_out(read_whole(data), mode).unwrap()
}

fn applied(data: &[u8], patch: &Patch) -> Vec<u8> {
    let mut out = data.to_vec();
    patch.apply(&mut out);
    out
}

fn stored(patch: &Patch) -> Vec<u8> {
    blob::encode_track_filter(&Outcome::Patch(patch.clone())).unwrap()
}

/// `SplitMix64`, for ranges that are the same on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).unwrap()
    }
}

/// One file to store: its name, bytes and track-filter blob.
struct Spec<'a> {
    name: &'a str,
    data: &'a [u8],
    filter: Option<Vec<u8>>,
}

/// Files stored in one job, posted to one loopback server.
struct Library {
    server: LoopbackServer,
    client: Arc<Client>,
    db: Db,
    path: PathBuf,
    files: Vec<Item>,
    /// Every posted article of each file, the missing ones included.
    articles: Vec<Vec<Article>>,
}

fn segments(articles: &[Article], len: usize, trusted: bool) -> Segments {
    Segments {
        items: articles
            .iter()
            .enumerate()
            .map(|(i, a)| Segment {
                id: a.message_id.clone(),
                size: u32::try_from(ARTICLE.min(len - i * ARTICLE)).unwrap(),
                fallbacks: Vec::new(),
            })
            .collect(),
        sizes_trusted: trusted,
        ..Segments::default()
    }
}

/// Stores `specs` as one finished job, through the queue path that links track-filter
/// blobs, and serves their articles except the ones `missing(file, index)` names.
async fn library(specs: &[Spec<'_>], missing: impl Fn(usize, usize) -> bool) -> Library {
    library_sized(specs, missing, true).await
}

/// [`library`], with segment sizes marked `trusted` or not.
async fn library_sized(
    specs: &[Spec<'_>],
    missing: impl Fn(usize, usize) -> bool,
    trusted: bool,
) -> Library {
    let articles: Vec<Vec<Article>> = specs
        .iter()
        .enumerate()
        .map(|(i, spec)| post(&format!("f{i}"), spec.name, spec.data, ARTICLE))
        .collect();
    let served = articles.iter().enumerate().flat_map(|(file, list)| {
        list.iter()
            .enumerate()
            .filter(|&(index, _)| !missing(file, index))
            .map(|(_, a)| a.clone())
            .collect::<Vec<_>>()
    });
    let server = LoopbackServer::start(served.collect::<Vec<_>>())
        .await
        .unwrap();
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

    let path = std::env::temp_dir().join(format!("infinidysk-vfs-tf-{}.sqlite", ItemId::new()));
    let db = Db::connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    let content = db.item(ItemId::CONTENT).await.unwrap().unwrap();
    let tv = Item::child(&content, "tv", ItemKind::Directory).unwrap();
    let job = Item::child(&tv, "job", ItemKind::Directory).unwrap();
    db.insert(std::slice::from_ref(&tv), &[]).await.unwrap();

    let (mut items, mut blobs, mut filters) = (vec![job.clone()], Vec::new(), Vec::new());
    for (spec, list) in specs.iter().zip(&articles) {
        let meta = FileMeta::Nzb(NzbFile {
            segments: segments(list, spec.data.len(), trusted),
            proof: None,
        });
        let mut item = Item::child(&job, spec.name, ItemKind::NzbFile).unwrap();
        let id = BlobId::new();
        item.size = Some(meta.size());
        item.meta_blob = Some(id);
        blobs.push((id, blob::encode_meta(&meta).unwrap()));
        if let Some(filter) = &spec.filter {
            let id = BlobId::new();
            blobs.push((id, filter.clone()));
            filters.push((item.id, id));
        }
        items.push(item);
    }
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
    let blob_refs: Vec<(BlobId, &[u8])> = blobs.iter().map(|(id, b)| (*id, b.as_slice())).collect();
    assert!(
        db.finish_job(&history, &items, &blob_refs, &[], &filters, &[])
            .await
            .unwrap()
    );
    items.remove(0);
    Library {
        server,
        client,
        db,
        path,
        files: items,
        articles,
    }
}

impl Library {
    fn vfs(&self, on: bool, cache: &Arc<Cache>) -> Vfs {
        let vfs = Vfs::new(
            self.db.clone(),
            Arc::clone(&self.client),
            Budget::new(1 << 22),
            1 << 20,
            "/mnt",
        )
        .with_cache(Arc::clone(cache));
        if on { vfs.with_track_filter() } else { vfs }
    }
}

fn cache() -> Arc<Cache> {
    Arc::new(Cache::new(true, 1 << 22))
}

fn origin() -> Origin {
    Origin {
        delivery: Delivery::WebDav,
        client: "test".into(),
        player: None,
    }
}

async fn read_all(vfs: &Vfs, item: &Item) -> Vec<u8> {
    let mut out = Vec::new();
    vfs.open(&Node::Item(item.clone()), origin())
        .await
        .unwrap()
        .unwrap()
        .read_to_end(&mut out)
        .await
        .unwrap();
    out
}

async fn analysis(vfs: &Vfs, item: &Item) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    vfs.open_analysis(item)
        .await
        .unwrap()
        .read_to_end(&mut out)
        .await?;
    Ok(out)
}

/// `range` read on a fresh handle bounded to it, in odd sizes.
async fn read_range(vfs: &Vfs, item: &Item, range: Range<usize>) -> Vec<u8> {
    let mut handle = vfs
        .open(&Node::Item(item.clone()), origin())
        .await
        .unwrap()
        .unwrap();
    handle.set_end(range.end as u64);
    handle
        .seek(SeekFrom::Start(range.start as u64))
        .await
        .unwrap();
    let mut out = vec![0; range.len()];
    let mut got = 0;
    for size in [1, 7, 4095, 16, 4097, 33, 15].into_iter().cycle() {
        if got == out.len() {
            break;
        }
        let n = size.min(out.len() - got);
        handle.read_exact(&mut out[got..got + n]).await.unwrap();
        got += n;
    }
    out
}

/// (ID, start, data start, end) of each child element in `start..end`.
fn children(data: &[u8], start: usize, end: usize) -> Vec<(u32, usize, usize, usize)> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos < end {
        let id_len = data[pos].leading_zeros() as usize + 1;
        let id = data[pos..pos + id_len]
            .iter()
            .fold(0u32, |v, &b| (v << 8) | u32::from(b));
        let (size, size_len) = vint(&data[pos + id_len..]);
        let body = pos + id_len + size_len;
        let element_end = body + usize::try_from(size).unwrap();
        out.push((id, pos, body, element_end));
        pos = element_end;
    }
    out
}

fn vint(b: &[u8]) -> (u64, usize) {
    let len = b[0].leading_zeros() as usize + 1;
    let first = u64::from(b[0]) & (0xFF >> len);
    let value = b[1..len]
        .iter()
        .fold(first, |v, &x| (v << 8) | u64::from(x));
    (value, len)
}

/// The track of every block a walk of the Clusters meets; a voided block is a Void.
fn block_tracks(data: &[u8], clusters: &Range<u64>) -> Vec<u64> {
    let range = |r: &Range<u64>| {
        (
            usize::try_from(r.start).unwrap(),
            usize::try_from(r.end).unwrap(),
        )
    };
    let (start, end) = range(clusters);
    let mut tracks = Vec::new();
    for (id, _, body, end) in children(data, start, end) {
        assert_eq!(id, CLUSTER);
        for (id, _, body, end) in children(data, body, end) {
            match id {
                SIMPLE_BLOCK => tracks.push(vint(&data[body..]).0),
                BLOCK_GROUP => {
                    for (id, _, body, _) in children(data, body, end) {
                        if id == BLOCK {
                            tracks.push(vint(&data[body..]).0);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    tracks
}

/// The ID offset of each listed block, as the source has it.
fn block_ids(file: &GeneratedMkv, patch: &Patch) -> Vec<usize> {
    patch
        .blocks
        .iter()
        .map(|b| usize::try_from(b.cluster_at + CLUSTER_HEADER + b.relative).unwrap())
        .inspect(|&at| {
            assert!(file.blocks.iter().any(|b| b.at == at as u64));
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn whole_and_analysis_reads_serve_the_patch_only_with_the_switch() {
    let file = generated();
    let source = &file.data;
    let original = read_whole(source).unwrap();
    for mode in MODES {
        let patch = patch_of(source, mode);
        let patched = applied(source, &patch);
        assert_ne!(&patched, source);
        let lib = library(
            &[Spec {
                name: "a.mkv",
                data: source,
                filter: Some(stored(&patch)),
            }],
            |_, _| false,
        )
        .await;
        let item = &lib.files[0];
        let on = lib.vfs(true, &cache());

        let read = read_all(&on, item).await;
        assert!(read == patched, "{mode:?}: whole read");
        let reread = read_whole(&read).unwrap();
        match mode {
            Mode::Trim => {
                assert_eq!(reread.tracks, original.tracks);
                for track in original
                    .tracks
                    .iter()
                    .filter(|t| t.kind == TrackKind::Subtitle)
                {
                    assert!(original.cue_count(track.number) > 0);
                    assert_eq!(reread.cue_count(track.number), 0, "track {}", track.number);
                }
            }
            Mode::Hide => {
                let kept: BTreeSet<u64> = original
                    .tracks
                    .iter()
                    .map(|t| t.number)
                    .filter(|n| !patch.hidden.contains(n))
                    .collect();
                let listed: BTreeSet<u64> = reread.tracks.iter().map(|t| t.number).collect();
                assert_eq!(listed, kept);
                let walked = block_tracks(&read, &file.clusters);
                assert!(walked.iter().all(|t| kept.contains(t)));
                assert_eq!(walked.len(), file.blocks.len() - patch.blocks.len());
            }
        }
        let analysed = analysis(&on, item).await.unwrap();
        assert!(analysed == patched, "{mode:?}: analysis read");
        assert!(matches!(
            on.open_analysis(item).await.unwrap(),
            Reader::Patched(_)
        ));

        let off = lib.vfs(false, &cache());
        assert!(
            read_all(&off, item).await == *source,
            "{mode:?}: switch off"
        );
        assert!(analysis(&off, item).await.unwrap() == *source);
        assert!(!matches!(
            off.open_analysis(item).await.unwrap(),
            Reader::Patched(_)
        ));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ranges_read_the_same_bytes_as_the_patched_file() {
    let file = generated();
    let source = &file.data;
    let len = source.len();
    for mode in MODES {
        let patch = patch_of(source, mode);
        let patched = applied(source, &patch);
        let lib = library(
            &[Spec {
                name: "a.mkv",
                data: source,
                filter: Some(stored(&patch)),
            }],
            |_, _| false,
        )
        .await;
        let item = &lib.files[0];
        let vfs = lib.vfs(true, &cache());

        let clip = |start: isize, end: isize| -> Option<Range<usize>> {
            let start = usize::try_from(start.max(0)).ok()?;
            let end = usize::try_from(end).ok()?.min(len);
            (start < end).then_some(start..end)
        };
        let mut ranges = Vec::new();
        let mut rng = Rng(1025);
        for _ in 0..200 {
            let start = rng.below(len);
            let end = (start + 1 + rng.below(9000)).min(len);
            ranges.push(start..end);
        }
        let mut edges: Vec<isize> = Vec::new();
        for edit in &patch.edits {
            let range = edit.range();
            edges.extend([range.start, range.end].map(|e| isize::try_from(e).unwrap()));
        }
        let ids = block_ids(&file, &patch);
        edges.extend(ids.iter().map(|&at| isize::try_from(at).unwrap()));
        for edge in edges {
            for at in [edge - 1, edge, edge + 1] {
                ranges.extend(clip(at, at + 777));
                ranges.extend(clip(at - 777, at));
                ranges.extend(clip(at, at + 1));
            }
        }
        for &at in &ids {
            let at = isize::try_from(at).unwrap();
            for after in 1..=16 {
                ranges.extend(clip(at - 50, at + after));
            }
        }
        for range in ranges {
            let read = read_range(&vfs, item, range.clone()).await;
            assert!(read == patched[range.clone()], "{mode:?}: {range:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listed_block_of_another_track_is_served_as_the_source() {
    let file = generated();
    let source = &file.data;
    let mut patch = patch_of(source, Mode::Hide);
    let patched = applied(source, &patch);
    let video = file
        .blocks
        .iter()
        .find(|b| b.track == TRACK_VIDEO && b.relative > 0)
        .unwrap();
    patch.blocks.push(HiddenBlock {
        track: patch.hidden[0],
        cluster_at: video.cluster_at,
        relative: video.relative,
    });
    assert!(applied(source, &patch) == patched);
    let lib = library(
        &[Spec {
            name: "a.mkv",
            data: source,
            filter: Some(stored(&patch)),
        }],
        |_, _| false,
    )
    .await;
    let vfs = lib.vfs(true, &cache());
    let read = read_all(&vfs, &lib.files[0]).await;
    let at = usize::try_from(video.at).unwrap();
    assert_eq!(read[at], source[at]);
    assert!(read == patched);
}

/// The bytes of `source` at the articles `missing` names, as zeros, and whether each is
/// missing.
fn zero_filled(source: &[u8], missing: &BTreeSet<usize>) -> (Vec<u8>, Vec<bool>) {
    let mut out = source.to_vec();
    let mut gone = vec![false; source.len()];
    for &article in missing {
        let range = article * ARTICLE..((article + 1) * ARTICLE).min(source.len());
        out[range.clone()].fill(0);
        gone[range].fill(true);
    }
    (out, gone)
}

fn articles_of(range: Range<u64>) -> Range<usize> {
    let start = usize::try_from(range.start).unwrap() / ARTICLE;
    let end = usize::try_from(range.end - 1).unwrap() / ARTICLE + 1;
    start..end
}

/// The hide fixture with the articles of two listed blocks' Cluster headers left off:
/// the stored patch, the missing articles, and what playback reads.
fn hide_with_missing_headers(file: &GeneratedMkv) -> (Patch, BTreeSet<usize>, Vec<u8>) {
    let source = &file.data;
    let patch = patch_of(source, Mode::Hide);
    let edited: BTreeSet<usize> = patch
        .edits
        .iter()
        .flat_map(|e| articles_of(e.range().start..e.range().end))
        .collect();
    let clusters: BTreeSet<u64> = patch.blocks.iter().map(|b| b.cluster_at).collect();
    let mut missing = BTreeSet::new();
    let mut picked = 0;
    for cluster in clusters {
        let articles = articles_of(cluster..cluster + CLUSTER_HEADER);
        let near = articles.start.saturating_sub(1)..articles.end + 1;
        if articles.clone().any(|a| edited.contains(&a))
            || near.into_iter().any(|a| missing.contains(&a))
        {
            continue;
        }
        missing.extend(articles);
        picked += 1;
        if picked == 2 {
            break;
        }
    }
    assert_eq!(picked, 2, "two clusters with listed blocks");

    let (mut expected, gone) = zero_filled(source, &missing);
    let mut edits = source.clone();
    patch.apply_edits(0, &mut edits);
    for (i, byte) in expected.iter_mut().enumerate() {
        if !gone[i] {
            *byte = edits[i];
        }
    }
    let present = |range: Range<usize>| -> &[u8] {
        let end = range.end.min(source.len());
        let cut = (range.start..end).find(|&i| gone[i]).unwrap_or(end);
        &source[range.start..cut]
    };
    let (mut voided, mut kept) = (0, 0);
    for block in &patch.blocks {
        let at = usize::try_from(block.cluster_at).unwrap();
        let header = present(at..at + 12);
        let is_block = block.block_at(header).is_some_and(|id| {
            let id = usize::try_from(id).unwrap();
            block
                .is_block(present(id..id + 64))
                .then(|| expected[id] = VOID)
                .is_some()
        });
        if is_block {
            voided += 1;
        } else {
            kept += 1;
        }
    }
    assert!(voided > 0 && kept > 0, "voided {voided}, kept {kept}");
    (patch, missing, expected)
}

/// The trim fixture with one article inside the Clusters and the first of the Cues left
/// off: the stored patch, the missing articles, and what playback reads.
fn trim_with_missing_articles(file: &GeneratedMkv) -> (Patch, BTreeSet<usize>, Vec<u8>) {
    let patch = patch_of(&file.data, Mode::Trim);
    let clusters = articles_of(file.clusters.clone());
    let cues = articles_of(file.cues.clone());
    assert!(clusters.start + 2 < cues.start, "{clusters:?} {cues:?}");
    let missing: BTreeSet<usize> = [clusters.start + 2, cues.start].into();
    let (expected, _) = zero_filled(&applied(&file.data, &patch), &missing);
    (patch, missing, expected)
}

/// A file like [`generated`] with Cues across two articles or more.
fn generated_wide() -> GeneratedMkv {
    (6..40)
        .map(|clusters| {
            MkvSpec {
                clusters,
                ..MkvSpec::many_subtitles(34, 1025)
            }
            .generate()
        })
        .find(|file| articles_of(file.cues.clone()).len() > 1)
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_articles_stay_as_playback_fills_them() {
    let file = generated();
    // Beyond the fixture, whose Cues fit one article: Cues trimmed in the article that
    // is there and left zero-filled in the one that is not.
    let wide = generated_wide();
    let (wide_patch, wide_missing, wide_expected) = trim_with_missing_articles(&wide);
    let rest = articles_of(wide.cues.clone()).start + 1;
    let rest = rest * ARTICLE..((rest + 1) * ARTICLE).min(usize::try_from(wide.cues.end).unwrap());
    assert!(wide_expected[rest.clone()] != wide.data[rest.clone()]);
    assert!(wide_expected[rest.clone()] == applied(&wide.data, &wide_patch)[rest]);
    for (mode, data, (patch, missing, expected)) in [
        (Mode::Hide, &file.data, hide_with_missing_headers(&file)),
        (Mode::Trim, &file.data, trim_with_missing_articles(&file)),
        (
            Mode::Trim,
            &wide.data,
            (wide_patch, wide_missing, wide_expected),
        ),
    ] {
        let lib = library(
            &[Spec {
                name: "a.mkv",
                data,
                filter: Some(stored(&patch)),
            }],
            |_, index| missing.contains(&index),
        )
        .await;
        let item = &lib.files[0];
        // A small file: two missing articles are well past the 2 % damage cap, so
        // playback fills them under the plain rule (no more than two fills in a row).
        let on = lib.vfs(true, &cache());
        on.set_gap_tolerance(false);
        let read = read_all(&on, item).await;
        assert!(read == expected, "{mode:?}: playback over missing articles");
        let off = lib.vfs(false, &cache());
        off.set_gap_tolerance(false);
        assert!(read_all(&off, item).await == zero_filled(data, &missing).0);

        let failed = analysis(&on, item).await.unwrap_err();
        let source_failed = analysis(&off, item).await.unwrap_err();
        assert_eq!(failed.kind(), source_failed.kind(), "{mode:?}");
        assert_eq!(lib.articles[0].len(), data.len().div_ceil(ARTICLE));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_handle_reads_the_patched_file_across_seeks() {
    let file = generated();
    let source = &file.data;
    let len = source.len();
    for mode in MODES {
        let patch = patch_of(source, mode);
        let patched = applied(source, &patch);
        let lib = library(
            &[Spec {
                name: "a.mkv",
                data: source,
                filter: Some(stored(&patch)),
            }],
            |_, _| false,
        )
        .await;
        let vfs = lib.vfs(true, &cache());
        let mut handle = vfs
            .open(&Node::Item(lib.files[0].clone()), origin())
            .await
            .unwrap()
            .unwrap();
        let mut spots: Vec<usize> = patch
            .edits
            .iter()
            .map(|e| usize::try_from(e.at).unwrap() + 3)
            .collect();
        spots.extend(block_ids(&file, &patch).into_iter().take(8));
        for spot in spots {
            // Read across the spot, then seek back into what was read, past it, before
            // it, and by a relative step, all on the one handle.
            for (at, n) in [
                (spot.saturating_sub(50), 100),
                (spot.saturating_sub(20), 40),
                (spot + 500, 64),
                (spot.saturating_sub(200), 300),
            ] {
                let at = at.min(len);
                let n = n.min(len - at);
                handle.seek(SeekFrom::Start(at as u64)).await.unwrap();
                let mut got = vec![0; n];
                handle.read_exact(&mut got).await.unwrap();
                assert!(got == patched[at..at + n], "{mode:?}: {n} at {at}");
            }
            let back = handle.seek(SeekFrom::Current(-150)).await.unwrap();
            let at = usize::try_from(back).unwrap();
            let mut big = vec![0; 9000.min(len - at)];
            let n = handle.read(&mut big).await.unwrap();
            assert!(
                n > 0 && big[..n] == patched[at..at + n],
                "{mode:?}: read at {at}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn untrusted_sizes_patch_only_windows_the_provider_has() {
    // Sizes not trusted: the patch layer cannot map segments, so it checks each read
    // window as a whole.
    let file = generated();
    for mode in MODES {
        let patch = patch_of(&file.data, mode);
        let lib = library_sized(
            &[Spec {
                name: "a.mkv",
                data: &file.data,
                filter: Some(stored(&patch)),
            }],
            |_, _| false,
            false,
        )
        .await;
        let vfs = lib.vfs(true, &cache());
        assert!(
            read_all(&vfs, &lib.files[0]).await == applied(&file.data, &patch),
            "{mode:?}"
        );
    }

    let wide = generated_wide();
    let (patch, missing, _) = trim_with_missing_articles(&wide);
    let source = &wide.data;
    let patched = applied(source, &patch);
    let lib = library_sized(
        &[Spec {
            name: "a.mkv",
            data: source,
            filter: Some(stored(&patch)),
        }],
        |_, index| missing.contains(&index),
        false,
    )
    .await;
    let item = &lib.files[0];
    let vfs = lib.vfs(true, &cache());
    vfs.set_gap_tolerance(false);
    let (filled, gone) = zero_filled(source, &missing);
    let read = read_all(&vfs, item).await;
    let edit = patch.edits[0].range();
    let edit = usize::try_from(edit.start).unwrap()..usize::try_from(edit.end).unwrap();
    for (i, &byte) in read.iter().enumerate() {
        if gone[i] {
            assert_eq!(byte, 0, "missing byte {i} stays as playback fills it");
        } else if edit.contains(&i) {
            assert!(byte == patched[i] || byte == source[i], "edit byte {i}");
        } else {
            assert_eq!(byte, filled[i], "byte {i}");
        }
    }
    // A window wholly inside a present article of the Cues is patched; one inside the
    // missing article stays zero-filled.
    let cues = articles_of(wide.cues.clone());
    let end = usize::try_from(wide.cues.end).unwrap();
    let present = (cues.start + 1) * ARTICLE..((cues.start + 2) * ARTICLE).min(end);
    let absent = cues.start * ARTICLE..(cues.start + 1) * ARTICLE;
    assert!(missing.contains(&cues.start) && !missing.contains(&(cues.start + 1)));
    let read = read_range(&vfs, item, present.clone()).await;
    assert!(read == patched[present], "present Cues article");
    let absent = absent.start.max(edit.start)..absent.end;
    let read = read_range(&vfs, item, absent.clone()).await;
    assert!(read.iter().all(|&b| b == 0), "missing Cues article");
}

#[tokio::test(flavor = "multi_thread")]
async fn files_with_no_stored_patch_are_served_as_the_source() {
    let few = MkvSpec {
        cue_subtitles: false,
        ..MkvSpec::many_subtitles(10, 1025)
    }
    .generate();
    let no_cues = Outcome::from(work_out(read_whole(&few.data), Mode::Trim));
    assert!(matches!(&no_cues, Outcome::NoPatch { .. }), "{no_cues:?}");
    let other = Corpus::generate(1025, 3, ARTICLE).data;
    let not_mkv = Outcome::from(work_out(read_whole(&other), Mode::Trim));
    assert!(matches!(&not_mkv, Outcome::NoPatch { .. }), "{not_mkv:?}");
    let plain = generated();
    let lib = library(
        &[
            Spec {
                name: "few.mkv",
                data: &few.data,
                filter: Some(blob::encode_track_filter(&no_cues).unwrap()),
            },
            Spec {
                name: "other.bin",
                data: &other,
                filter: Some(blob::encode_track_filter(&not_mkv).unwrap()),
            },
            Spec {
                name: "plain.mkv",
                data: &plain.data,
                filter: None,
            },
        ],
        |_, _| false,
    )
    .await;
    let vfs = lib.vfs(true, &cache());
    for (item, data) in lib.files.iter().zip([&few.data, &other, &plain.data]) {
        assert!(read_all(&vfs, item).await == *data, "{}", item.name);
        assert!(analysis(&vfs, item).await.unwrap() == *data);
        assert!(!matches!(
            vfs.open_analysis(item).await.unwrap(),
            Reader::Patched(_)
        ));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cache_keeps_the_source() {
    let file = generated();
    let source = &file.data;
    for mode in MODES {
        let patch = patch_of(source, mode);
        let patched = applied(source, &patch);
        for first_on in [true, false] {
            let lib = library(
                &[Spec {
                    name: "a.mkv",
                    data: source,
                    filter: Some(stored(&patch)),
                }],
                |_, _| false,
            )
            .await;
            let item = &lib.files[0];
            let shared = cache();
            let on = lib.vfs(true, &shared);
            let off = lib.vfs(false, &shared);
            let order = if first_on {
                [true, false, true]
            } else {
                [false, true, false]
            };
            let mut fetched = None;
            for switch in order {
                let vfs = if switch { &on } else { &off };
                let read = read_all(vfs, item).await;
                let expected = if switch { &patched } else { source };
                assert!(read == *expected, "{mode:?}, switch {switch}");
                let bodies = lib.server.body_commands();
                assert_eq!(*fetched.get_or_insert(bodies), bodies, "{mode:?}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_serves_the_stored_patch() {
    let file = generated();
    let source = &file.data;
    for mode in MODES {
        let patch = patch_of(source, mode);
        let patched = applied(source, &patch);
        let lib = library(
            &[Spec {
                name: "a.mkv",
                data: source,
                filter: Some(stored(&patch)),
            }],
            |_, _| false,
        )
        .await;
        let Library {
            server: _server,
            client,
            db,
            path,
            files,
            ..
        } = lib;
        db.close().await;
        drop(db);
        let db = Db::connect(&format!("sqlite:{}", path.display()))
            .await
            .unwrap();
        let vfs = Vfs::new(db, client, Budget::new(1 << 22), 1 << 20, "/mnt")
            .with_cache(cache())
            .with_track_filter();
        assert!(read_all(&vfs, &files[0]).await == patched, "{mode:?}");
    }
}

/// Collects WARN events as `message reason=…` lines.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

struct Line(String);

impl tracing::field::Visit for Line {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        write!(self.0, " {}={value:?}", field.name()).unwrap();
    }
}

impl tracing::Subscriber for Warnings {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::WARN {
            let mut line = Line(String::new());
            event.record(&mut line);
            self.0.lock().unwrap().push(line.0);
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn an_unreadable_blob_serves_the_source_with_one_warning() {
    let file = generated();
    let lib = library(
        &[Spec {
            name: "a.mkv",
            data: &file.data,
            filter: Some(b"not a track-filter blob".to_vec()),
        }],
        |_, _| false,
    )
    .await;
    let item = &lib.files[0];
    let vfs = lib.vfs(true, &cache());
    let warnings = Warnings::default();
    let read = {
        let _guard = tracing::subscriber::set_default(warnings.clone());
        read_all(&vfs, item).await
    };
    assert!(read == file.data);
    let lines = warnings.0.lock().unwrap().clone();
    let patch_lines: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("track-filter"))
        .collect();
    assert_eq!(patch_lines.len(), 1, "{lines:?}");
    assert!(patch_lines[0].contains(" reason="), "{lines:?}");
    assert!(
        patch_lines[0].contains(&format!(" item={}", item.id)),
        "{lines:?}"
    );
}
