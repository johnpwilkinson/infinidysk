//! A deterministic Matroska file laid out the way mkvmerge writes one: EBML header,
//! Segment, `SeekHead`, Void, Info, Tracks, Clusters, Cues, Tags. One video track, one
//! audio track and any number of subtitle tracks (`SubRip` unless a track says otherwise).
//! Block payloads are seeded bytes, or made-up text lines for subtitles when asked, not
//! media: the file is for reading its structure, not for playing.
//!
//! [`GeneratedMkv`] records every track and block written, so tests can compare a
//! reader's view of the file with what is really in it.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::ops::Range;

const EBML: u32 = 0x1A45_DFA3;
const EBML_VERSION: u32 = 0x4286;
const EBML_READ_VERSION: u32 = 0x42F7;
const EBML_MAX_ID_LENGTH: u32 = 0x42F2;
const EBML_MAX_SIZE_LENGTH: u32 = 0x42F3;
const DOC_TYPE: u32 = 0x4282;
const DOC_TYPE_VERSION: u32 = 0x4287;
const DOC_TYPE_READ_VERSION: u32 = 0x4285;
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const VOID: u32 = 0xEC;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const DURATION: u32 = 0x4489;
const MUXING_APP: u32 = 0x4D80;
const WRITING_APP: u32 = 0x5741;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_UID: u32 = 0x73C5;
const TRACK_TYPE: u32 = 0x83;
const FLAG_DEFAULT: u32 = 0x88;
const FLAG_FORCED: u32 = 0x55AA;
const FLAG_HEARING_IMPAIRED: u32 = 0x55AB;
const CONTENT_ENCODINGS: u32 = 0x6D80;
const CONTENT_ENCODING: u32 = 0x6240;
const CONTENT_COMPRESSION: u32 = 0x5034;
const CONTENT_COMP_ALGO: u32 = 0x4254;
const FLAG_LACING: u32 = 0x9C;
const DEFAULT_DURATION: u32 = 0x23_E383;
const CODEC_ID: u32 = 0x86;
const LANGUAGE: u32 = 0x22_B59C;
const LANGUAGE_BCP47: u32 = 0x22_B59D;
const VIDEO: u32 = 0xE0;
const PIXEL_WIDTH: u32 = 0xB0;
const PIXEL_HEIGHT: u32 = 0xBA;
const AUDIO: u32 = 0xE1;
const SAMPLING_FREQUENCY: u32 = 0xB5;
const CHANNELS: u32 = 0x9F;
const CLUSTER: u32 = 0x1F43_B675;
const TIMESTAMP: u32 = 0xE7;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const BLOCK_DURATION: u32 = 0x9B;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TIME: u32 = 0xB3;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_TRACK: u32 = 0xF7;
const CUE_CLUSTER_POSITION: u32 = 0xF1;
const CUE_RELATIVE_POSITION: u32 = 0xF0;
const CUE_DURATION: u32 = 0xB2;
const TAGS: u32 = 0x1254_C367;
const TAG: u32 = 0x7373;
const TARGETS: u32 = 0x63C0;
const TAG_TRACK_UID: u32 = 0x63C5;
const SIMPLE_TAG: u32 = 0x67C8;
const TAG_NAME: u32 = 0x45A3;
const TAG_LANGUAGE: u32 = 0x447A;
const TAG_DEFAULT: u32 = 0x4484;
const TAG_STRING: u32 = 0x4487;

/// Matroska `TrackType` values.
pub const TRACK_VIDEO: u64 = 1;
pub const TRACK_AUDIO: u64 = 2;
pub const TRACK_SUBTITLE: u64 = 17;

/// Length of every Cluster header unless [`MkvSpec::cluster_size_widths`] says otherwise:
/// a 4-byte ID and an 8-byte size.
pub const CLUSTER_HEADER: u64 = 12;

const APP: &str = "infinidysk-testkit";
/// Milliseconds per Cluster.
const CLUSTER_MS: u64 = 2000;
/// Video frames and audio blocks per Cluster, one every 200 ms.
const FRAMES_PER_CLUSTER: u64 = 10;

