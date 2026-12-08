//! The Matroska reader against generated files whose content is recorded.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::ops::Range;

use infinidysk_core::ByteRange;
use infinidysk_core::mkv::{CuePoint, CuePosition, Error, Mkv, Reader, Step, Track, TrackKind};
use infinidysk_testkit::mkv::{CLUSTER_HEADER, TRACK_AUDIO, TRACK_SUBTITLE, TRACK_VIDEO};
use infinidysk_testkit::{Corpus, GeneratedMkv, MkvSpec, SubtitleSpec};

const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_TRACK: u32 = 0xF7;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const VOID: u8 = 0xEC;
const EBML: u32 = 0x1A45_DFA3;
const DOC_TYPE: u32 = 0x4282;
const TRACK_UID: u32 = 0x73C5;
const TRACK_TYPE: u32 = 0x83;
const FLAG_DEFAULT: u32 = 0x88;
const CODEC_ID: u32 = 0x86;
const CUE_TIME: u32 = 0xB3;
const CUE_CLUSTER_POSITION: u32 = 0xF1;
const CUE_RELATIVE_POSITION: u32 = 0xF0;
const TAGS: u32 = 0x1254_C367;
const TAG: u32 = 0x7373;
const TARGETS: u32 = 0x63C0;
const TARGET_TYPE_VALUE: u32 = 0x68CA;
const TAG_TRACK_UID: u32 = 0x63C5;
const SIMPLE_TAG: u32 = 0x67C8;
const TAG_NAME: u32 = 0x45A3;
const TAG_STRING: u32 = 0x4487;
const CLUSTER: u32 = 0x1F43_B675;
const TIMESTAMP: u32 = 0xE7;

/// Serves each range the reader asks for from `data`, and logs it.
fn read(data: &[u8]) -> (Result<Mkv, Error>, Vec<ByteRange>) {
    let len = data.len() as u64;
    let mut reader = Reader::new(len);
    let mut log: Vec<ByteRange> = Vec::new();
    let (mut at, mut buf): (u64, &[u8]) = (0, &[]);
    for _ in 0..10_000 {
        match reader.next(at, buf) {
            Ok(Step::Need(range)) => {
                assert!(
                    range.start <= range.end && range.end <= len,
                    "{range:?} of {len}"
                );
                assert_ne!(log.last(), Some(&range), "served range asked for again");
                log.push(range);
                at = range.start;
                buf = &data
                    [usize::try_from(range.start).unwrap()..usize::try_from(range.end).unwrap()];
            }
            Ok(Step::Done(mkv)) => return (Ok(mkv), log),
            Err(error) => return (Err(error), log),
        }
    }
    panic!("the reader never finished");
}

fn read_ok(file: &GeneratedMkv) -> (Mkv, Vec<ByteRange>) {
    let (mkv, log) = read(&file.data);
    (mkv.unwrap(), log)
}

/// What the reader should report for `file`'s tracks.
fn expected_tracks(file: &GeneratedMkv) -> Vec<Track> {
    file.tracks
        .iter()
        .map(|t| Track {
            number: t.number,
            uid: Some(t.uid),
            kind: match t.track_type {
                TRACK_VIDEO => TrackKind::Video,
                TRACK_AUDIO => TrackKind::Audio,
                TRACK_SUBTITLE => TrackKind::Subtitle,
                other => TrackKind::Other(other),
            },
            codec: t.codec.clone(),
            language: t
                .bcp47
                .clone()
                .or_else(|| t.language.clone())
                .unwrap_or_else(|| "eng".to_owned()),
            forced: t.forced,
            default: t.default,
            entry: ByteRange {
                start: t.entry.start,
                end: t.entry.end,
            },
        })
        .collect()
}

