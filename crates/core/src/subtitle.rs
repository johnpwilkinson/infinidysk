//! An English text subtitle track of a Matroska file, read from its own blocks as SRT.
//!
//! [`Reader`] reads what [`mkv::Reader`] reads (the head, Tags and Cues), picks the file's
//! English text subtitle track and reads only that track's blocks, where the Cues point.
//! It renders them as an SRT file. It does no I/O: it asks for byte ranges with
//! [`Step::Need`], and the caller passes their bytes back to [`Reader::next`].
//!
//! Besides the reads of [`mkv::Reader`], it asks for the candidate tracks' `TrackEntry`
//! elements and the `Info` element, both inside the head (usually read already), and for
//! each block one window from at most 7 bytes before the block to past its start, then
//! the rest of the block when the window ends inside it. A Cluster header is never read:
//! `CueRelativePosition` counts from the end of a header 5 to 12 bytes long, so each block
//! has 8 candidate starts. The header length is the one valid for every block of its
//! Cluster, or when several are, the one all decided Clusters share.
//!
//! The text is the block's frame; it starts at the cue's time and lasts the block's
//! `BlockDuration`. A file whose Cues do not locate every block of the track gets no SRT.

use std::collections::btree_map;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::ByteRange;
use crate::mkv::{self, Bad, CLUSTER, Mkv, Track, TrackKind, element_header, vint};

/// What [`srt_name`] puts in place of `.mkv`.
pub const SRT_SUFFIX: &str = ".en.srt";
const VIDEO_SUFFIX: &str = ".mkv";
const TEXT_CODEC: &str = "S_TEXT/UTF8";

const EBML: u32 = 0x1A45_DFA3;
const SEGMENT: u32 = 0x1853_8067;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const TRACK_ENTRY: u32 = 0xAE;
const FLAG_HEARING_IMPAIRED: u32 = 0x55AB;
const CONTENT_ENCODINGS: u32 = 0x6D80;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const BLOCK_DURATION: u32 = 0x9B;

/// Matroska's default: timestamps count milliseconds.
const DEFAULT_SCALE: u64 = 1_000_000;
const NS_PER_MS: u64 = 1_000_000;
/// The shortest Cluster header: a 4-byte ID and a 1-byte size.
const CLUSTER_HEADER_MIN: u64 = 5;
/// The longest Cluster header: a 4-byte ID and an 8-byte size.
const CLUSTER_HEADER_MAX: u64 = 12;
/// Places a block can start for one cue: one per Cluster header length.
const CANDIDATES: usize = 8;
/// Bytes read past the last place a block can start: room for its headers and, for
/// most cues, the whole block, so its article is not fetched again for the rest.
const BLOCK_PROBE: u64 = 512;
/// Room for any element header: a 4-byte ID and an 8-byte size.
const HEADER_PROBE: u64 = 12;
/// `Info` bodies larger than this are refused; real ones are a few hundred bytes.
const INFO_MAX: u64 = 1_000_000;
/// Subtitle blocks longer than this are refused, so a corrupt or false size cannot make
/// the read ask for gigabytes; real ones are under a kilobyte.
const BLOCK_MAX: u64 = 1_000_000;
/// The lacing bits of a block's flags.
const LACING: u8 = 0x06;

/// The name of the SRT file beside video `video`: its stem and [`SRT_SUFFIX`]. `None`
/// unless the name ends in `.mkv` (any case) after a non-empty stem.
#[must_use]
pub fn srt_name(video: &str) -> Option<String> {
    let cut = video.len().checked_sub(VIDEO_SUFFIX.len())?;
    let (stem, suffix) = (video.get(..cut)?, video.get(cut..)?);
    (!stem.is_empty() && suffix.eq_ignore_ascii_case(VIDEO_SUFFIX))
        .then(|| format!("{stem}{SRT_SUFFIX}"))
}

/// An SRT file made from one track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Srt {
    /// `TrackNumber` of the track read.
    pub track: u64,
    /// Entries written: blocks with text.
    pub entries: usize,
    /// The file, with `\n` line endings.
    pub text: String,
}

/// Why a file gets no SRT.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NoSrt {
    #[error("not a Matroska file: {0}")]
    NotMatroska(&'static str),
    #[error("the Matroska file could not be read: {0}")]
    Unreadable(mkv::Error),
    #[error("no English text subtitle track (S_TEXT/UTF8, language eng or en)")]
    NoEnglishText,
    #[error("two TrackEntries share track number {track}, so its blocks cannot be told apart")]
    DuplicateTrackNumber { track: u64 },
    #[error("subtitle track {track} is compressed or encrypted (ContentEncodings)")]
    Encoded { track: u64 },
    #[error("the file has no Cues, so the subtitle blocks cannot be found")]
    NoCues,
    #[error("a cue of track {track} has no CueRelativePosition, so its block cannot be found")]
    NoBlockPosition { track: u64 },
    #[error("track {track} has no NUMBER_OF_FRAMES tag, so its blocks cannot be counted")]
    NoFrameCount { track: u64 },
    #[error("the Cues locate {cues} blocks of track {track} but it has {frames} frames")]
    CuesMissBlocks {
        track: u64,
        cues: usize,
        frames: u64,
    },
    #[error("no Info element before the first Cluster, so the timestamp scale is unknown")]
    NoInfo,
    #[error("no block of the track where a cue of the Cluster at offset {cluster} points")]
    BlockNotFound { cluster: u64 },
    #[error("more than one block could be where a cue of the Cluster at offset {cluster} points")]
    AmbiguousBlock { cluster: u64 },
    #[error("the block at offset {offset} is laced")]
    Laced { offset: u64 },
    #[error("the block at offset {offset} has no BlockDuration")]
    NoDuration { offset: u64 },
    #[error("the subtitle track has no text")]
    NoText,
}

