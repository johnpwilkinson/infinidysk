//! The served-Cues variants of the trim against generated files, and how much start time
//! each is predicted to save.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::ops::Range;
use std::sync::LazyLock;

use infinidysk_core::ByteRange;
use infinidysk_core::mkv::{
    CuePoint, CuePosition, Error, Mkv, Reader, Seek, Step, TrackKind, timestamp_scale,
};
use infinidysk_core::track_filter::{
    CuesVariant, Keep, Mode, NoPatch, Patch, budget_every_ms, work_out, work_out_cues,
};
use infinidysk_testkit::mkv::DEFAULT_TIMESTAMP_SCALE;
use infinidysk_testkit::{GeneratedMkv, MkvSpec, SubtitleSpec};

const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const CRC_32: u8 = 0xBF;
const TRACK_NUMBER: u32 = 0xD7;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TIME: u32 = 0xB3;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_TRACK: u32 = 0xF7;
const CUE_CLUSTER_POSITION: u32 = 0xF1;
const CUE_RELATIVE_POSITION: u32 = 0xF0;
const CUE_DURATION: u32 = 0xB2;
const CUE_BLOCK_NUMBER: u32 = 0x5378;
const VOID: u8 = 0xEC;

/// Entry 10's start models: a fixed cost, then per KB of Cues or per cue position.
const START_FIXED_MS: f64 = 2800.0;
const START_MS_PER_KB: f64 = 62.0;
const START_MS_PER_POSITION: f64 = 1.35;

/// Reads the whole file in one call, as a caller holding all of it does.
fn read(data: &[u8]) -> Result<Mkv, Error> {
    match Reader::new(data.len() as u64).next(0, data) {
        Ok(Step::Done(mkv)) => Ok(mkv),
        Ok(Step::Need(range)) => panic!("the whole file is in the buffer, yet {range:?}"),
        Err(error) => Err(error),
    }
}

fn cues_of(file: &GeneratedMkv, variant: CuesVariant) -> Result<Patch, NoPatch> {
    work_out_cues(
        &read(&file.data).unwrap(),
        &variant,
        file.data.len() as u64,
        Some(DEFAULT_TIMESTAMP_SCALE),
    )
}

const fn variant(keep: Keep, lean: bool) -> CuesVariant {
    CuesVariant { keep, lean }
}

const TRIM: CuesVariant = variant(Keep::All, false);
const EVERY_10_S: Keep = Keep::Every { every_ms: 10_000 };
const DENSE_START: Keep = Keep::DenseStart {
    dense_ms: 600_000,
    every_ms: 10_000,
};
const BUDGET: Keep = Keep::Budget { max_ms: 15_000 };

/// Every variant built, by name, the trim first.
const VARIANTS: [(&str, CuesVariant); 7] = [
    ("trim", TRIM),
    ("trim+lean", variant(Keep::All, true)),
    ("every 10 s", variant(EVERY_10_S, false)),
    ("every 10 s+lean", variant(EVERY_10_S, true)),
    ("dense-start 600/10 s", variant(DENSE_START, false)),
    ("budget max 15 s", variant(BUDGET, false)),
    ("none", variant(Keep::None, false)),
];

/// A file shaped like the 4K one entry 10 measured: a video keyframe every 2,340 ms over
/// 4,000 Clusters, two cued subtitle tracks.
static UHD: LazyLock<GeneratedMkv> = LazyLock::new(|| {
    MkvSpec {
        clusters: 4000,
        cluster_ms: 2340,
        ..MkvSpec::many_subtitles(2, 1025)
    }
    .generate()
});

fn range(r: &Range<u64>) -> Range<usize> {
    usize::try_from(r.start).unwrap()..usize::try_from(r.end).unwrap()
}

fn subtitles(mkv: &Mkv) -> Vec<u64> {
    mkv.tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Subtitle)
        .map(|t| t.number)
        .collect()
}

/// The cue points the trim leaves: without subtitle positions, none left empty.
fn trimmed(mkv: &Mkv) -> Vec<CuePoint> {
    let subtitles = subtitles(mkv);
    mkv.cues
        .as_ref()
        .unwrap()
        .points
        .iter()
        .cloned()
        .map(|mut p| {
            p.positions.retain(|q| !subtitles.contains(&q.track));
            p
        })
        .filter(|p| !p.positions.is_empty())
        .collect()
}