/// Checks tracks, frame counts and every cue position against the generator's record,
/// and that no read reaches into the clusters past the first Cluster header.
fn check(spec: &MkvSpec) -> (GeneratedMkv, Mkv) {
    let file = spec.generate();
    let (mkv, log) = read_ok(&file);

    assert_eq!(mkv.tracks, expected_tracks(&file));

    let frames: std::collections::BTreeMap<u64, u64> = if spec.statistics {
        file.tracks.iter().map(|t| (t.uid, t.frames)).collect()
    } else {
        std::collections::BTreeMap::new()
    };
    assert_eq!(mkv.frames, frames);

    let mut cued: Vec<_> = file
        .blocks
        .iter()
        .filter(|b| b.cued)
        .map(|b| (b.time, b.track, b.cluster_at, Some(b.relative)))
        .collect();
    let cues = mkv.cues.as_ref().unwrap();
    assert_eq!(cues.element.start..cues.element.end, file.cues);
    let body_at = cues.element.end - cues.body.len() as u64;
    assert!(body_at > cues.element.start);
    assert_eq!(
        cues.body,
        file.data[usize::try_from(body_at).unwrap()..][..cues.body.len()]
    );
    for point in &cues.points {
        assert!(body_at <= point.range.start && point.range.end <= cues.element.end);
        assert_eq!(file.data[usize::try_from(point.range.start).unwrap()], 0xBB);
    }
    let mut read_cues: Vec<_> = cues
        .points
        .iter()
        .flat_map(|p| {
            p.positions
                .iter()
                .map(|q| (p.time, q.track, q.cluster_at, q.relative))
        })
        .collect();
    cued.sort_unstable();
    read_cues.sort_unstable();
    assert_eq!(read_cues, cued);
    for track in &file.tracks {
        let expected = file
            .blocks
            .iter()
            .filter(|b| b.cued && b.track == track.number)
            .count();
        assert_eq!(
            mkv.cue_count(track.number),
            expected,
            "track {}",
            track.number
        );
    }

    assert_reads_bounded(&file, &log);
    (file, mkv)
}

/// Every range lies in the head plus the first Cluster header, in Cues or in Tags, and
/// all of them together cover no more than those.
fn assert_reads_bounded(file: &GeneratedMkv, log: &[ByteRange]) {
    let head = file.head.start..file.clusters.start + CLUSTER_HEADER;
    let inside =
        |r: &ByteRange, allowed: &Range<u64>| r.start >= allowed.start && r.end <= allowed.end;
    for range in log {
        assert!(
            inside(range, &head)
                || inside(range, &file.cues)
                || file.tags.as_ref().is_some_and(|tags| inside(range, tags)),
            "{range:?} reads outside head, Cues and Tags"
        );
    }
    let mut sorted: Vec<_> = log.iter().map(|r| (r.start, r.end)).collect();
    sorted.sort_unstable();
    let (mut covered, mut until) = (0, 0);
    for (start, end) in sorted {
        let start = start.max(until);
        if end > start {
            covered += end - start;
            until = end;
        }
    }
    let tags = file.tags.as_ref().map_or(0, |t| t.end - t.start);
    let allowed = (head.end - head.start) + (file.cues.end - file.cues.start) + tags;
    assert!(
        covered <= allowed,
        "read {covered} bytes, allowed {allowed}"
    );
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

fn small() -> MkvSpec {
    MkvSpec::many_subtitles(4, 7)
}

#[test]
fn every_subtitle_block_cued_with_statistics_tags() {
    let spec = MkvSpec::many_subtitles(34, 1025);
    let (file, mkv) = check(&spec);
    assert_eq!(mkv.tracks.len(), 36);
    for track in file
        .tracks
        .iter()
        .filter(|t| t.track_type == TRACK_SUBTITLE)
    {
        assert!(track.frames > 0);
        assert_eq!(mkv.cue_count(track.number) as u64, track.frames);
    }
}

#[test]
fn subtitle_blocks_not_cued() {
    let spec = MkvSpec {
        cue_subtitles: false,
        ..MkvSpec::many_subtitles(34, 1025)
    };
    let (file, mkv) = check(&spec);
    for point in &mkv.cues.as_ref().unwrap().points {
        assert!(point.positions.iter().all(|p| p.track == 1));
    }
    for track in file
        .tracks
        .iter()
        .filter(|t| t.track_type == TRACK_SUBTITLE)
    {
        assert_eq!(mkv.cue_count(track.number), 0);
        assert_ne!(mkv.frames[&track.uid], 0);
    }
}

#[test]
fn no_statistics_tags() {
    let spec = MkvSpec {
        statistics: false,
        ..MkvSpec::many_subtitles(34, 1025)
    };
    let (file, mkv) = check(&spec);
    assert!(file.tags.is_none());
    assert!(mkv.frames.is_empty());
}

#[test]
fn languages_fall_back_from_bcp47_to_matroska_to_eng() {
    let spec = MkvSpec {
        subtitles: vec![
            SubtitleSpec::new(Some("ger"), Some("de-CH"), false),
            SubtitleSpec::new(Some("fre"), None, true),
            SubtitleSpec::new(None, Some("pt-BR"), false),
            SubtitleSpec::new(None, None, false),
        ],
        ..small()
    };
    let (_, mkv) = check(&spec);
    let subtitles: Vec<_> = mkv
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Subtitle)
        .map(|t| (t.language.as_str(), t.forced, t.default))
        .collect();
    assert_eq!(
        subtitles,
        [
            ("de-CH", false, true),
            ("fre", true, false),
            ("pt-BR", false, false),
            ("eng", false, false),
        ]
    );
    // Video writes no FlagDefault and no language: the defaults apply.
    assert_eq!(mkv.tracks[0].language, "eng");
    assert!(mkv.tracks[0].default && !mkv.tracks[0].forced);
}