/// What to generate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MkvSpec {
    pub seed: u64,
    /// At least one is written.
    pub clusters: usize,
    /// Subtitle tracks, numbered from 3 in this order.
    pub subtitles: Vec<SubtitleSpec>,
    /// Cue every subtitle block, as well as each video keyframe.
    pub cue_subtitles: bool,
    /// Write mkvmerge's statistics tags (`NUMBER_OF_FRAMES` and the rest) in Tags.
    pub statistics: bool,
    /// Subtitle payloads are made-up UTF-8 text lines, some of two lines, instead of
    /// seeded bytes.
    pub text_subtitles: bool,
    /// Indexes of clusters whose subtitle blocks the Cues leave out; Tags still count them.
    pub uncued_subtitle_clusters: Vec<usize>,
    /// `TimestampScale` in ns; [`DEFAULT_TIMESTAMP_SCALE`] (1 ms) unless set. Cluster and
    /// block times and durations are written in its units, rounded down. A Cluster's 2 s
    /// must fit a block's i16 time: at least 61,036 ns.
    pub timestamp_scale: u64,
    /// Byte widths of the Cluster sizes, used in turn from the first Cluster: 1, 2, 4 or
    /// 8. A width too small for a Cluster gives it 8, as does an empty list.
    pub cluster_size_widths: Vec<usize>,
}

/// mkvmerge's `TimestampScale`: 1 ms.
pub const DEFAULT_TIMESTAMP_SCALE: u64 = 1_000_000;

/// One subtitle track. `None` leaves that language element out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleSpec {
    /// Matroska `Language` (ISO 639-2), e.g. `eng`.
    pub language: Option<String>,
    /// `LanguageBCP47`, e.g. `en`.
    pub bcp47: Option<String>,
    pub forced: bool,
    /// `CodecID`, `S_TEXT/UTF8` unless set.
    pub codec: String,
    /// Writes `FlagHearingImpaired` = 1.
    pub hearing_impaired: bool,
    /// Writes `ContentEncodings`: one zlib `ContentCompression`. The blocks stay plain.
    pub encoded: bool,
}

/// The codec every subtitle track gets unless [`SubtitleSpec::codec`] says otherwise.
const SUBRIP: &str = "S_TEXT/UTF8";

impl SubtitleSpec {
    #[must_use]
    pub fn new(language: Option<&str>, bcp47: Option<&str>, forced: bool) -> Self {
        Self {
            language: language.map(str::to_owned),
            bcp47: bcp47.map(str::to_owned),
            forced,
            codec: SUBRIP.to_owned(),
            hearing_impaired: false,
            encoded: false,
        }
    }

    /// The track's `CodecID`, e.g. `S_HDMV/PGS`.
    #[must_use]
    pub fn codec(mut self, codec: &str) -> Self {
        codec.clone_into(&mut self.codec);
        self
    }

    /// Marks the track as for the hearing impaired.
    #[must_use]
    pub const fn hearing_impaired(mut self) -> Self {
        self.hearing_impaired = true;
        self
    }

    /// Gives the track's `TrackEntry` a `ContentEncodings` with one zlib compression.
    #[must_use]
    pub const fn encoded(mut self) -> Self {
        self.encoded = true;
        self
    }
}

/// Matroska and BCP 47 codes for the subtitles after the English ones.
const OTHER_LANGUAGES: &[(&str, &str)] = &[
    ("ger", "de"),
    ("fre", "fr"),
    ("spa", "es"),
    ("ita", "it"),
    ("por", "pt-BR"),
    ("dut", "nl"),
    ("swe", "sv"),
    ("dan", "da"),
    ("fin", "fi"),
    ("nor", "nb"),
    ("pol", "pl"),
    ("cze", "cs"),
    ("hun", "hu"),
    ("gre", "el"),
    ("tur", "tr"),
    ("rus", "ru"),
    ("ukr", "uk"),
    ("ara", "ar"),
    ("heb", "he"),
    ("hin", "hi"),
    ("tha", "th"),
    ("vie", "vi"),
    ("ind", "id"),
    ("may", "ms"),
    ("chi", "zh-Hans"),
    ("chi", "zh-Hant"),
    ("jpn", "ja"),
    ("kor", "ko"),
    ("rum", "ro"),
    ("bul", "bg"),
    ("hrv", "hr"),
    ("slv", "sl"),
];

impl MkvSpec {
    /// The SRT tests' file: `subtitles` as text tracks over 30 clusters, seed 1025, every
    /// subtitle block cued, statistics tags written.
    #[must_use]
    pub fn text_subtitles(subtitles: Vec<SubtitleSpec>) -> Self {
        Self {
            clusters: 30,
            subtitles,
            text_subtitles: true,
            ..Self::many_subtitles(0, 1025)
        }
    }