/// The points the trim leaves that hold a video position (track 1): what the time keeps
/// choose among.
fn video_points(mkv: &Mkv) -> Vec<CuePoint> {
    trimmed(mkv)
        .into_iter()
        .filter(|p| p.positions.iter().any(|q| q.track == 1))
        .collect()
}

/// The longest gap between video cue points, in ms.
fn video_cue_gap(mkv: &Mkv) -> u64 {
    let video = video_points(mkv);
    video
        .windows(2)
        .map(|w| w[1].time - w[0].time)
        .max()
        .unwrap()
}

/// The spacing `budget max 15 s` takes for `file` (1 ms ticks): from the first to the last
/// video cue point.
fn budget_spacing(file: &GeneratedMkv) -> u64 {
    let video = video_points(&read(&file.data).unwrap());
    let span = video.last().unwrap().time - video[0].time;
    budget_every_ms(span, file.data.len() as u64, 15_000).unwrap()
}

/// The longest gap between video keyframes, in ms.
fn keyframe_gap(file: &GeneratedMkv) -> u64 {
    let times: Vec<u64> = file
        .blocks
        .iter()
        .filter(|b| b.track == 1 && b.cued)
        .map(|b| b.time)
        .collect();
    times.windows(2).map(|w| w[1] - w[0]).max().unwrap()
}

/// The times `keep` serves from `points` (in ms), worked out another way than the code
/// does: every point before the dense start, and the first point at or after each
/// multiple of the spacing.
fn expected_times(points: &[CuePoint], dense: u64, every: u64) -> Vec<u64> {
    let times: Vec<u64> = points.iter().map(|p| p.time).collect();
    let last = *times.last().unwrap();
    let mut kept: Vec<u64> = times.iter().copied().filter(|&t| t < dense).collect();
    let mut multiple = 0;
    while multiple <= last {
        if let Some(&t) = times.iter().find(|&&t| t >= multiple) {
            kept.push(t);
        }
        multiple += every;
    }
    kept.sort_unstable();
    kept.dedup();
    kept
}

/// Checks the patch of `variant` for `file` and returns the patched file.
fn check(file: &GeneratedMkv, variant: CuesVariant, patch: &Patch) -> Vec<u8> {
    assert_eq!(patch.mode, Mode::Trim);
    assert!(patch.hidden.is_empty() && patch.blocks.is_empty());
    for pair in patch.edits.windows(2) {
        assert!(
            pair[0].range().end <= pair[1].at,
            "edits overlap or are unsorted"
        );
    }

    // Same length; every byte outside the edits, the Clusters' included, unchanged.
    let mut patched = file.data.clone();
    patch.apply(&mut patched);
    assert_eq!(patched.len(), file.data.len());
    let mut from = 0;
    for edit in &patch.edits {
        let at = usize::try_from(edit.at).unwrap();
        assert_eq!(patched[from..at], file.data[from..at], "{variant}");
        from = at + edit.bytes.len();
    }
    assert_eq!(patched[from..], file.data[from..], "{variant}");
    let clusters = range(&file.clusters);
    assert_eq!(patched[clusters.clone()], file.data[clusters], "{variant}");
    assert_ne!(patched, file.data, "{variant}: nothing changed");

    // Edits laid over any window give the same bytes as over the whole file.
    for chunk in [1, 7, 1000, 4096] {
        let mut windowed = file.data.clone();
        for (index, window) in windowed.chunks_mut(chunk).enumerate() {
            patch.apply_edits((index * chunk) as u64, window);
        }
        assert!(windowed == patched, "{variant}: windows of {chunk}");
    }

    let original = read(&file.data).unwrap();
    let reread = read(&patched).unwrap();
    assert_eq!(reread.tracks, original.tracks, "{variant}");
    for seek in &reread.seeks {
        assert_eq!(
            id_at(&patched, seek.target),
            seek.id,
            "{variant}: {seek:?} points elsewhere"
        );
    }
    if variant.keep == Keep::None {
        assert_eq!(reread.cues, None, "{variant}");
        assert!(
            reread.seeks.iter().all(|s| s.id != CUES),
            "{variant}: a Seek still names the Cues"
        );
        return patched;
    }

    // Points in time order, each with a position, each one of the trim's points with the
    // same Clusters: the block's position is gone only when lean.
    let trimmed = trimmed(&original);
    let points = reread.cues.as_ref().unwrap().points.clone();
    assert!(!points.is_empty(), "{variant}");
    assert!(
        points.windows(2).all(|w| w[0].time < w[1].time),
        "{variant}"
    );
    for point in &points {
        assert!(!point.positions.is_empty(), "{variant}");
        let before = trimmed.iter().find(|p| p.time == point.time).unwrap();
        let expected: Vec<CuePosition> = before
            .positions
            .iter()
            .map(|q| CuePosition {
                relative: if variant.lean { None } else { q.relative },
                ..q.clone()
            })
            .collect();
        assert_eq!(point.positions, expected, "{variant}");
        kept_bytes(file, &patched, &original, point, variant.lean);
    }
    patched
}