#[test]
fn seekhead_finds_cues_and_tags_after_the_clusters() {
    let file = MkvSpec::many_subtitles(34, 1025).generate();
    assert!(file.cues.start >= file.clusters.end);
    assert!(file.tags.as_ref().unwrap().start >= file.cues.end);
    let (mkv, log) = read_ok(&file);
    assert!(mkv.cues.is_some());
    assert!(!mkv.frames.is_empty());
    assert_reads_bounded(&file, &log);
    // Only the first Cluster's 12-byte header is read, and nothing else of the clusters.
    let header = ByteRange {
        start: file.clusters.start,
        end: file.clusters.start + CLUSTER_HEADER,
    };
    let cluster_reads: Vec<_> = log
        .iter()
        .filter(|r| r.end > file.clusters.start && r.start < file.clusters.end)
        .collect();
    assert_eq!(cluster_reads.last(), Some(&&header));
    assert!(
        cluster_reads
            .iter()
            .all(|r| r.start >= header.start && r.end <= header.end),
        "{cluster_reads:?}"
    );
}

#[test]
fn unknown_size_segment_ends_at_file_end() {
    let mut file = small().generate();
    let segment = find(&children(&file.data, 0, file.data.len()), SEGMENT).1;
    file.data[segment + 4..segment + 12]
        .copy_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    let expected = read_ok(&small().generate()).0;
    assert_eq!(read_ok(&file).0, expected);

    let tags = file.tags.clone().unwrap();
    for cut in [
        file.cues.start + 20,
        file.clusters.start + 100,
        tags.start + 20,
    ] {
        let (result, _) = read(&file.data[..usize::try_from(cut).unwrap()]);
        assert!(
            matches!(result, Err(Error::Truncated { .. })),
            "cut at {cut}: {result:?}"
        );
    }
}

#[test]
fn webm_doc_type_is_read() {
    let mut file = small().generate();
    let at = file.data.windows(8).position(|w| w == b"matroska").unwrap();
    file.data[at..at + 8].copy_from_slice(b"webm\0\0\0\0");
    read_ok(&file);
}

#[test]
fn not_matroska() {
    let random = Corpus::generate(3, 1, 4096).data;
    assert_ne!(random[..4], [0x1A, 0x45, 0xDF, 0xA3]);
    for data in [random.as_slice(), &[], &[0x00], b"RIFF\0\0\0\0WAVE"] {
        let (result, _) = read(data);
        assert!(matches!(result, Err(Error::NotMatroska(_))), "{result:?}");
    }

    let mut file = small().generate();
    let at = file.data.windows(8).position(|w| w == b"matroska").unwrap();
    file.data[at..at + 8].copy_from_slice(b"ebmltest");
    let (result, log) = read(&file.data);
    assert!(matches!(result, Err(Error::NotMatroska(_))), "{result:?}");
    assert!(
        log.iter().all(|r| r.end <= 64),
        "only the EBML header is read"
    );
}