    /// `count` subtitle tracks over 6 clusters, every subtitle block cued, statistics
    /// tags written: English first, then a forced English track, then other languages.
    /// Every track carries both language elements, as mkvmerge writes them.
    #[must_use]
    pub fn many_subtitles(count: usize, seed: u64) -> Self {
        let subtitles = (0..count)
            .map(|i| match i {
                0 => SubtitleSpec::new(Some("eng"), Some("en"), false),
                1 => SubtitleSpec::new(Some("eng"), Some("en"), true),
                _ => {
                    let (language, bcp47) = OTHER_LANGUAGES[(i - 2) % OTHER_LANGUAGES.len()];
                    SubtitleSpec::new(Some(language), Some(bcp47), false)
                }
            })
            .collect();
        Self {
            seed,
            clusters: 6,
            subtitles,
            cue_subtitles: true,
            statistics: true,
            text_subtitles: false,
            uncued_subtitle_clusters: Vec::new(),
            timestamp_scale: DEFAULT_TIMESTAMP_SCALE,
            cluster_size_widths: Vec::new(),
        }
    }

    /// Writes the file.
    #[must_use]
    pub fn generate(&self) -> GeneratedMkv {
        let mut rng = SplitMix64(self.seed);
        let mut tracks = self.tracks(&mut rng);
        let clusters = self.clusters.max(1);

        let ebml = ebml_header();
        let info = master(
            INFO,
            &[
                uint(TIMESTAMP_SCALE, self.timestamp_scale),
                string(MUXING_APP, APP),
                string(WRITING_APP, APP),
                float(
                    DURATION,
                    f64::from(
                        u32::try_from(self.units(clusters as u64 * CLUSTER_MS)).unwrap_or(u32::MAX),
                    ),
                ),
            ],
        );
        let entries: Vec<Vec<u8>> = tracks
            .iter()
            .map(|track| track_entry(track, self.encoded(track.number)))
            .collect();
        let tracks_element = master(TRACKS, &entries);
        let void = element(VOID, &[0; 64]);

        let mut seeks = vec![INFO, TRACKS, CUES];
        if self.statistics {
            seeks.push(TAGS);
        }
        // SeekPosition is always 8 bytes, so the SeekHead's length does not depend on
        // the positions it holds.
        let seek_len = seek_head(&seeks.iter().map(|&id| (id, 0)).collect::<Vec<_>>()).len();

        // Positions relative to the Segment data, as Matroska stores them.
        let info_at = (seek_len + void.len()) as u64;
        let tracks_at = info_at + info.len() as u64;
        let clusters_at = tracks_at + tracks_element.len() as u64;
        let segment_data = (ebml.len() + 12) as u64;
        // The entries end where Tracks ends, right after its header.
        let header_len = tracks_element.len() - entries.iter().map(Vec::len).sum::<usize>();
        let mut entry_at = segment_data + tracks_at + header_len as u64;
        for (track, entry) in tracks.iter_mut().zip(&entries) {
            track.entry = entry_at..entry_at + entry.len() as u64;
            entry_at = track.entry.end;
        }

        let mut cluster_bytes = Vec::new();
        let mut blocks = Vec::new();
        let mut frame_bytes: BTreeMap<u64, u64> = BTreeMap::new();
        for index in 0..clusters {
            let cluster_at = clusters_at + cluster_bytes.len() as u64;
            let (cluster, header, written) = self.cluster(index as u64, &tracks, &mut rng);
            for block in written {
                *frame_bytes.entry(block.record.track).or_default() += block.payload;
                let mut record = block.record;
                record.cluster_at = segment_data + cluster_at;
                record.at = record.cluster_at + header + record.relative;
                record.payload_start += record.at;
                record.payload_end += record.at;
                blocks.push(record);
            }
            cluster_bytes.extend_from_slice(&cluster);
        }
        for track in &mut tracks {
            track.frames = blocks.iter().filter(|b| b.track == track.number).count() as u64;
        }

        let cues_at = clusters_at + cluster_bytes.len() as u64;
        let cues = cues(&blocks, &tracks, segment_data);
        let tags_at = cues_at + cues.len() as u64;
        let tags = self
            .statistics
            .then(|| statistics(&tracks, &frame_bytes, clusters as u64 * CLUSTER_MS));

        let mut positions = vec![(INFO, info_at), (TRACKS, tracks_at), (CUES, cues_at)];
        if self.statistics {
            positions.push((TAGS, tags_at));
        }
        let seek_head = seek_head(&positions);
        debug_assert_eq!(seek_head.len(), seek_len, "fixed-width SeekPosition");

        let mut segment = Vec::new();
        for part in [
            &seek_head,
            &void,
            &info,
            &tracks_element,
            &cluster_bytes,
            &cues,
        ] {
            segment.extend_from_slice(part);
        }
        if let Some(tags) = &tags {
            segment.extend_from_slice(tags);
        }
        let mut data = ebml;
        data.extend_from_slice(&element8(SEGMENT, &segment));

        let first_cluster = segment_data + clusters_at;
        let cues_start = segment_data + cues_at;
        let cues_end = cues_start + cues.len() as u64;
        GeneratedMkv {
            tags: tags.map(|tags| cues_end..cues_end + tags.len() as u64),
            data,
            tracks,
            blocks,
            head: 0..first_cluster,
            clusters: first_cluster..cues_start,
            cues: cues_start..cues_end,
            timestamp_scale: self.timestamp_scale,
        }
    }