/// A served point keeps its `CueTime` bytes, and each kept position its `CueTrack` and
/// `CueClusterPosition` bytes; with `lean` it holds nothing else, without it each kept
/// position is its old bytes.
fn kept_bytes(file: &GeneratedMkv, patched: &[u8], original: &Mkv, point: &CuePoint, lean: bool) {
    let old = original
        .cues
        .as_ref()
        .unwrap()
        .points
        .iter()
        .find(|p| p.time == point.time)
        .unwrap();
    let old_bytes = &file.data[range(&(old.range.start..old.range.end))];
    let new_bytes = &patched[range(&(point.range.start..point.range.end))];
    let old_fields = point_fields(old_bytes);
    let new_fields = point_fields(new_bytes);
    assert_eq!(new_fields.0, old_fields.0, "CueTime bytes");
    for position in &new_fields.1 {
        let track = &position[0].1;
        let old_position = old_fields
            .1
            .iter()
            .find(|q| &q[0].1 == track)
            .expect("a kept position was in the old point");
        if lean {
            let ids: Vec<u32> = position.iter().map(|(id, _)| *id).collect();
            assert_eq!(ids, [CUE_TRACK, CUE_CLUSTER_POSITION]);
            let old_kept: Vec<_> = old_position
                .iter()
                .filter(|(id, _)| {
                    ![CUE_RELATIVE_POSITION, CUE_DURATION, CUE_BLOCK_NUMBER].contains(id)
                })
                .cloned()
                .collect();
            assert_eq!(position, &old_kept);
        } else {
            assert_eq!(position, old_position);
        }
    }
}

/// A `CuePoint`'s `CueTime` element bytes, and each `CueTrackPositions` as its children
/// (ID, whole element bytes), `CueTrack` first as the generator writes it.
type Fields = (Vec<u8>, Vec<Vec<(u32, Vec<u8>)>>);

fn point_fields(bytes: &[u8]) -> Fields {
    let (_, size_len) = vint(&bytes[1..]);
    let mut time = Vec::new();
    let mut positions = Vec::new();
    for child in children(bytes, 1 + size_len, bytes.len()) {
        match child.0 {
            CUE_TIME => time = bytes[child.1..child.3].to_vec(),
            CUE_TRACK_POSITIONS => positions.push(
                children(bytes, child.2, child.3)
                    .into_iter()
                    .map(|c| (c.0, bytes[c.1..c.3].to_vec()))
                    .collect(),
            ),
            _ => {}
        }
    }
    (time, positions)
}

/// Seeks 500 seeded times through the served Cues of `patched` and returns the longest
/// distance from a served block to the time asked for. Each served block must be a video
/// keyframe.
fn longest_seek(file: &GeneratedMkv, patched: &[u8], lean: bool) -> u64 {
    let video = video_points(&read(&file.data).unwrap());
    let (first, last) = (video[0].time, video.last().unwrap().time);
    let points = read(patched).unwrap().cues.unwrap().points;
    let mut rng = 1025u64;
    let mut longest = 0;
    for _ in 0..500 {
        rng = rng
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let time = first + (rng >> 33) % (last - first + 1);
        let at = points.partition_point(|p| p.time <= time);
        let point = &points[at.checked_sub(1).expect("a point at or before the time")];
        let position = &point.positions[0];
        let block = if lean {
            assert_eq!(position.relative, None);
            file.blocks
                .iter()
                .filter(|b| b.cluster_at == position.cluster_at)
                .min_by_key(|b| b.relative)
                .unwrap()
        } else {
            let relative = position.relative.unwrap();
            file.blocks
                .iter()
                .find(|b| b.cluster_at == position.cluster_at && b.relative == relative)
                .unwrap()
        };
        let flags = file.data[usize::try_from(block.payload_start).unwrap() - 1];
        assert!(
            block.track == 1 && flags & 0x80 != 0,
            "{block:?} is no video keyframe"
        );
        assert!(block.time <= time);
        longest = longest.max(time - block.time);
    }
    longest
}