#[test]
fn cut_short() {
    let file = small().generate();
    let head_end = usize::try_from(file.head.end).unwrap();
    let mut cuts: Vec<usize> = (1..head_end + 12).collect();
    for range in [&file.clusters, &file.cues, file.tags.as_ref().unwrap()] {
        let (start, end) = (
            usize::try_from(range.start).unwrap(),
            usize::try_from(range.end).unwrap(),
        );
        cuts.extend((start..end).step_by(97));
        cuts.push(end - 1);
    }
    for cut in cuts {
        let (result, _) = read(&file.data[..cut]);
        assert!(
            matches!(result, Err(Error::Truncated { .. })),
            "cut at {cut}: {result:?}"
        );
    }
}

#[test]
fn corrupt_vint_is_corrupt() {
    let mut file = small().generate();
    let tracks = find(&top(&file), TRACKS);
    file.data[tracks.1 + 4] = 0x00;
    assert_corrupt(&file.data, "bad element size");
}

#[test]
fn child_past_its_parent_end_is_corrupt() {
    let mut file = small().generate();
    let tracks = find(&top(&file), TRACKS);
    let entry = find(&children(&file.data, tracks.2, tracks.3), TRACK_ENTRY);
    let number = find(&children(&file.data, entry.2, entry.3), TRACK_NUMBER);
    assert!(entry.3 - number.2 < 126);
    file.data[number.1 + 1] = 0xFE;
    assert_corrupt(&file.data, "child runs past its parent's end");
}

#[test]
fn missing_track_number_is_corrupt() {
    let mut file = small().generate();
    let tracks = find(&top(&file), TRACKS);
    let entry = find(&children(&file.data, tracks.2, tracks.3), TRACK_ENTRY);
    let number = find(&children(&file.data, entry.2, entry.3), TRACK_NUMBER);
    file.data[number.1] = VOID;
    assert_corrupt(&file.data, "TrackEntry without TrackNumber");
}

#[test]
fn missing_cue_track_is_corrupt() {
    let mut file = small().generate();
    let cues = find(&top(&file), CUES);
    let point = find(&children(&file.data, cues.2, cues.3), CUE_POINT);
    let positions = find(&children(&file.data, point.2, point.3), CUE_TRACK_POSITIONS);
    let track = find(&children(&file.data, positions.2, positions.3), CUE_TRACK);
    file.data[track.1] = VOID;
    assert_corrupt(&file.data, "CueTrackPositions without CueTrack");
}

#[test]
fn seekhead_pointing_at_another_element_is_corrupt() {
    let mut file = small().generate();
    let segment_data = segment_data(&file);
    let (_, position) = cues_seek(&file);
    let cluster = (file.clusters.start - segment_data as u64).to_be_bytes();
    file.data[position.2..position.3].copy_from_slice(&cluster);
    assert_corrupt(&file.data, "SeekHead points at a different element");
}

fn assert_corrupt(data: &[u8], expected: &str) {
    let (result, _) = read(data);
    assert!(
        matches!(result, Err(Error::Corrupt { reason, .. }) if reason == expected),
        "{result:?}"
    );
}

#[test]
fn byte_flips_in_head_cues_and_tags_never_panic() {
    let file = small().generate();
    for range in [&file.head, &file.cues, file.tags.as_ref().unwrap()] {
        for at in range.clone() {
            let at = usize::try_from(at).unwrap();
            for flip in [0xFF, 0x01, 0x80] {
                let mut data = file.data.clone();
                data[at] ^= flip;
                let _ = read(&data);
            }
        }
    }
}

#[test]
fn short_buffer_gets_the_same_need_back_and_done_is_final() {
    let file = small().generate();
    let mut reader = Reader::new(file.data.len() as u64);
    let Ok(Step::Need(first)) = reader.next(0, &[]) else {
        panic!("expected a Need");
    };
    assert_eq!(reader.next(0, &file.data[..2]).unwrap(), Step::Need(first));
    assert_eq!(reader.next(5, &file.data[5..]).unwrap(), Step::Need(first));
    let Step::Done(mkv) = reader.next(0, &file.data).unwrap() else {
        panic!("the whole file finishes the read");
    };
    assert_eq!(mkv, read_ok(&file).0);
    assert_eq!(reader.next(0, &file.data), Err(Error::Finished));
}