const fn corrupt(offset: u64, reason: &'static str) -> NoSrt {
    NoSrt::Unreadable(mkv::Error::Corrupt { offset, reason })
}

const fn truncated(offset: u64, reason: &'static str) -> NoSrt {
    NoSrt::Unreadable(mkv::Error::Truncated { offset, reason })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Call [`Reader::next`] again with the bytes of every one of these ranges, in any
    /// order. They are sorted and do not repeat.
    Need(Vec<ByteRange>),
    Done(Result<Srt, NoSrt>),
}

/// Makes the SRT of one Matroska file of a known size.
#[derive(Debug)]
pub struct Reader {
    file_size: u64,
    head: mkv::Reader,
    /// The range `head` asked for last; `None` before its first step.
    asked: Option<ByteRange>,
    /// Bytes passed in, by their start offset.
    have: BTreeMap<u64, Vec<u8>>,
    phase: Phase,
    /// Set once the head is read; dropped once the blocks are counted.
    mkv: Option<Mkv>,
    track: u64,
    /// `TimestampScale`, ns per timestamp unit.
    scale: u64,
    /// The track's blocks, in file order.
    blocks: Vec<Block>,
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    Head,
    Choose,
    Info(Walk),
    Locate,
    Read,
    Finished,
}

/// Where the walk to the `Info` element is.
#[derive(Debug, Clone, Copy)]
enum Walk {
    /// The header of a top-level element before the Segment.
    Top(u64),
    /// The header of a top-level element inside the Segment, whose data ends at `end`.
    Segment { at: u64, end: u64 },
    /// The `Info` body.
    Body(ByteRange),
}

/// One block of the chosen track, where the Cues say it is.
#[derive(Debug, Clone, Copy)]
struct Block {
    cluster_at: u64,
    /// `CueTime`, in timestamp units.
    time: u64,
    /// From 7 bytes before the latest place the block can start to [`BLOCK_PROBE`] bytes
    /// past it, cut at the end of the file.
    window: ByteRange,
    /// The whole block element once it is found.
    element: ByteRange,
}

impl Reader {
    #[must_use]
    pub fn new(file_size: u64) -> Self {
        Self {
            file_size,
            head: mkv::Reader::new(file_size),
            asked: None,
            have: BTreeMap::new(),
            phase: Phase::Head,
            mkv: None,
            track: 0,
            scale: DEFAULT_SCALE,
            blocks: Vec::new(),
        }
    }

    /// Continues with `read`: the bytes of the ranges the last [`Step::Need`] asked for,
    /// as `(start offset, bytes)`. The first call passes nothing.
    pub fn next(&mut self, read: &[(u64, Vec<u8>)]) -> Step {
        for (at, bytes) in read {
            match self.have.entry(*at) {
                btree_map::Entry::Occupied(kept) if kept.get().len() >= bytes.len() => {}
                btree_map::Entry::Occupied(mut kept) => {
                    kept.insert(bytes.clone());
                }
                btree_map::Entry::Vacant(slot) => {
                    slot.insert(bytes.clone());
                }
            }
        }
        match self.run() {
            Ok(Ok(srt)) => {
                self.phase = Phase::Finished;
                Step::Done(Ok(srt))
            }
            Ok(Err(mut need)) => {
                need.sort_by_key(|r| (r.start, r.end));
                need.dedup();
                Step::Need(need)
            }
            Err(no) => {
                self.phase = Phase::Finished;
                Step::Done(Err(no))
            }
        }
    }

    /// The SRT, or the ranges still needed.
    fn run(&mut self) -> Result<Result<Srt, Vec<ByteRange>>, NoSrt> {
        loop {
            let need = match self.phase {
                Phase::Finished => return Err(NoSrt::Unreadable(mkv::Error::Finished)),
                Phase::Head => self.read_head()?,
                Phase::Choose => self.choose()?,
                Phase::Info(walk) => self.info(walk)?,
                Phase::Locate => self.locate()?,
                Phase::Read => match self.read_blocks()? {
                    Ok(srt) => return Ok(Ok(srt)),
                    Err(need) => Some(need),
                },
            };
            if let Some(need) = need {
                return Ok(Err(need));
            }
        }
    }