#[test]
fn the_default_variant_is_the_trim() {
    let files = [
        MkvSpec::many_subtitles(15, 1025),
        MkvSpec {
            clusters: 20,
            ..MkvSpec::many_subtitles(15, 1026)
        },
        MkvSpec {
            cluster_size_widths: vec![1, 2, 4, 8],
            ..MkvSpec::many_subtitles(15, 1025)
        },
        MkvSpec::text_subtitles(vec![
            SubtitleSpec::new(Some("eng"), Some("en"), false),
            SubtitleSpec::new(Some("fre"), Some("fr"), false),
        ]),
    ];
    assert_eq!(CuesVariant::default(), TRIM);
    assert!(TRIM.is_trim() && !TRIM.needs_time());
    for spec in files {
        let file = spec.generate();
        let mkv = read(&file.data).unwrap();
        let trim = work_out(Ok(mkv.clone()), Mode::Trim);
        assert!(trim.is_ok());
        for scale in [None, Some(DEFAULT_TIMESTAMP_SCALE)] {
            let patch = work_out_cues(&mkv, &TRIM, file.data.len() as u64, scale);
            assert_eq!(patch, trim);
        }
    }
}

#[test]
fn cluster_ms_shapes_the_file() {
    let file = &*UHD;
    assert_eq!(keyframe_gap(file), 2340);
    let mkv = read(&file.data).unwrap();
    assert!(mkv.cues.as_ref().unwrap().points.len() > 4000);
    assert_eq!(trimmed(&mkv).len(), 4000);
    assert_eq!(trimmed(&mkv).last().unwrap().time, 3999 * 2340);
}

#[test]
fn every_variant_keeps_the_file_whole_and_seeks_land_on_keyframes() {
    let file = &*UHD;
    let gap = keyframe_gap(file);
    let budget = budget_spacing(file);
    for (name, variant) in VARIANTS {
        let patch = cues_of(file, variant).unwrap();
        let patched = check(file, variant, &patch);
        let bound = match variant.keep {
            Keep::All => gap,
            Keep::Every { every_ms } | Keep::DenseStart { every_ms, .. } => every_ms + gap,
            Keep::Budget { .. } => budget + gap,
            Keep::None => continue,
        };
        let longest = longest_seek(file, &patched, variant.lean);
        assert!(longest < bound, "{name}: a seek lands {longest} ms early");
    }
}

#[test]
fn time_variants_serve_the_points_the_spacing_names() {
    let file = &*UHD;
    let trimmed = trimmed(&read(&file.data).unwrap());
    let budget = budget_spacing(file);
    for (keep, dense, every) in [
        (EVERY_10_S, 0, 10_000),
        (DENSE_START, 600_000, 10_000),
        (BUDGET, 0, budget),
    ] {
        let patch = cues_of(file, variant(keep, false)).unwrap();
        let mut patched = file.data.clone();
        patch.apply(&mut patched);
        let served: Vec<u64> = read(&patched)
            .unwrap()
            .cues
            .unwrap()
            .points
            .iter()
            .map(|p| p.time)
            .collect();
        assert_eq!(served, expected_times(&trimmed, dense, every), "{keep:?}");
    }
    // Every point before 600 s, then one per 10 s.
    let dense: Vec<_> = trimmed.iter().filter(|p| p.time < 600_000).collect();
    assert_eq!(dense.len(), 257);
}