    fn tracks(&self, rng: &mut SplitMix64) -> Vec<TrackRecord> {
        let mut tracks = vec![
            TrackRecord {
                number: 1,
                uid: 0,
                track_type: TRACK_VIDEO,
                codec: "V_MPEGH/ISO/HEVC".to_owned(),
                language: None,
                bcp47: None,
                forced: false,
                hearing_impaired: false,
                default: true,
                frames: 0,
                entry: 0..0,
            },
            TrackRecord {
                number: 2,
                uid: 0,
                track_type: TRACK_AUDIO,
                codec: "A_EAC3".to_owned(),
                language: Some("eng".to_owned()),
                bcp47: Some("en".to_owned()),
                forced: false,
                hearing_impaired: false,
                default: true,
                frames: 0,
                entry: 0..0,
            },
        ];
        for (index, subtitle) in self.subtitles.iter().enumerate() {
            tracks.push(TrackRecord {
                number: index as u64 + 3,
                uid: 0,
                track_type: TRACK_SUBTITLE,
                codec: subtitle.codec.clone(),
                language: subtitle.language.clone(),
                bcp47: subtitle.bcp47.clone(),
                forced: subtitle.forced,
                hearing_impaired: subtitle.hearing_impaired,
                default: index == 0,
                frames: 0,
                entry: 0..0,
            });
        }
        for i in 0..tracks.len() {
            let uid = loop {
                let uid = rng.next_u64();
                if uid != 0 && !tracks.iter().any(|t| t.uid == uid) {
                    break uid;
                }
            };
            tracks[i].uid = uid;
        }
        tracks
    }