    /// Runs [`mkv::Reader`] over the bytes passed in.
    fn read_head(&mut self) -> Result<Option<Vec<ByteRange>>, NoSrt> {
        loop {
            let step = match self.asked {
                None => self.head.next(0, &[]),
                Some(range) => {
                    let Some((at, bytes)) = covering(&self.have, range) else {
                        return Ok(Some(vec![range]));
                    };
                    self.head.next(at, bytes)
                }
            };
            match step {
                Ok(mkv::Step::Need(range)) => self.asked = Some(range),
                Ok(mkv::Step::Done(mkv)) => {
                    self.mkv = Some(mkv);
                    self.phase = Phase::Choose;
                    return Ok(None);
                }
                Err(mkv::Error::NotMatroska(why)) => return Err(NoSrt::NotMatroska(why)),
                Err(error) => return Err(NoSrt::Unreadable(error)),
            }
        }
    }

    /// Picks the track and counts its blocks against its frames.
    fn choose(&mut self) -> Result<Option<Vec<ByteRange>>, NoSrt> {
        let mkv = self
            .mkv
            .take()
            .ok_or(NoSrt::Unreadable(mkv::Error::Finished))?;
        let candidates: Vec<&Track> = mkv.tracks.iter().filter(|t| english_text(t)).collect();
        if candidates.is_empty() {
            return Err(NoSrt::NoEnglishText);
        }
        let missing: Vec<ByteRange> = candidates
            .iter()
            .map(|t| t.entry)
            .filter(|&entry| covering(&self.have, entry).is_none())
            .collect();
        if !missing.is_empty() {
            self.mkv = Some(mkv);
            return Ok(Some(missing));
        }
        let mut flags = Vec::with_capacity(candidates.len());
        for track in &candidates {
            let (at, bytes) = covering(&self.have, track.entry)
                .ok_or_else(|| corrupt(track.entry.start, "TrackEntry not read"))?;
            flags.push(entry_flags(
                slice(bytes, at, track.entry)?,
                track.entry.start,
            )?);
        }
        let plain = candidates
            .iter()
            .zip(&flags)
            .position(|(t, f)| !t.forced && !f.hearing_impaired);
        let index = plain.unwrap_or(0);
        let track = candidates[index];
        if flags[index].encoded {
            return Err(NoSrt::Encoded {
                track: track.number,
            });
        }
        if mkv
            .tracks
            .iter()
            .filter(|t| t.number == track.number)
            .count()
            > 1
        {
            return Err(NoSrt::DuplicateTrackNumber {
                track: track.number,
            });
        }
        self.track = track.number;
        self.blocks = located(&mkv, track, self.file_size)?;
        self.phase = Phase::Info(Walk::Top(0));
        Ok(None)
    }

    /// Walks the top-level elements to `Info` and reads its `TimestampScale`.
    fn info(&mut self, walk: Walk) -> Result<Option<Vec<ByteRange>>, NoSrt> {
        let mut walk = walk;
        loop {
            match walk {
                Walk::Top(at) => {
                    if at >= self.file_size {
                        return Err(truncated(at, "no Segment after the EBML header"));
                    }
                    let Some((id, data, size)) = self.header(at, self.file_size)? else {
                        self.phase = Phase::Info(walk);
                        return Ok(Some(vec![self.probe(at, self.file_size)]));
                    };
                    walk = if id == SEGMENT {
                        let end = size.map_or(self.file_size, |size| {
                            data.saturating_add(size).min(self.file_size)
                        });
                        Walk::Segment { at: data, end }
                    } else {
                        if at == 0 && id != EBML {
                            return Err(NoSrt::NotMatroska("no EBML header"));
                        }
                        Walk::Top(skip(at, data, size)?)
                    };
                }
                Walk::Segment { at, end } => {
                    if at >= end {
                        return Err(NoSrt::NoInfo);
                    }
                    let Some((id, data, size)) = self.header(at, end)? else {
                        self.phase = Phase::Info(walk);
                        return Ok(Some(vec![self.probe(at, end)]));
                    };
                    walk = match id {
                        CLUSTER => return Err(NoSrt::NoInfo),
                        INFO => {
                            let size = size.ok_or_else(|| corrupt(at, "Info of unknown size"))?;
                            if size > INFO_MAX {
                                return Err(corrupt(at, "Info over its 1 MB read cap"));
                            }
                            let body = ByteRange {
                                start: data,
                                end: data.saturating_add(size),
                            };
                            if body.end > end {
                                return Err(truncated(at, "Info runs past the Segment"));
                            }
                            Walk::Body(body)
                        }
                        _ => Walk::Segment {
                            at: skip(at, data, size)?,
                            end,
                        },
                    };
                }
                Walk::Body(body) => {
                    let Some((at, bytes)) = covering(&self.have, body) else {
                        self.phase = Phase::Info(walk);
                        return Ok(Some(vec![body]));
                    };
                    self.scale = timestamp_scale(slice(bytes, at, body)?, body.start)?;
                    // The head is done with; only block bytes come from here on.
                    self.have.clear();
                    self.phase = Phase::Locate;
                    return Ok(None);
                }
            }
        }
    }