#[test]
fn a_comparison_of_the_served_cues() {
    let file = &*UHD;
    let original = read(&file.data).unwrap();
    let trimmed = trimmed(&original);
    let gap_s = float(keyframe_gap(file)) / 1000.0;
    let duration_s = float(trimmed.last().unwrap().time) / 1000.0 + gap_s;
    let budget_s = float(budget_spacing(file)) / 1000.0;

    let row = |name: &str, cues: Option<&infinidysk_core::mkv::Cues>| {
        let (bytes, points, positions) = cues.map_or((0, 0, 0), |cues| {
            (
                cues.element.len(),
                cues.points.len(),
                cues.points.iter().map(|p| p.positions.len()).sum::<usize>(),
            )
        });
        let by_bytes = START_FIXED_MS + START_MS_PER_KB * float(bytes) / 1000.0;
        let by_positions = START_FIXED_MS + START_MS_PER_POSITION * float(positions as u64);
        println!(
            "{name:<22} {bytes:>9} {points:>7} {positions:>9} {:>11.2} {:>15.2}",
            by_bytes / 1000.0,
            by_positions / 1000.0
        );
        points
    };
    println!(
        "4K-shaped file: {} bytes, {duration_s:.0} s, a keyframe every {gap_s} s, budget spacing {budget_s} s",
        file.data.len()
    );
    println!(
        "{:<22} {:>9} {:>7} {:>9} {:>11} {:>15}",
        "variant", "cues_bytes", "points", "positions", "start_s(KB)", "start_s(points)"
    );
    row("original", original.cues.as_ref());
    for (name, variant) in VARIANTS {
        let patch = cues_of(file, variant).unwrap();
        let mut patched = file.data.clone();
        patch.apply(&mut patched);
        let points = row(name, read(&patched).unwrap().cues.as_ref());
        let (dense_s, every_s) = match variant.keep {
            Keep::All => (0.0, gap_s),
            Keep::Every { every_ms } => (0.0, float(every_ms) / 1000.0),
            Keep::DenseStart { dense_ms, every_ms } => {
                (float(dense_ms) / 1000.0, float(every_ms) / 1000.0)
            }
            Keep::Budget { .. } => (0.0, budget_s),
            Keep::None => {
                assert_eq!(points, 0);
                continue;
            }
        };
        let expected = dense_s / gap_s + (duration_s - dense_s) / every_s;
        let off = (float(points as u64) - expected).abs() / expected;
        assert!(
            off <= 0.02,
            "{name}: {points} points, about {expected:.0} expected"
        );
    }
}

#[test]
fn a_time_variant_needs_the_timestamp_scale() {
    let file = MkvSpec::many_subtitles(15, 1025).generate();
    let mkv = read(&file.data).unwrap();
    let size = file.data.len() as u64;
    for keep in [EVERY_10_S, DENSE_START, BUDGET] {
        let variant = variant(keep, false);
        assert!(variant.needs_time());
        assert_eq!(
            work_out_cues(&mkv, &variant, size, None),
            Err(NoPatch::Variant(
                "the file's TimestampScale could not be read"
            ))
        );
    }
    // The others do not.
    for keep in [Keep::All, Keep::None] {
        let variant = variant(keep, true);
        assert!(!variant.needs_time());
        assert!(work_out_cues(&mkv, &variant, size, None).is_ok());
    }
}

#[test]
fn a_budget_over_no_time_cannot_apply() {
    // One Cluster: the only video cue point is at 0.
    let file = MkvSpec {
        clusters: 1,
        ..MkvSpec::many_subtitles(4, 1025)
    }
    .generate();
    let error = cues_of(&file, variant(BUDGET, false)).unwrap_err();
    assert_eq!(error, NoPatch::Variant("the Cues span no time"));
    assert_eq!(
        error.to_string(),
        "the Cues variant cannot apply: the Cues span no time"
    );
    // Every N still serves that one point.
    cues_of(&file, variant(EVERY_10_S, false)).unwrap();
}

#[test]
fn a_variant_that_keeps_everything_leaves_the_cues_unchanged() {
    let file = MkvSpec {
        cue_subtitles: false,
        ..MkvSpec::many_subtitles(4, 1025)
    }
    .generate();
    assert_eq!(
        work_out(read(&file.data), Mode::Trim),
        Err(NoPatch::NoSubtitleCues)
    );
    // A keyframe every 2 s, so every point is at or after the next multiple of 1 s.
    let error = cues_of(&file, variant(Keep::Every { every_ms: 1000 }, false)).unwrap_err();
    assert_eq!(error, NoPatch::CuesUnchanged);
    // A variant that drops anything patches a file with no subtitle cue point.
    let patch = cues_of(&file, variant(Keep::Every { every_ms: 4000 }, false)).unwrap();
    check(
        &file,
        variant(Keep::Every { every_ms: 4000 }, false),
        &patch,
    );
    let patch = cues_of(&file, variant(Keep::All, true)).unwrap();
    check(&file, variant(Keep::All, true), &patch);
}