#[test]
fn generation_is_deterministic() {
    let spec = MkvSpec::many_subtitles(34, 1025);
    assert_eq!(spec.generate(), spec.generate());
    let other = MkvSpec {
        seed: 1026,
        ..spec.clone()
    };
    assert_ne!(spec.generate().data, other.generate().data);
}

#[test]
fn every_recorded_block_is_where_the_generator_says() {
    let file = MkvSpec::many_subtitles(34, 1025).generate();
    let data = &file.data;
    for block in &file.blocks {
        assert!(file.clusters.contains(&block.at));
        assert_eq!(block.at, block.cluster_at + CLUSTER_HEADER + block.relative);
        let at = usize::try_from(block.at).unwrap();
        let element = children(data, at, at + 1)[0];
        let payload = match element.0 {
            SIMPLE_BLOCK => element.2,
            BLOCK_GROUP => find(&children(data, element.2, element.3), BLOCK).2,
            other => panic!("{other:x} at {at}"),
        };
        assert_eq!(vint(&data[payload..]).0, block.track, "block at {at}");
        let subtitle = block.track >= 3;
        assert_eq!(element.0 == BLOCK_GROUP, subtitle);
    }
    for track in &file.tracks {
        let count = file
            .blocks
            .iter()
            .filter(|b| b.track == track.number)
            .count();
        assert_eq!(count as u64, track.frames);
    }
}

fn segment_data(file: &GeneratedMkv) -> usize {
    find(&children(&file.data, 0, file.data.len()), SEGMENT).2
}

/// An element as (ID, start, data start, end).
type El = (u32, usize, usize, usize);

/// The `SeekID` and `SeekPosition` children of the first `SeekHead`'s Cues entry.
fn cues_seek(file: &GeneratedMkv) -> (El, El) {
    let seek_head = find(&top(file), SEEK_HEAD);
    children(&file.data, seek_head.2, seek_head.3)
        .into_iter()
        .filter(|c| c.0 == SEEK)
        .map(|seek| {
            let fields = children(&file.data, seek.2, seek.3);
            (find(&fields, SEEK_ID), find(&fields, SEEK_POSITION))
        })
        .find(|(id, _)| file.data[id.2..id.3] == CUES.to_be_bytes())
        .unwrap()
}

/// Sets the Segment's 8-byte size so the Segment runs to the end of `data`.
fn segment_to_end(data: &mut [u8], segment_data: usize) {
    let size = (data.len() - segment_data) as u64 | (1 << 56);
    data[segment_data - 8..segment_data].copy_from_slice(&size.to_be_bytes());
}

// A test-local EBML writer for hand-built files.

fn el(id: u32, body: &[u8]) -> Vec<u8> {
    let skip = (id.leading_zeros() / 8) as usize;
    let mut out = id.to_be_bytes()[skip..].to_vec();
    let len = body.len() as u64;
    if len < 127 {
        out.push(0x80 | u8::try_from(len).unwrap());
    } else {
        out.extend_from_slice(&(len | (1 << 56)).to_be_bytes());
    }
    out.extend_from_slice(body);
    out
}

fn el8(id: u32, size: u64) -> Vec<u8> {
    let mut out = id.to_be_bytes().to_vec();
    out.extend_from_slice(&(size | (1 << 56)).to_be_bytes());
    out
}

fn uint_el(id: u32, value: u64) -> Vec<u8> {
    let skip = ((value.leading_zeros() / 8) as usize).min(7);
    el(id, &value.to_be_bytes()[skip..])
}

fn uint8_el(id: u32, value: u64) -> Vec<u8> {
    el(id, &value.to_be_bytes())
}

fn str_el(id: u32, value: &str) -> Vec<u8> {
    el(id, value.as_bytes())
}

fn ebml_header() -> Vec<u8> {
    el(EBML, &str_el(DOC_TYPE, "matroska"))
}