    /// The element header at `at`, from the bytes passed in: ID, data start and size
    /// (`None`: unknown). `None` when more bytes are needed.
    fn header(&self, at: u64, end: u64) -> Result<Option<(u32, u64, Option<u64>)>, NoSrt> {
        let bytes = from(&self.have, at).unwrap_or_default();
        match element_header(bytes) {
            Ok((id, len, size)) => Ok(Some((id, at.saturating_add(len as u64), size))),
            Err(Bad::Short) if bytes.len() as u64 >= self.probe(at, end).len() => {
                Err(truncated(at, "the file ends inside an element header"))
            }
            Err(Bad::Short) => Ok(None),
            Err(Bad::Invalid(reason)) => Err(corrupt(at, reason)),
        }
    }

    /// The bytes that hold any header starting at `at`, cut at `end`.
    fn probe(&self, at: u64, end: u64) -> ByteRange {
        ByteRange {
            start: at,
            end: at.saturating_add(HEADER_PROBE).min(end).min(self.file_size),
        }
    }

    /// Finds each block among its candidate starts.
    fn locate(&mut self) -> Result<Option<Vec<ByteRange>>, NoSrt> {
        let missing: Vec<ByteRange> = self
            .blocks
            .iter()
            .map(|b| b.window)
            .filter(|&w| exact(&self.have, w).is_none())
            .collect();
        if !missing.is_empty() {
            return Ok(Some(missing));
        }
        // Each block's valid candidates, as a bit per Cluster header length.
        let mut found = Vec::with_capacity(self.blocks.len());
        for block in &self.blocks {
            let bytes = exact(&self.have, block.window).unwrap_or_default();
            let mut valid = Candidates::default();
            for k in 0..CANDIDATES {
                if let Some(len) = bytes.get(k..).and_then(|b| candidate(b, self.track)) {
                    valid.mask |= 1 << k;
                    valid.lens[k] = len;
                }
            }
            if valid.mask == 0 {
                return Err(NoSrt::BlockNotFound {
                    cluster: block.cluster_at,
                });
            }
            found.push(valid);
        }
        let headers = header_lengths(&self.blocks, &found);
        for (block, valid) in self.blocks.iter_mut().zip(&found) {
            let k = headers
                .get(&block.cluster_at)
                .copied()
                .ok_or(NoSrt::BlockNotFound {
                    cluster: block.cluster_at,
                })?
                .ok_or(NoSrt::AmbiguousBlock {
                    cluster: block.cluster_at,
                })?;
            block.element = element(block.window.start + k as u64, valid.lens[k], self.file_size)?;
        }
        self.phase = Phase::Read;
        Ok(None)
    }

    /// Reads each block whole and renders the SRT.
    fn read_blocks(&mut self) -> Result<Result<Srt, Vec<ByteRange>>, NoSrt> {
        let rest = |b: &Block| ByteRange {
            start: b.window.end,
            end: b.element.end,
        };
        let missing: Vec<ByteRange> = self
            .blocks
            .iter()
            .filter(|b| b.element.end > b.window.end)
            .map(rest)
            .filter(|&r| exact(&self.have, r).is_none())
            .collect();
        if !missing.is_empty() {
            return Ok(Err(missing));
        }
        let mut entries = Vec::with_capacity(self.blocks.len());
        for block in &self.blocks {
            let window = exact(&self.have, block.window).unwrap_or_default();
            let from = usize::try_from(block.element.start - block.window.start)
                .map_err(|_| corrupt(block.element.start, "block offset overflows"))?;
            let mut element = window.get(from..).unwrap_or_default().to_vec();
            if block.element.end > block.window.end {
                element.extend_from_slice(exact(&self.have, rest(block)).unwrap_or_default());
            }
            element.truncate(usize::try_from(block.element.len()).unwrap_or(usize::MAX));
            let (duration, frame) = frame(&element, block.element.start)?;
            let text = clean(frame);
            if text.is_empty() {
                continue;
            }
            let start = block.time.saturating_mul(self.scale);
            let end = block
                .time
                .saturating_add(duration)
                .saturating_mul(self.scale);
            entries.push(SrtEntry {
                start_ns: start,
                end_ns: end,
                offset: block.element.start,
                text,
            });
        }
        self.have.clear();
        if entries.is_empty() {
            return Err(NoSrt::NoText);
        }
        Ok(Ok(render(self.track, entries)))
    }
}

/// An SRT entry before numbering.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SrtEntry {
    start_ns: u64,
    end_ns: u64,
    /// The block's file offset, which orders entries that start together.
    offset: u64,
    text: String,
}

/// The SRT of `entries`, in time order, numbered from 1.
fn render(track: u64, mut entries: Vec<SrtEntry>) -> Srt {
    entries.sort_by_key(|e| (e.start_ns, e.offset));
    let mut text = String::new();
    for (n, entry) in entries.iter().enumerate() {
        let _ = write!(
            text,
            "{}\n{} --> {}\n{}\n\n",
            n + 1,
            timestamp(entry.start_ns / NS_PER_MS),
            timestamp(entry.end_ns / NS_PER_MS),
            entry.text
        );
    }
    Srt {
        track,
        entries: entries.len(),
        text,
    }
}