    /// Whether track `number`'s entry gets a `ContentEncodings`: subtitle tracks are
    /// numbered from 3 in [`Self::subtitles`] order.
    fn encoded(&self, number: u64) -> bool {
        number
            .checked_sub(3)
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|i| self.subtitles.get(i))
            .is_some_and(|subtitle| subtitle.encoded)
    }

    /// `ms` in timestamp units, rounded down.
    fn units(&self, ms: u64) -> u64 {
        ms * DEFAULT_TIMESTAMP_SCALE / self.timestamp_scale.max(1)
    }

    /// One Cluster element, its header length, and the blocks in it with their offsets
    /// from its data start.
    fn cluster(
        &self,
        index: u64,
        tracks: &[TrackRecord],
        rng: &mut SplitMix64,
    ) -> (Vec<u8>, u64, Vec<Written>) {
        // (time in the cluster, track, keyframe, subtitle duration)
        let mut events: Vec<(u64, u64, bool, Option<u64>)> = Vec::new();
        for frame in 0..FRAMES_PER_CLUSTER {
            events.push((frame * 200, 1, frame == 0, None));
            events.push((frame * 200 + 100, 2, true, None));
        }
        for track in tracks.iter().filter(|t| t.track_type == TRACK_SUBTITLE) {
            if index == 0 || rng.below(2) == 0 {
                let time = rng.below(CLUSTER_MS - 100);
                events.push((time, track.number, true, Some(1000 + rng.below(2000))));
            }
        }
        events.sort_by_key(|&(time, track, ..)| (time, track));

        let timestamp = self.units(index * CLUSTER_MS);
        let mut body = uint(TIMESTAMP, timestamp);
        let mut written = Vec::new();
        let uncued = self
            .uncued_subtitle_clusters
            .iter()
            .any(|&i| i as u64 == index);
        for (time, track, keyframe, duration) in events {
            let time = self.units(index * CLUSTER_MS + time) - timestamp;
            let duration = duration.map(|ms| self.units(ms));
            let len = match track {
                1 => 100 + rng.below(200),
                2 => 50 + rng.below(50),
                _ => 10 + rng.below(40),
            };
            let payload = if duration.is_some() && self.text_subtitles {
                text(rng)
            } else {
                rng.bytes(len)
            };
            let relative = body.len() as u64;
            let cued =
                (track == 1 && keyframe) || (duration.is_some() && self.cue_subtitles && !uncued);
            let (bytes, after) = match duration {
                None => {
                    let flags = if keyframe { 0x80 } else { 0x00 };
                    (
                        element(SIMPLE_BLOCK, &block(track, time, flags, &payload)),
                        0,
                    )
                }
                Some(duration) => {
                    let duration = uint(BLOCK_DURATION, duration);
                    let after = duration.len();
                    (
                        master(
                            BLOCK_GROUP,
                            &[
                                element(BLOCK, &block(track, time, 0x00, &payload)),
                                duration,
                            ],
                        ),
                        after,
                    )
                }
            };
            let payload_end = (bytes.len() - after) as u64;
            written.push(Written {
                record: BlockRecord {
                    track,
                    time: timestamp + time,
                    cluster_at: 0,
                    relative,
                    at: 0,
                    cued,
                    duration,
                    len: bytes.len() as u64,
                    payload_start: payload_end - payload.len() as u64,
                    payload_end,
                },
                payload: payload.len() as u64,
            });
            body.extend(bytes);
        }
        let width = if self.cluster_size_widths.is_empty() {
            8
        } else {
            let at = usize::try_from(index).unwrap_or_default() % self.cluster_size_widths.len();
            self.cluster_size_widths[at]
        };
        let mut cluster = id_bytes(CLUSTER);
        cluster.extend(
            sized(body.len() as u64, width).unwrap_or_else(|| size8(body.len() as u64).to_vec()),
        );
        let header = cluster.len() as u64;
        cluster.extend(body);
        (cluster, header, written)
    }
}

/// Made-up words for subtitle text.
const WORDS: &[&str] = &[
    "the", "harbor", "lights", "were", "late", "again", "we", "should", "go", "now", "quiet",
    "please", "who", "left", "this", "door", "open", "seven", "minutes", "north", "bridge", "keep",
    "walking", "it", "is", "fine", "listen",
];

/// One subtitle's text: one or two lines of a few words, UTF-8.
fn text(rng: &mut SplitMix64) -> Vec<u8> {
    let lines = 1 + rng.below(2);
    let mut out = String::new();
    for line in 0..lines {
        if line > 0 {
            out.push('\n');
        }
        let words = 2 + rng.below(5);
        for word in 0..words {
            if word > 0 {
                out.push(' ');
            }
            let at = usize::try_from(rng.below(WORDS.len() as u64)).unwrap_or_default();
            out.push_str(WORDS[at]);
        }
    }
    out.into_bytes()
}

/// A generated file and the record of what is in it. Offsets are absolute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedMkv {
    pub data: Vec<u8>,
    pub tracks: Vec<TrackRecord>,
    /// Every block, in file order.
    pub blocks: Vec<BlockRecord>,
    /// EBML header, Segment header, `SeekHead`, Void, Info and Tracks: up to the first Cluster.
    pub head: Range<u64>,
    /// Every Cluster.
    pub clusters: Range<u64>,
    /// The Cues element.
    pub cues: Range<u64>,
    /// The Tags element, written only with statistics.
    pub tags: Option<Range<u64>>,
    /// `TimestampScale` in ns, the unit of block times and durations.
    pub timestamp_scale: u64,
}