fn entry(number: u64, uid: u64, track_type: u64) -> Vec<u8> {
    el(
        TRACK_ENTRY,
        &[
            uint_el(TRACK_NUMBER, number),
            uint_el(TRACK_UID, uid),
            uint_el(TRACK_TYPE, track_type),
            str_el(CODEC_ID, "S_TEXT/UTF8"),
        ]
        .concat(),
    )
}

/// A Tag targeting `uids` with one `NUMBER_OF_FRAMES` value.
fn frames_tag(uids: &[u64], value: &str) -> Vec<u8> {
    let mut targets = uint_el(TARGET_TYPE_VALUE, 50);
    for &uid in uids {
        targets.extend(uint_el(TAG_TRACK_UID, uid));
    }
    el(
        TAG,
        &[
            el(TARGETS, &targets),
            el(
                SIMPLE_TAG,
                &[
                    str_el(TAG_NAME, "NUMBER_OF_FRAMES"),
                    str_el(TAG_STRING, value),
                ]
                .concat(),
            ),
        ]
        .concat(),
    )
}

#[test]
fn empty_flag_default_reads_as_its_default() {
    let mut file = small().generate();
    let tracks = find(&top(&file), TRACKS);
    let entries: Vec<_> = children(&file.data, tracks.2, tracks.3)
        .into_iter()
        .filter(|c| c.0 == TRACK_ENTRY)
        .collect();
    // Track 5: a subtitle written with FlagDefault 0.
    let entry = entries[4];
    let flag = find(&children(&file.data, entry.2, entry.3), FLAG_DEFAULT);
    assert_eq!(file.data[flag.1..flag.3], [0x88, 0x81, 0x00]);
    // The same 3 bytes, now an empty FlagDefault with a 2-byte size.
    file.data[flag.1..flag.3].copy_from_slice(&[0x88, 0x40, 0x00]);

    let mut expected = read_ok(&small().generate()).0;
    assert!(!expected.tracks[4].default);
    expected.tracks[4].default = true;
    assert_eq!(read_ok(&file).0, expected);
}

#[test]
fn seekhead_listed_by_another_seekhead_is_followed() {
    let mut file = small().generate();
    let expected = read_ok(&file).0;
    let segment_data = segment_data(&file);
    let (id, position) = cues_seek(&file);
    let cues_at = file.cues.start - segment_data as u64;
    let second_at = file.data.len() - segment_data;

    file.data[id.2..id.3].copy_from_slice(&SEEK_HEAD.to_be_bytes());
    file.data[position.2..position.3].copy_from_slice(&(second_at as u64).to_be_bytes());
    let seek = [
        el(SEEK_ID, &CUES.to_be_bytes()),
        uint8_el(SEEK_POSITION, cues_at),
    ]
    .concat();
    file.data.extend(el(SEEK_HEAD, &el(SEEK, &seek)));
    segment_to_end(&mut file.data, segment_data);

    let mut read = read_ok(&file).0;
    // The first SeekHead names the second, which names the Cues; each Seek is recorded.
    let seeks: Vec<_> = read.seeks.iter().map(|s| (s.id, s.target)).collect();
    assert!(seeks.contains(&(SEEK_HEAD, (segment_data + second_at) as u64)));
    assert_eq!(seeks.last(), Some(&(CUES, file.cues.start)));
    read.seeks.clone_from(&expected.seeks);
    assert_eq!(read, expected);
}

#[test]
fn seekhead_listing_itself_is_read_once() {
    let mut file = small().generate();
    let segment_data = segment_data(&file);
    assert_eq!(top(&file)[0].0, SEEK_HEAD);
    assert_eq!(top(&file)[0].1, segment_data);
    let (id, position) = cues_seek(&file);
    file.data[id.2..id.3].copy_from_slice(&SEEK_HEAD.to_be_bytes());
    file.data[position.2..position.3].copy_from_slice(&0u64.to_be_bytes());

    let (mkv, log) = read(&file.data);
    let mkv = mkv.unwrap();
    assert_eq!(mkv.cues, None);
    let mut unique = log.clone();
    unique.sort_unstable_by_key(|r| (r.start, r.end));
    unique.dedup();
    assert_eq!(
        unique.len(),
        log.len(),
        "a range was asked for twice: {log:?}"
    );
}