/// `ms` as SRT writes it: `HH:MM:SS,mmm`.
fn timestamp(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// A frame's text as an SRT entry holds it: UTF-8 (invalid bytes replaced), `\n` line
/// endings, trailing whitespace trimmed, blank lines dropped (one would end the entry).
fn clean(frame: &[u8]) -> String {
    let text = String::from_utf8_lossy(frame);
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    text.split('\n')
        .map(|line| line.trim_end_matches(|c: char| c.is_whitespace() || c == '\0'))
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether `track` is an English text subtitle track.
fn english_text(track: &Track) -> bool {
    track.kind == TrackKind::Subtitle
        && track.codec == TEXT_CODEC
        && (track.language.eq_ignore_ascii_case("eng") || track.language.eq_ignore_ascii_case("en"))
}

/// What a `TrackEntry` says beyond [`Track`].
struct EntryFlags {
    hearing_impaired: bool,
    /// Has `ContentEncodings`: compressed or encrypted blocks.
    encoded: bool,
}

/// Reads `FlagHearingImpaired` and `ContentEncodings` from the whole `TrackEntry` `bytes`.
fn entry_flags(bytes: &[u8], at: u64) -> Result<EntryFlags, NoSrt> {
    let (id, len, _) = element_header(bytes).map_err(|_| corrupt(at, "bad TrackEntry header"))?;
    if id != TRACK_ENTRY {
        return Err(corrupt(at, "no TrackEntry where the Tracks put one"));
    }
    let mut flags = EntryFlags {
        hearing_impaired: false,
        encoded: false,
    };
    for (id, body) in children(bytes.get(len..).unwrap_or_default(), at)? {
        match id {
            FLAG_HEARING_IMPAIRED => flags.hearing_impaired = uint(body, at)? != 0,
            CONTENT_ENCODINGS => flags.encoded = true,
            _ => {}
        }
    }
    Ok(flags)
}

/// `TimestampScale` from the `Info` body `bytes`.
fn timestamp_scale(bytes: &[u8], at: u64) -> Result<u64, NoSrt> {
    let mut scale = DEFAULT_SCALE;
    for (id, body) in children(bytes, at)? {
        if id == TIMESTAMP_SCALE {
            scale = if body.is_empty() {
                DEFAULT_SCALE
            } else {
                uint(body, at)?
            };
        }
    }
    if scale == 0 {
        return Err(corrupt(at, "TimestampScale 0"));
    }
    Ok(scale)
}

/// The block element of `len` bytes at `start`, when it fits the read cap and the file.
fn element(start: u64, len: u64, file_size: u64) -> Result<ByteRange, NoSrt> {
    if len > BLOCK_MAX {
        return Err(corrupt(start, "a subtitle block over its 1 MB read cap"));
    }
    let end = start
        .checked_add(len)
        .filter(|&end| end <= file_size)
        .ok_or_else(|| truncated(start, "a block runs past the end of the file"))?;
    Ok(ByteRange { start, end })
}

/// Where one block could start: a bit per candidate, and each valid candidate's length.
#[derive(Default)]
struct Candidates {
    mask: u8,
    lens: [u64; CANDIDATES],
}

/// Each Cluster's header length past its 5-byte minimum, as the candidate index its
/// blocks start at; `None` when it cannot be told.
///
/// Every block of one Cluster sits behind the same header, so a length must be valid for
/// all of them; a Cluster without one is left out (its blocks are not where the Cues
/// point). When several lengths stay valid, the one every decided Cluster shares decides,
/// as muxers write all Cluster sizes the same width; without such a length the Cluster is
/// ambiguous. A false candidate needs bytes that read as a block header of the track, so
/// one Cluster with a single subtitle block may have two.
fn header_lengths(blocks: &[Block], found: &[Candidates]) -> BTreeMap<u64, Option<usize>> {
    let mut masks: BTreeMap<u64, u8> = BTreeMap::new();
    for (block, valid) in blocks.iter().zip(found) {
        *masks.entry(block.cluster_at).or_insert(u8::MAX) &= valid.mask;
    }
    let decided: BTreeSet<u32> = masks
        .values()
        .filter(|mask| mask.is_power_of_two())
        .map(|mask| mask.trailing_zeros())
        .collect();
    let shared = match decided.iter().collect::<Vec<_>>()[..] {
        [&k] => Some(k),
        _ => None,
    };
    masks
        .into_iter()
        .filter(|&(_, mask)| mask != 0)
        .map(|(cluster, mask)| {
            let k = if mask.is_power_of_two() {
                Some(mask.trailing_zeros())
            } else {
                shared.filter(|&k| mask & (1 << k) != 0)
            };
            (cluster, k.and_then(|k| usize::try_from(k).ok()))
        })
        .collect()
}

/// Every block of `track`, from its cues, once they are known to cover all its frames.
fn located(mkv: &Mkv, track: &Track, file_size: u64) -> Result<Vec<Block>, NoSrt> {
    let number = track.number;
    let cues = mkv.cues.as_ref().ok_or(NoSrt::NoCues)?;
    let mut positions: BTreeMap<(u64, u64), u64> = BTreeMap::new();
    for point in &cues.points {
        for position in point.positions.iter().filter(|p| p.track == number) {
            let relative = position
                .relative
                .ok_or(NoSrt::NoBlockPosition { track: number })?;
            positions
                .entry((position.cluster_at, relative))
                .and_modify(|time| *time = (*time).min(point.time))
                .or_insert(point.time);
        }
    }
    let frames = track
        .uid
        .and_then(|uid| mkv.frames.get(&uid))
        .copied()
        .ok_or(NoSrt::NoFrameCount { track: number })?;
    if positions.len() as u64 != frames {
        return Err(NoSrt::CuesMissBlocks {
            track: number,
            cues: positions.len(),
            frames,
        });
    }
    positions
        .into_iter()
        .map(|((cluster_at, relative), time)| {
            let start = cluster_at
                .checked_add(CLUSTER_HEADER_MIN)
                .and_then(|at| at.checked_add(relative))
                .filter(|&start| start < file_size)
                .ok_or(NoSrt::BlockNotFound {
                    cluster: cluster_at,
                })?;
            let end = start
                .saturating_add(CLUSTER_HEADER_MAX - CLUSTER_HEADER_MIN + BLOCK_PROBE)
                .min(file_size);
            Ok(Block {
                cluster_at,
                time,
                window: ByteRange { start, end },
                element: ByteRange::default(),
            })
        })
        .collect()
}

/// The length of the block element that starts `bytes` when it is one of `track`: a
/// known-size `SimpleBlock`, or a known-size `BlockGroup` whose first child is a
/// known-size `Block` inside it. Only its headers need to be in `bytes`.
fn candidate(bytes: &[u8], track: u64) -> Option<u64> {
    let (id, header, size) = element_header(bytes).ok()?;
    let size = size?;
    let body = bytes.get(header..)?;
    let block = match id {
        SIMPLE_BLOCK => (body, size),
        BLOCK_GROUP => {
            let (child, child_header, child_size) = element_header(body).ok()?;
            let child_size = child_size?;
            let fits = u64::try_from(child_header).ok()?.checked_add(child_size)? <= size;
            if child != BLOCK || !fits {
                return None;
            }
            (body.get(child_header..)?, child_size)
        }
        _ => return None,
    };
    let (number, len) = vint(block.0).ok()?;
    // A block holds its track number, a 2-byte timestamp and its flags.
    let least = u64::try_from(len).ok()?.checked_add(3)?;
    if number != track || block.1 < least {
        return None;
    }
    u64::try_from(header).ok()?.checked_add(size)
}

/// The duration and frame of the whole block element `element` at offset `at`.
fn frame(element: &[u8], at: u64) -> Result<(u64, &[u8]), NoSrt> {
    let (id, header, _) = element_header(element).map_err(|_| corrupt(at, "bad block header"))?;
    let body = element.get(header..).unwrap_or_default();
    let (block, duration) = if id == SIMPLE_BLOCK {
        (body, None)
    } else {
        let mut block = None;
        let mut duration = None;
        for (id, child) in children(body, at)? {
            match id {
                BLOCK if block.is_none() => block = Some(child),
                BLOCK_DURATION => duration = Some(uint(child, at)?),
                _ => {}
            }
        }
        (
            block.ok_or_else(|| corrupt(at, "BlockGroup without a Block"))?,
            duration,
        )
    };
    let (_, len) = vint(block).map_err(|_| corrupt(at, "bad block track number"))?;
    let flags = *block
        .get(len + 2)
        .ok_or_else(|| corrupt(at, "block shorter than its header"))?;
    if flags & LACING != 0 {
        return Err(NoSrt::Laced { offset: at });
    }
    let duration = duration.ok_or(NoSrt::NoDuration { offset: at })?;
    Ok((duration, block.get(len + 3..).unwrap_or_default()))
}

/// The child elements of a master element's body at offset `at`, as (ID, body).
fn children(mut body: &[u8], at: u64) -> Result<Vec<(u32, &[u8])>, NoSrt> {
    let mut out = Vec::new();
    while !body.is_empty() {
        let (id, header, size) =
            element_header(body).map_err(|_| corrupt(at, "bad child element header"))?;
        let size = size.ok_or_else(|| corrupt(at, "unknown size inside a master element"))?;
        let end = usize::try_from(size)
            .ok()
            .and_then(|size| header.checked_add(size))
            .filter(|&end| end <= body.len())
            .ok_or_else(|| corrupt(at, "child runs past its parent's end"))?;
        out.push((id, body.get(header..end).unwrap_or_default()));
        body = body.get(end..).unwrap_or_default();
    }
    Ok(out)
}

fn uint(body: &[u8], at: u64) -> Result<u64, NoSrt> {
    if body.len() > 8 {
        return Err(corrupt(at, "integer longer than 8 bytes"));
    }
    Ok(body.iter().fold(0u64, |v, &x| (v << 8) | u64::from(x)))
}

/// The end of the known-size element whose data starts at `data`.
fn skip(at: u64, data: u64, size: Option<u64>) -> Result<u64, NoSrt> {
    let size = size.ok_or_else(|| corrupt(at, "unknown size outside a Cluster"))?;
    data.checked_add(size)
        .ok_or_else(|| corrupt(at, "element size overflows"))
}

/// The bytes of `range` from `bytes`, which start at `at`.
fn slice(bytes: &[u8], at: u64, range: ByteRange) -> Result<&[u8], NoSrt> {
    let start = range
        .start
        .checked_sub(at)
        .and_then(|s| usize::try_from(s).ok());
    let end = range
        .end
        .checked_sub(at)
        .and_then(|e| usize::try_from(e).ok());
    start
        .zip(end)
        .and_then(|(start, end)| bytes.get(start..end))
        .ok_or_else(|| corrupt(range.start, "bytes passed in do not cover the range"))
}

/// A buffer passed in that covers `range`, as (its start, its bytes).
fn covering(have: &BTreeMap<u64, Vec<u8>>, range: ByteRange) -> Option<(u64, &[u8])> {
    if range.is_empty() {
        return Some((range.start, &[]));
    }
    have.range(..=range.start)
        .rev()
        .find(|(at, bytes)| at.saturating_add(bytes.len() as u64) >= range.end)
        .map(|(at, bytes)| (*at, bytes.as_slice()))
}

/// The most bytes passed in from `at` on, in one buffer.
fn from(have: &BTreeMap<u64, Vec<u8>>, at: u64) -> Option<&[u8]> {
    have.range(..=at)
        .filter_map(|(start, bytes)| bytes.get(usize::try_from(at - start).ok()?..))
        .max_by_key(|bytes| bytes.len())
}

/// The buffer passed in for exactly `range`, or a longer one from its start.
fn exact(have: &BTreeMap<u64, Vec<u8>>, range: ByteRange) -> Option<&[u8]> {
    have.get(&range.start)
        .filter(|bytes| bytes.len() as u64 >= range.len())
        .map(|bytes| {
            bytes
                .get(..usize::try_from(range.len()).unwrap_or(usize::MAX))
                .unwrap_or(bytes)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srt_names_replace_mkv_in_any_case() {
        assert_eq!(
            srt_name("Show.S01E01.mkv").as_deref(),
            Some("Show.S01E01.en.srt")
        );
        assert_eq!(srt_name("x.MKV").as_deref(), Some("x.en.srt"));
        assert_eq!(srt_name("x.Mkv").as_deref(), Some("x.en.srt"));
        assert_eq!(srt_name(".mkv"), None);
        assert_eq!(srt_name("x.mp4"), None);
        assert_eq!(srt_name("mkv"), None);
        assert_eq!(srt_name("é.mkv").as_deref(), Some("é.en.srt"));
        assert_eq!(srt_name("xé.mkv.bak"), None);
    }

    #[test]
    fn timestamps_are_hours_minutes_seconds_and_millis() {
        assert_eq!(timestamp(0), "00:00:00,000");
        assert_eq!(timestamp(1), "00:00:00,001");
        assert_eq!(timestamp(61_001), "00:01:01,001");
        assert_eq!(timestamp(3_723_456), "01:02:03,456");
        assert_eq!(timestamp(100 * 3_600_000), "100:00:00,000");
    }

    #[test]
    fn text_keeps_lines_and_drops_blank_ones() {
        assert_eq!(clean(b"one\r\ntwo"), "one\ntwo");
        assert_eq!(clean(b"one\rtwo"), "one\ntwo");
        assert_eq!(clean(b"one  \n\n   \ntwo\t"), "one\ntwo");
        assert_eq!(clean(b"  indented"), "  indented");
        assert_eq!(clean(b"line\0\0"), "line");
        assert_eq!(clean(b"\n \r\n"), "");
        assert_eq!(clean(b"caf\xC3\xA9 \xFF"), "caf\u{e9} \u{fffd}");
    }

    #[test]
    fn entries_render_in_time_order_numbered_from_one() {
        let entry = |start_ms: u64, end_ms: u64, offset, text: &str| SrtEntry {
            start_ns: start_ms * NS_PER_MS,
            end_ns: end_ms * NS_PER_MS,
            offset,
            text: text.to_owned(),
        };
        let srt = render(
            3,
            vec![
                entry(5000, 6000, 900, "later"),
                entry(1000, 2500, 700, "second"),
                entry(1000, 1500, 100, "first\nof two lines"),
            ],
        );
        assert_eq!(srt.track, 3);
        assert_eq!(srt.entries, 3);
        assert_eq!(
            srt.text,
            "1\n00:00:01,000 --> 00:00:01,500\nfirst\nof two lines\n\n\
             2\n00:00:01,000 --> 00:00:02,500\nsecond\n\n\
             3\n00:00:05,000 --> 00:00:06,000\nlater\n\n"
        );
    }

    #[test]
    fn block_candidates_must_be_whole_headers_of_the_track() {
        // SimpleBlock of track 5: size 4, track 0x85, timestamp, flags.
        assert_eq!(candidate(&[0xA3, 0x84, 0x85, 0, 0, 0x80], 5), Some(6));
        assert_eq!(candidate(&[0xA3, 0x84, 0x85, 0, 0, 0x80], 4), None);
        // Too short to hold a track number, timestamp and flags.
        assert_eq!(candidate(&[0xA3, 0x83, 0x85, 0, 0], 5), None);
        // Unknown size.
        assert_eq!(candidate(&[0xA3, 0xFF, 0x85, 0, 0, 0x80], 5), None);
        // BlockGroup: Block first, then BlockDuration.
        let group = [0xA0, 0x89, 0xA1, 0x84, 0x85, 0, 0, 0, 0x9B, 0x81, 0x10];
        assert_eq!(candidate(&group, 5), Some(11));
        // Only the headers need to be there.
        assert_eq!(candidate(&group[..5], 5), Some(11));
        // BlockDuration first: the Block is not the first child.
        let late = [0xA0, 0x89, 0x9B, 0x81, 0x10, 0xA1, 0x84, 0x85, 0, 0, 0];
        assert_eq!(candidate(&late, 5), None);
        // A Block larger than its group.
        assert_eq!(candidate(&[0xA0, 0x84, 0xA1, 0x84, 0x85, 0, 0, 0], 5), None);
        for bytes in [&[][..], &[0xA3], &[0xEC, 0x84, 0x85, 0, 0, 0x80], &[0; 8]] {
            assert_eq!(candidate(bytes, 5), None, "{bytes:x?}");
        }
    }

    #[test]
    fn a_block_over_the_read_cap_or_past_the_file_is_refused() {
        assert_eq!(
            element(100, BLOCK_MAX, u64::MAX),
            Ok(ByteRange {
                start: 100,
                end: 100 + BLOCK_MAX
            })
        );
        assert_eq!(
            element(100, BLOCK_MAX + 1, u64::MAX),
            Err(corrupt(100, "a subtitle block over its 1 MB read cap"))
        );
        assert_eq!(
            element(100, 50, 149),
            Err(truncated(100, "a block runs past the end of the file"))
        );
    }

    #[test]
    fn a_cue_of_the_track_without_a_relative_position_gives_none() {
        use crate::mkv::{CuePoint, CuePosition, Cues, TrackKind};
        let track = Track {
            number: 3,
            uid: Some(33),
            kind: TrackKind::Subtitle,
            codec: "S_TEXT/UTF8".to_owned(),
            language: "en".to_owned(),
            forced: false,
            default: true,
            entry: ByteRange::default(),
        };
        let position = |track, relative| CuePosition {
            track,
            cluster_at: 1000,
            relative,
        };
        let point = |time, positions| CuePoint {
            time,
            positions,
            range: ByteRange::default(),
        };
        let mkv = |positions: Vec<CuePosition>| Mkv {
            tracks: vec![track.clone()],
            frames: BTreeMap::from([(33, 2)]),
            cues: Some(Cues {
                element: ByteRange::default(),
                body: Vec::new(),
                points: vec![
                    point(0, vec![position(1, None), position(3, Some(10))]),
                    point(2000, positions),
                ],
            }),
        };
        // Another track's cue without a position does not matter.
        let blocks = located(
            &mkv(vec![position(1, None), position(3, Some(90))]),
            &track,
            1 << 20,
        );
        assert_eq!(blocks.map(|b| b.len()), Ok(2));
        assert_eq!(
            located(&mkv(vec![position(3, None)]), &track, 1 << 20).err(),
            Some(NoSrt::NoBlockPosition { track: 3 })
        );
    }

    #[test]
    fn a_cluster_header_length_must_fit_every_block_or_the_shared_one() {
        let block = |cluster_at| Block {
            cluster_at,
            time: 0,
            window: ByteRange::default(),
            element: ByteRange::default(),
        };
        let valid = |mask| Candidates {
            mask,
            lens: [0; CANDIDATES],
        };
        let blocks = [block(100), block(100), block(200), block(300), block(400)];
        let found = [
            valid(0b1000_0001),
            valid(0b1000_0010),
            valid(0b1100_0000),
            valid(0b0000_0011),
            valid(0b1000_0000),
        ];
        let lengths = header_lengths(&blocks, &found);
        // Cluster 100: only 7 fits both blocks; 400 decides 7 alone too.
        assert_eq!(lengths[&100], Some(7));
        assert_eq!(lengths[&400], Some(7));
        // Cluster 200: 6 or 7, and 7 is the decided Clusters' length.
        assert_eq!(lengths[&200], Some(7));
        // Cluster 300: neither 0 nor 1 is the shared length.
        assert_eq!(lengths[&300], None);
        // No length fits both blocks: the Cluster is left out.
        let lengths = header_lengths(&blocks[..2], &[valid(0b01), valid(0b10)]);
        assert!(lengths.is_empty());
    }

    #[test]
    fn frames_need_a_duration_and_no_lacing() {
        let group = [
            0xA0, 0x8B, 0xA1, 0x86, 0x85, 0, 0, 0, b'h', b'i', 0x9B, 0x81, 0x10,
        ];
        assert_eq!(frame(&group, 0), Ok((0x10, &b"hi"[..])));
        let laced = [
            0xA0, 0x8B, 0xA1, 0x86, 0x85, 0, 0, 0x02, b'h', b'i', 0x9B, 0x81, 0x10,
        ];
        assert_eq!(frame(&laced, 7), Err(NoSrt::Laced { offset: 7 }));
        let simple = [0xA3, 0x86, 0x85, 0, 0, 0x80, b'h', b'i'];
        assert_eq!(frame(&simple, 9), Err(NoSrt::NoDuration { offset: 9 }));
    }
}