#[test]
fn file_level_refusals_are_the_trim_s() {
    let mut no_cues = MkvSpec::many_subtitles(15, 1025).generate();
    let seek_head = find(&top(&no_cues), SEEK_HEAD);
    let seek = children(&no_cues.data, seek_head.2, seek_head.3)
        .into_iter()
        .filter(|c| c.0 == SEEK)
        .find(|seek| {
            let id = find(&children(&no_cues.data, seek.2, seek.3), SEEK_ID);
            no_cues.data[id.2..id.3] == CUES.to_be_bytes()
        })
        .unwrap();
    void_out(&mut no_cues.data, seek.1..seek.3);
    let cues = range(&no_cues.cues);
    void_out(&mut no_cues.data, cues);

    let mut duplicate = MkvSpec::many_subtitles(15, 1025).generate();
    let entry = range(&duplicate.tracks[5].entry);
    let number = find(
        &children(&duplicate.data, entry.start + 2, entry.end),
        TRACK_NUMBER,
    );
    duplicate.data[number.2] = 5;

    for file in [&no_cues, &duplicate] {
        let trim = work_out(read(&file.data), Mode::Trim).unwrap_err();
        assert!(
            matches!(trim, NoPatch::NoCues | NoPatch::DuplicateTrackNumber { .. }),
            "{trim}"
        );
        for (_, variant) in VARIANTS {
            assert_eq!(cues_of(file, variant), Err(trim.clone()), "{variant}");
        }
    }
}

#[test]
fn no_cues_voids_the_cues_and_their_seek_entry() {
    let file = MkvSpec::many_subtitles(15, 1025).generate();
    let none = variant(Keep::None, true);
    let patch = cues_of(&file, none).unwrap();
    // The Cues element and its one Seek entry, each a Void of its own length.
    assert_eq!(patch.edits.len(), 2);
    let cues = patch
        .edits
        .iter()
        .find(|e| e.at == file.cues.start)
        .unwrap();
    assert_eq!(cues.range().end, file.cues.end);
    for edit in &patch.edits {
        assert_eq!(edit.bytes[0], VOID);
    }
    check(&file, none, &patch);

    // A SeekHead that names a second Cues element is refused: a reader would follow it.
    let mut mkv = read(&file.data).unwrap();
    let first = mkv.seeks[0].clone();
    mkv.seeks.push(Seek {
        id: CUES,
        target: file.cues.end,
        ..first
    });
    assert_eq!(
        work_out_cues(
            &mkv,
            &none,
            file.data.len() as u64,
            Some(DEFAULT_TIMESTAMP_SCALE)
        ),
        Err(NoPatch::Variant("a SeekHead names a second Cues element"))
    );
}

/// Retags one video keyframe's `CueTrackPositions` in `file` so it names the audio track
/// (2) and points at its Cluster's first audio block: the first keyframe whose
/// `CueRelativePosition` is long enough to hold that block's. Every length stays the same.
/// The generator never cues audio. (As `track_filter_trim.rs` does.)
fn cue_one_audio_block(file: &mut GeneratedMkv) {
    let cues = find(&top(file), CUES);
    let video: Vec<_> = children(&file.data, cues.2, cues.3)
        .into_iter()
        .filter(|c| c.0 == CUE_POINT)
        .flat_map(|point| children(&file.data, point.2, point.3))
        .filter(|c| c.0 == CUE_TRACK_POSITIONS)
        .map(|positions| children(&file.data, positions.2, positions.3))
        .filter(|fields| {
            let track = find(fields, CUE_TRACK);
            uint(&file.data[track.2..track.3]) == 1
        })
        .collect();
    let keyframes: Vec<_> = file
        .blocks
        .iter()
        .filter(|b| b.track == 1 && b.cued)
        .collect();
    assert_eq!(video.len(), keyframes.len());
    let audio = |cluster_at| {
        file.blocks
            .iter()
            .find(|b| b.track == 2 && b.cluster_at == cluster_at)
            .unwrap()
            .relative
    };
    let fits = |fields: &[(u32, usize, usize, usize)], relative: u64| {
        let field = find(fields, CUE_RELATIVE_POSITION);
        relative < 1 << (8 * (field.3 - field.2))
    };
    let (fields, relative) = video
        .iter()
        .zip(&keyframes)
        .map(|(fields, keyframe)| (fields, audio(keyframe.cluster_at)))
        .find(|(fields, relative)| fits(fields, *relative))
        .expect("a keyframe whose CueRelativePosition can hold the first audio block's");
    let track = find(fields, CUE_TRACK);
    assert_eq!(track.3 - track.2, 1);
    file.data[track.2] = 2;
    let field = find(fields, CUE_RELATIVE_POSITION);
    let len = field.3 - field.2;
    file.data[field.2..field.3].copy_from_slice(&relative.to_be_bytes()[8 - len..]);
}