#[test]
fn no_seekhead_reads_tracks_only() {
    let mut file = small().generate();
    let seek_head = find(&top(&file), SEEK_HEAD);
    let len = seek_head.3 - seek_head.1;
    assert!((3..127).contains(&len));
    let mut void = vec![VOID, 0x80 | u8::try_from(len - 2).unwrap()];
    void.resize(len, 0);
    file.data[seek_head.1..seek_head.3].copy_from_slice(&void);

    let mkv = read(&file.data).0.unwrap();
    assert_eq!(mkv.tracks, expected_tracks(&file));
    assert_eq!(mkv.cues, None);
    assert!(mkv.frames.is_empty());
}

#[test]
fn walk_reads_cues_and_tags_before_the_first_cluster() {
    let tracks = el(
        TRACKS,
        &[entry(1, 101, 1), entry(2, 102, 17), entry(3, 103, 17)].concat(),
    );
    let tags = el(
        TAGS,
        &[
            frames_tag(&[], "999"),
            frames_tag(&[0], "998"),
            frames_tag(&[101, 102], "997"),
            frames_tag(&[101], "10"),
            frames_tag(&[101], "11"),
            frames_tag(&[102], "many"),
            frames_tag(&[103], "30"),
        ]
        .concat(),
    );
    // CueClusterPosition is 8 bytes wide, so the Cues length does not depend on it.
    let cues = |cluster: u64| {
        el(
            CUES,
            &el(
                CUE_POINT,
                &[
                    uint_el(CUE_TIME, 0),
                    el(
                        CUE_TRACK_POSITIONS,
                        &[
                            uint_el(CUE_TRACK, 1),
                            uint8_el(CUE_CLUSTER_POSITION, cluster),
                            uint_el(CUE_RELATIVE_POSITION, 3),
                        ]
                        .concat(),
                    ),
                ]
                .concat(),
            ),
        )
    };
    let tracks_len = tracks.len();
    let cluster_rel = (tracks_len + cues(0).len() + tags.len()) as u64;
    let mut cluster_body = uint_el(TIMESTAMP, 0);
    cluster_body.extend(el(
        SIMPLE_BLOCK,
        &[[0x81, 0, 0, 0x80].as_slice(), &[7; 90]].concat(),
    ));
    let segment = [
        tracks,
        cues(cluster_rel),
        tags,
        el8(CLUSTER, cluster_body.len() as u64),
        cluster_body,
    ]
    .concat();
    let mut data = ebml_header();
    let segment_data = data.len() as u64 + 12;
    data.extend(el8(SEGMENT, segment.len() as u64));
    data.extend(segment);
    let cluster_at = segment_data + cluster_rel;
    // The Cues follow Tracks; their header is a 4-byte ID and a 1-byte size.
    let cues_at = segment_data + tracks_len as u64;
    let cues_len = cues(0).len() as u64;

    let (mkv, log) = read(&data);
    let mkv = mkv.unwrap();
    assert_eq!(mkv.tracks.len(), 3);
    let read_cues = mkv.cues.unwrap();
    assert_eq!(
        read_cues.element,
        ByteRange {
            start: cues_at,
            end: cues_at + cues_len,
        }
    );
    assert_eq!(read_cues.body, cues(cluster_rel)[5..]);
    assert_eq!(
        read_cues.points,
        vec![CuePoint {
            time: 0,
            positions: vec![CuePosition {
                track: 1,
                cluster_at,
                relative: Some(3),
            }],
            range: ByteRange {
                start: cues_at + 5,
                end: cues_at + cues_len,
            },
        }]
    );
    assert_eq!(mkv.frames, [(101, 10), (103, 30)].into());
    assert!(
        log.iter().all(|r| r.end <= cluster_at + CLUSTER_HEADER),
        "{log:?} reaches past the Cluster header at {cluster_at}"
    );
}