/// Bytes an SRT reader reads past the last place a block can start (behind a 12-byte
/// Cluster header): `BLOCK_PROBE` of `infinidysk_core::subtitle`.
const SRT_BLOCK_PROBE: u64 = 512;

impl GeneratedMkv {
    /// What the head, Tags and Cues reads may touch: up to the end of the first Cluster's
    /// header (the Matroska reader stops there), the Tags and the Cues.
    #[must_use]
    pub fn index_reads(&self) -> Vec<Range<u64>> {
        let mut ranges = vec![0..self.clusters.start + CLUSTER_HEADER, self.cues.clone()];
        ranges.extend(self.tags.clone());
        ranges
    }

    /// Each block of `track` from 7 bytes before it to its end, or to
    /// [`SRT_BLOCK_PROBE`] bytes past the last place it could start (behind a 12-byte
    /// Cluster header) when that is further.
    #[must_use]
    pub fn block_windows(&self, track: u64) -> Vec<Range<u64>> {
        self.blocks
            .iter()
            .filter(|b| b.track == track)
            .map(|b| {
                b.at - 7
                    ..(b.at + b.len)
                        .max(b.cluster_at + CLUSTER_HEADER + b.relative + SRT_BLOCK_PROBE)
            })
            .collect()
    }

    /// The SRT the record gives for `track`: its blocks in time order, each from its time
    /// for its duration, with its frame as text.
    #[must_use]
    pub fn srt(&self, track: u64) -> String {
        let mut blocks: Vec<_> = self.blocks.iter().filter(|b| b.track == track).collect();
        blocks.sort_by_key(|b| (b.time, b.at));
        // Block times are in timestamp units; the SRT counts ms.
        let in_ms = |units: u64| units * self.timestamp_scale / DEFAULT_TIMESTAMP_SCALE;
        let mut srt = String::new();
        for (n, block) in blocks.iter().enumerate() {
            let at = |offset: u64| usize::try_from(offset).unwrap_or(usize::MAX);
            let frame = self
                .data
                .get(at(block.payload_start)..at(block.payload_end))
                .unwrap_or_default();
            let end = block.time + block.duration.unwrap_or_default();
            let _ = write!(
                srt,
                "{}\n{} --> {}\n{}\n\n",
                n + 1,
                srt_time(in_ms(block.time)),
                srt_time(in_ms(end)),
                String::from_utf8_lossy(frame)
            );
        }
        srt
    }
}

/// `ms` as SRT writes it: `HH:MM:SS,mmm`.
fn srt_time(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// One track as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackRecord {
    pub number: u64,
    pub uid: u64,
    /// Matroska `TrackType`: [`TRACK_VIDEO`], [`TRACK_AUDIO`] or [`TRACK_SUBTITLE`].
    pub track_type: u64,
    pub codec: String,
    /// The `Language` element, if written.
    pub language: Option<String>,
    /// The `LanguageBCP47` element, if written.
    pub bcp47: Option<String>,
    pub forced: bool,
    /// `FlagHearingImpaired` written as 1.
    pub hearing_impaired: bool,
    pub default: bool,
    /// Blocks written for this track.
    pub frames: u64,
    /// Absolute range of the whole `TrackEntry` element, header included.
    pub entry: Range<u64>,
}

/// One block as written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRecord {
    pub track: u64,
    /// Absolute timestamp in timestamp units: ms at [`DEFAULT_TIMESTAMP_SCALE`].
    pub time: u64,
    /// Absolute offset of the Cluster that holds it.
    pub cluster_at: u64,
    /// Offset of the block's element from the Cluster's data start.
    pub relative: u64,
    /// Absolute offset of the block's element: a `SimpleBlock`, or a `BlockGroup` for subtitles.
    pub at: u64,
    /// Listed in Cues.
    pub cued: bool,
    /// `BlockDuration` in timestamp units: set for subtitle blocks, which are `BlockGroup`s.
    pub duration: Option<u64>,
    /// Length of the whole block element, header included.
    pub len: u64,
    /// Absolute start of the frame's bytes (the payload after the block header).
    pub payload_start: u64,
    /// Absolute end of the frame's bytes.
    pub payload_end: u64,
}

struct Written {
    record: BlockRecord,
    payload: u64,
}