#[test]
fn time_keeps_choose_and_serve_only_video_cue_points() {
    let mut file = UHD.clone();
    cue_one_audio_block(&mut file);
    let original = read(&file.data).unwrap();
    assert!(
        trimmed(&original)
            .iter()
            .any(|p| p.positions.iter().all(|q| q.track == 2)),
        "an audio-only cue point"
    );
    // One keyframe is no longer cued as video, so the gap between video cue points is wider.
    let gap = video_cue_gap(&original);
    let budget = budget_spacing(&file);
    for keep in [EVERY_10_S, DENSE_START, BUDGET] {
        for lean in [false, true] {
            let variant = variant(keep, lean);
            let patch = cues_of(&file, variant).unwrap();
            let patched = check(&file, variant, &patch);
            let points = read(&patched).unwrap().cues.unwrap().points;
            assert!(
                points
                    .iter()
                    .all(|p| p.positions.iter().any(|q| q.track == 1)),
                "{variant}: a served point names no video track"
            );
            let bound = match keep {
                Keep::Every { every_ms } | Keep::DenseStart { every_ms, .. } => every_ms + gap,
                _ => budget + gap,
            };
            let longest = longest_seek(&file, &patched, lean);
            assert!(
                longest < bound,
                "{variant}: a seek lands {longest} ms early"
            );
        }
    }
}

#[test]
fn a_variant_left_with_no_cue_point_is_refused() {
    let file = MkvSpec::many_subtitles(4, 1025).generate();
    let size = file.data.len() as u64;
    let nothing = Err(NoPatch::Variant("no cue point would be left"));
    // No video cue point: each video position names the audio track instead.
    let mut mkv = read(&file.data).unwrap();
    for point in &mut mkv.cues.as_mut().unwrap().points {
        for position in &mut point.positions {
            if position.track == 1 {
                position.track = 2;
            }
        }
    }
    for keep in [EVERY_10_S, DENSE_START, BUDGET] {
        let result = work_out_cues(
            &mkv,
            &variant(keep, false),
            size,
            Some(DEFAULT_TIMESTAMP_SCALE),
        );
        assert_eq!(result, nothing, "{keep:?}");
    }
    // Only subtitle cue points: the lean trim has nothing left to serve either.
    let mut mkv = read(&file.data).unwrap();
    let subtitles = subtitles(&mkv);
    mkv.cues
        .as_mut()
        .unwrap()
        .points
        .retain(|p| p.positions.iter().all(|q| subtitles.contains(&q.track)));
    let lean = work_out_cues(
        &mkv,
        &variant(Keep::All, true),
        size,
        Some(DEFAULT_TIMESTAMP_SCALE),
    );
    assert_eq!(lean, nothing);
    assert_eq!(
        NoPatch::Variant("no cue point would be left").to_string(),
        "the Cues variant cannot apply: no cue point would be left"
    );
}

#[test]
fn no_cues_voids_the_crc_of_the_seek_head_it_changes() {
    let mut file = MkvSpec::many_subtitles(4, 1025).generate();
    let top = top(&file);
    let (seek_head, void) = (top[0], top[1]);
    assert_eq!((seek_head.0, void.0), (SEEK_HEAD, u32::from(VOID)));
    assert_eq!(
        seek_head.2 - seek_head.1,
        5,
        "a 4-byte ID and a 1-byte size"
    );
    // The SeekHead's body gains a CRC-32 first, as ffmpeg writes it; the Void after it
    // gives up those 6 bytes.
    let body = file.data[seek_head.2..seek_head.3].to_vec();
    let mut rebuilt = SEEK_HEAD.to_be_bytes().to_vec();
    rebuilt.push(0x80 | u8::try_from(body.len() + 6).unwrap());
    rebuilt.extend([CRC_32, 0x84]);
    rebuilt.extend(crc32(&body).to_le_bytes());
    rebuilt.extend(&body);
    let void_len = void.3 - void.1 - 6;
    rebuilt.extend([VOID, 0x80 | u8::try_from(void_len - 2).unwrap()]);
    rebuilt.resize(void.3 - seek_head.1, 0);
    file.data[seek_head.1..void.3].copy_from_slice(&rebuilt);

    let mkv = read(&file.data).unwrap();
    let crc = ByteRange {
        start: seek_head.2 as u64,
        end: seek_head.2 as u64 + 6,
    };
    assert_eq!(mkv.seeks.len(), 4);
    assert!(mkv.seeks.iter().all(|seek| seek.crc == Some(crc)));

    let none = variant(Keep::None, false);
    let patch = cues_of(&file, none).unwrap();
    // The Cues, their Seek entry and the CRC-32, which is voided once.
    assert_eq!(patch.edits.len(), 3);
    let voided = patch.edits.iter().find(|e| e.at == crc.start).unwrap();
    assert_eq!(voided.bytes, [VOID, 0x84, 0, 0, 0, 0]);
    check(&file, none, &patch);
}