#[test]
fn body_over_the_read_cap_is_refused() {
    let mut head = ebml_header();
    head.extend(el8(SEGMENT, (1 << 56) - 1)); // unknown size
    head.extend(el(TRACKS, &entry(1, 101, 1)));
    head.extend(el8(CUES, 100_000_000));

    let mut reader = Reader::new(5_000_000_000);
    let (mut at, mut buf) = (0, Vec::new());
    let result = loop {
        match reader.next(at, &buf) {
            Ok(Step::Need(range)) => {
                assert!(range.len() <= 64_000_000, "{range:?}");
                at = range.start;
                buf = (range.start..range.end)
                    .map(|i| {
                        usize::try_from(i)
                            .ok()
                            .and_then(|i| head.get(i))
                            .copied()
                            .unwrap_or(0)
                    })
                    .collect();
            }
            other => break other,
        }
    };
    assert!(
        matches!(
            result,
            Err(Error::Corrupt {
                reason: "element body over the 64 MB read cap",
                ..
            })
        ),
        "{result:?}"
    );
}

/// An unknown-size Segment with Tracks and one Cluster whose header is 5 bytes (a 4-byte
/// ID and a 1-byte size), and the Cluster's absolute offset.
fn short_cluster_file() -> (Vec<u8>, u64) {
    let mut data = ebml_header();
    data.extend(el8(SEGMENT, (1 << 56) - 1)); // unknown size
    data.extend(el(TRACKS, &entry(1, 101, 1)));
    let cluster_at = data.len() as u64;
    let mut cluster_body = uint_el(TIMESTAMP, 0);
    cluster_body.extend(el(
        SIMPLE_BLOCK,
        &[[0x81, 0, 0, 0x80].as_slice(), &[7; 40]].concat(),
    ));
    data.extend(el(CLUSTER, &cluster_body));
    (data, cluster_at)
}

#[test]
fn a_short_cluster_header_is_read_without_its_body() {
    let (data, cluster_at) = short_cluster_file();
    let (mkv, log) = read(&data);
    assert_eq!(mkv.unwrap().tracks.len(), 1);
    assert!(
        log.iter().all(|r| r.end <= cluster_at + 5),
        "{log:?} reaches past the 5-byte Cluster header at {cluster_at}"
    );
}

#[test]
fn a_cut_shown_by_the_first_cluster_header_is_truncated() {
    let (data, _) = short_cluster_file();
    let (result, _) = read(&data[..data.len() - 20]);
    assert!(matches!(result, Err(Error::Truncated { .. })), "{result:?}");
}

#[test]
fn frame_counts_come_from_every_tags_element() {
    let seek_head = |tags_at: u64| {
        el(
            SEEK_HEAD,
            &el(
                SEEK,
                &[
                    el(SEEK_ID, &TAGS.to_be_bytes()),
                    uint8_el(SEEK_POSITION, tags_at),
                ]
                .concat(),
            ),
        )
    };
    let tracks = el(
        TRACKS,
        &[entry(1, 101, 1), entry(2, 102, 17), entry(3, 103, 17)].concat(),
    );
    // Head Tags: one count and one descriptive tag.
    let title = el(
        TAG,
        &[
            el(TARGETS, &uint_el(TAG_TRACK_UID, 103)),
            el(
                SIMPLE_TAG,
                &[str_el(TAG_NAME, "TITLE"), str_el(TAG_STRING, "made up")].concat(),
            ),
        ]
        .concat(),
    );
    let head_tags = el(TAGS, &[frames_tag(&[102], "20"), title].concat());
    let mut cluster_body = uint_el(TIMESTAMP, 0);
    cluster_body.extend(el(
        SIMPLE_BLOCK,
        &[[0x81, 0, 0, 0x80].as_slice(), &[7; 40]].concat(),
    ));
    let cluster = el(CLUSTER, &cluster_body);
    // The SeekHead indexes the second Tags, after the Cluster; it repeats 102's count.
    let late_tags = el(
        TAGS,
        &[frames_tag(&[101], "10"), frames_tag(&[102], "21")].concat(),
    );
    let late_at = (seek_head(0).len() + tracks.len() + head_tags.len() + cluster.len()) as u64;

    let mut data = ebml_header();
    data.extend(el8(SEGMENT, (1 << 56) - 1)); // unknown size
    for part in [seek_head(late_at), tracks, head_tags, cluster, late_tags] {
        data.extend(part);
    }
    let (mkv, _) = read(&data);
    assert_eq!(mkv.unwrap().frames, [(101, 10), (102, 20)].into());
}