fn ebml_header() -> Vec<u8> {
    master(
        EBML,
        &[
            uint(EBML_VERSION, 1),
            uint(EBML_READ_VERSION, 1),
            uint(EBML_MAX_ID_LENGTH, 4),
            uint(EBML_MAX_SIZE_LENGTH, 8),
            string(DOC_TYPE, "matroska"),
            uint(DOC_TYPE_VERSION, 4),
            uint(DOC_TYPE_READ_VERSION, 2),
        ],
    )
}

fn seek_head(positions: &[(u32, u64)]) -> Vec<u8> {
    master(
        SEEK_HEAD,
        &positions
            .iter()
            .map(|&(id, at)| {
                master(
                    SEEK,
                    &[element(SEEK_ID, &id_bytes(id)), uint8(SEEK_POSITION, at)],
                )
            })
            .collect::<Vec<_>>(),
    )
}

fn track_entry(track: &TrackRecord, encoded: bool) -> Vec<u8> {
    let mut children = vec![
        uint(TRACK_NUMBER, track.number),
        uint(TRACK_UID, track.uid),
        uint(TRACK_TYPE, track.track_type),
    ];
    // Video and audio leave FlagDefault to its default of 1.
    if track.track_type == TRACK_SUBTITLE {
        children.push(uint(FLAG_DEFAULT, u64::from(track.default)));
    }
    // FlagForced is left to its default of 0 unless set.
    if track.forced {
        children.push(uint(FLAG_FORCED, 1));
    }
    if track.hearing_impaired {
        children.push(uint(FLAG_HEARING_IMPAIRED, 1));
    }
    children.push(uint(FLAG_LACING, 0));
    children.push(string(CODEC_ID, &track.codec));
    if let Some(language) = &track.language {
        children.push(string(LANGUAGE, language));
    }
    if let Some(bcp47) = &track.bcp47 {
        children.push(string(LANGUAGE_BCP47, bcp47));
    }
    match track.track_type {
        TRACK_VIDEO => {
            children.push(uint(DEFAULT_DURATION, 40_000_000));
            children.push(master(
                VIDEO,
                &[uint(PIXEL_WIDTH, 3840), uint(PIXEL_HEIGHT, 2160)],
            ));
        }
        TRACK_AUDIO => {
            children.push(master(
                AUDIO,
                &[float(SAMPLING_FREQUENCY, 48_000.0), uint(CHANNELS, 6)],
            ));
        }
        _ => {}
    }
    if encoded {
        children.push(master(
            CONTENT_ENCODINGS,
            &[master(
                CONTENT_ENCODING,
                &[master(CONTENT_COMPRESSION, &[uint(CONTENT_COMP_ALGO, 0)])],
            )],
        ));
    }
    master(TRACK_ENTRY, &children)
}

/// A Block or `SimpleBlock` body: track number, timestamp relative to the cluster, flags,
/// frame.
fn block(track: u64, time: u64, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut body = vint(track);
    // Cluster-relative times stay below CLUSTER_MS at a scale of 61,036 ns or more, inside i16.
    body.extend_from_slice(&i16::try_from(time).unwrap_or(i16::MAX).to_be_bytes());
    body.push(flags);
    body.extend_from_slice(payload);
    body
}

/// Cues: one `CuePoint` per cued time, holding every block cued at that time.
fn cues(blocks: &[BlockRecord], tracks: &[TrackRecord], segment_data: u64) -> Vec<u8> {
    let mut points: BTreeMap<u64, Vec<Vec<u8>>> = BTreeMap::new();
    for block in blocks.iter().filter(|b| b.cued) {
        let subtitle = tracks
            .iter()
            .any(|t| t.number == block.track && t.track_type == TRACK_SUBTITLE);
        let mut children = vec![
            uint(CUE_TRACK, block.track),
            uint(CUE_CLUSTER_POSITION, block.cluster_at - segment_data),
            uint(CUE_RELATIVE_POSITION, block.relative),
        ];
        if subtitle {
            // mkvmerge writes CueDuration for subtitle cues; its value is not checked.
            children.push(uint(CUE_DURATION, 1000));
        }
        points
            .entry(block.time)
            .or_default()
            .push(master(CUE_TRACK_POSITIONS, &children));
    }
    master(
        CUES,
        &points
            .into_iter()
            .map(|(time, positions)| {
                let mut children = vec![uint(CUE_TIME, time)];
                children.extend(positions);
                master(CUE_POINT, &children)
            })
            .collect::<Vec<_>>(),
    )
}