#[test]
fn time_variants_follow_the_timestamp_scale() {
    let file = MkvSpec {
        clusters: 20,
        timestamp_scale: 100_000,
        ..MkvSpec::many_subtitles(4, 1025)
    }
    .generate();
    let mkv = read(&file.data).unwrap();
    let info = mkv.info.unwrap();
    let body = &file.data[range(&(info.start..info.end))];
    assert_eq!(timestamp_scale(body, info.start), Ok(100_000));

    // Without the element, Matroska's default; 0 is corrupt.
    let (start, end) = (
        range(&(info.start..info.end)).start,
        range(&(info.start..info.end)).end,
    );
    let others: Vec<u8> = children(&file.data, start, end)
        .into_iter()
        .filter(|c| c.0 != TIMESTAMP_SCALE)
        .flat_map(|c| file.data[c.1..c.3].to_vec())
        .collect();
    assert_eq!(
        timestamp_scale(&others, info.start),
        Ok(DEFAULT_TIMESTAMP_SCALE)
    );
    let zero = [&[0x2A, 0xD7, 0xB1, 0x81, 0x00][..], &others].concat();
    assert!(matches!(
        timestamp_scale(&zero, info.start),
        Err(Error::Corrupt { .. })
    ));
    assert_eq!(find(&top(&file), INFO).2, start);

    // Every 10 s, in real time: a Cluster is 2 s, so every fifth keyframe.
    let every = variant(EVERY_10_S, false);
    let patch = work_out_cues(&mkv, &every, file.data.len() as u64, Some(100_000)).unwrap();
    let patched = check(&file, every, &patch);
    let served_ms: Vec<u64> = read(&patched)
        .unwrap()
        .cues
        .unwrap()
        .points
        .iter()
        .map(|p| p.time * 100_000 / DEFAULT_TIMESTAMP_SCALE)
        .collect();
    assert_eq!(served_ms, [0, 10_000, 20_000, 30_000]);
}

/// Matroska's CRC-32 (IEEE, reflected), which it stores little-endian.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// An unsigned integer element's body as a number.
fn uint(b: &[u8]) -> u64 {
    b.iter().fold(0, |v, &x| (v << 8) | u64::from(x))
}

/// `n` as a float; every count and time here fits 32 bits.
fn float(n: u64) -> f64 {
    f64::from(u32::try_from(n).unwrap())
}

/// The element ID at `at`.
fn id_at(data: &[u8], at: u64) -> u32 {
    let at = usize::try_from(at).unwrap();
    let id_len = data[at].leading_zeros() as usize + 1;
    data[at..at + id_len]
        .iter()
        .fold(0u32, |v, &b| (v << 8) | u32::from(b))
}

/// Overwrites `range` with a Void element of the same length.
fn void_out(data: &mut [u8], range: Range<usize>) {
    let len = range.len();
    let mut void = vec![VOID];
    if len <= 128 {
        void.push(0x80 | u8::try_from(len - 2).unwrap());
    } else {
        void.extend_from_slice(&((len - 9) as u64 | (1 << 56)).to_be_bytes());
    }
    void.resize(len, 0);
    data[range].copy_from_slice(&void);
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

fn find(list: &[(u32, usize, usize, usize)], id: u32) -> (u32, usize, usize, usize) {
    *list.iter().find(|c| c.0 == id).unwrap()
}

/// The Segment's top-level children.
fn top(file: &GeneratedMkv) -> Vec<(u32, usize, usize, usize)> {
    let data = &file.data;
    let segment = find(&children(data, 0, data.len()), SEGMENT);
    children(data, segment.2, segment.3)
}
