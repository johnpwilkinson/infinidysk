//! The Matroska reader against generated files whose content is recorded.
#![allow(clippy::unwrap_used)] // Test helpers outside `#[test]` fns; panics are the assertions.

use std::ops::Range;

use infinidysk_core::ByteRange;
use infinidysk_core::mkv::{Error, Mkv, Reader, Step, Track, TrackKind};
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
    let mut read_cues: Vec<_> = mkv
        .cues
        .as_ref()
        .unwrap()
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
    for point in mkv.cues.as_ref().unwrap() {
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
    // One 12-byte read of the first Cluster header and nothing else of the clusters.
    let cluster_reads: Vec<_> = log
        .iter()
        .filter(|r| r.end > file.clusters.start && r.start < file.clusters.end)
        .collect();
    assert_eq!(
        cluster_reads,
        [&ByteRange {
            start: file.clusters.start,
            end: file.clusters.start + CLUSTER_HEADER
        }]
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

    for cut in [file.cues.start + 20, file.clusters.start + 100] {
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
    let segment_data = find(&children(&file.data, 0, file.data.len()), SEGMENT).2;
    let seek_head = find(&top(&file), SEEK_HEAD);
    let cues_seek = children(&file.data, seek_head.2, seek_head.3)
        .into_iter()
        .filter(|c| c.0 == SEEK)
        .find(|seek| {
            let id = find(&children(&file.data, seek.2, seek.3), SEEK_ID);
            file.data[id.2..id.3] == CUES.to_be_bytes()
        })
        .unwrap();
    let position = find(
        &children(&file.data, cues_seek.2, cues_seek.3),
        SEEK_POSITION,
    );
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
fn byte_flips_in_head_and_cues_never_panic() {
    let file = small().generate();
    for range in [&file.head, &file.cues] {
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