/// mkvmerge's statistics tags, one Tag per track.
fn statistics(tracks: &[TrackRecord], bytes: &BTreeMap<u64, u64>, duration_ms: u64) -> Vec<u8> {
    let duration = format!(
        "{:02}:{:02}:{:02}.{:09}",
        duration_ms / 3_600_000,
        duration_ms / 60_000 % 60,
        duration_ms / 1000 % 60,
        duration_ms % 1000 * 1_000_000
    );
    let tags = tracks
        .iter()
        .map(|track| {
            let bytes = bytes.get(&track.number).copied().unwrap_or_default();
            let bps = bytes * 8000 / duration_ms.max(1);
            let values = [
                ("BPS", bps.to_string()),
                ("DURATION", duration.clone()),
                ("NUMBER_OF_FRAMES", track.frames.to_string()),
                ("NUMBER_OF_BYTES", bytes.to_string()),
                ("_STATISTICS_WRITING_APP", APP.to_owned()),
                (
                    "_STATISTICS_WRITING_DATE_UTC",
                    "2026-01-01 00:00:00".to_owned(),
                ),
                (
                    "_STATISTICS_TAGS",
                    "BPS DURATION NUMBER_OF_FRAMES NUMBER_OF_BYTES".to_owned(),
                ),
            ];
            let mut children = vec![master(TARGETS, &[uint(TAG_TRACK_UID, track.uid)])];
            children.extend(values.iter().map(|(name, value)| {
                master(
                    SIMPLE_TAG,
                    &[
                        string(TAG_NAME, name),
                        string(TAG_LANGUAGE, "eng"),
                        uint(TAG_DEFAULT, 1),
                        string(TAG_STRING, value),
                    ],
                )
            }));
            master(TAG, &children)
        })
        .collect::<Vec<_>>();
    master(TAGS, &tags)
}

fn id_bytes(id: u32) -> Vec<u8> {
    let skip = (id.leading_zeros() / 8) as usize;
    id.to_be_bytes()[skip..].to_vec()
}

/// The shortest EBML size for `n` (all-ones is reserved for "unknown").
fn vint(n: u64) -> Vec<u8> {
    for len in 1..8 {
        if n < (1 << (7 * len)) - 1 {
            return (n | (1 << (7 * len))).to_be_bytes()[8 - len..].to_vec();
        }
    }
    size8(n).to_vec()
}

/// `n` as an EBML size of `width` bytes, when it fits (all-ones is reserved).
fn sized(n: u64, width: usize) -> Option<Vec<u8>> {
    if !(1..=8).contains(&width) || n >= (1 << (7 * width)) - 1 {
        return None;
    }
    Some((n | (1u64 << (7 * width))).to_be_bytes()[8 - width..].to_vec())
}

/// An 8-byte EBML size, as mkvmerge writes for Segment and Cluster.
fn size8(n: u64) -> [u8; 8] {
    (n | (1 << 56)).to_be_bytes()
}

fn element(id: u32, body: &[u8]) -> Vec<u8> {
    let mut out = id_bytes(id);
    out.extend(vint(body.len() as u64));
    out.extend_from_slice(body);
    out
}

fn element8(id: u32, body: &[u8]) -> Vec<u8> {
    let mut out = id_bytes(id);
    out.extend_from_slice(&size8(body.len() as u64));
    out.extend_from_slice(body);
    out
}

fn master(id: u32, children: &[Vec<u8>]) -> Vec<u8> {
    element(id, &children.concat())
}

/// An unsigned integer in its shortest form (at least one byte).
fn uint(id: u32, value: u64) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let skip = ((value.leading_zeros() / 8) as usize).min(7);
    element(id, &bytes[skip..])
}

fn uint8(id: u32, value: u64) -> Vec<u8> {
    element(id, &value.to_be_bytes())
}

fn string(id: u32, value: &str) -> Vec<u8> {
    element(id, value.as_bytes())
}

fn float(id: u32, value: f64) -> Vec<u8> {
    element(id, &value.to_be_bytes())
}

/// The same generator as [`crate::Corpus`].
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n.max(1)
    }

    fn bytes(&mut self, len: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while (out.len() as u64) < len {
            out.extend_from_slice(&self.next_u64().to_le_bytes());
        }
        out.truncate(usize::try_from(len).unwrap_or(usize::MAX));
        out
    }
}
