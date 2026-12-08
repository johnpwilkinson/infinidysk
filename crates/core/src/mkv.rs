//! Matroska head and Cues reader.
//!
//! [`Reader`] reads what a Matroska file says about its tracks: the track entries, the
//! `NUMBER_OF_FRAMES` statistics tag of each track and the cue points. It does no I/O.
//! It asks for byte ranges with [`Step::Need`], and the caller passes them back to
//! [`Reader::next`]. It reads the `EBML` header, the Segment header, the top-level element
//! headers up to the first Cluster, and the bodies of `SeekHead`, Tracks, Tags and Cues.
//! It never reads a Cluster body, so a read costs the head plus the Tags and Cues bodies,
//! wherever they sit, and never the clusters.
//!
//! The reader reports what the file says. It decides nothing about the tracks.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::ByteRange;

const EBML: u32 = 0x1A45_DFA3;
const DOC_TYPE: u32 = 0x4282;
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const CRC_32: u32 = 0xBF;
const TRACKS: u32 = 0x1654_AE6B;
pub(crate) const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_UID: u32 = 0x73C5;
const TRACK_TYPE: u32 = 0x83;
const FLAG_DEFAULT: u32 = 0x88;
const FLAG_FORCED: u32 = 0x55AA;
const CODEC_ID: u32 = 0x86;
const LANGUAGE: u32 = 0x22_B59C;
const LANGUAGE_BCP47: u32 = 0x22_B59D;
const TAGS: u32 = 0x1254_C367;
const TAG: u32 = 0x7373;
const TARGETS: u32 = 0x63C0;
const TAG_TRACK_UID: u32 = 0x63C5;
const SIMPLE_TAG: u32 = 0x67C8;
const TAG_NAME: u32 = 0x45A3;
const TAG_STRING: u32 = 0x4487;
pub(crate) const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TIME: u32 = 0xB3;
pub(crate) const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_TRACK: u32 = 0xF7;
const CUE_CLUSTER_POSITION: u32 = 0xF1;
pub(crate) const CUE_RELATIVE_POSITION: u32 = 0xF0;
pub(crate) const CUE_DURATION: u32 = 0xB2;
pub(crate) const CUE_BLOCK_NUMBER: u32 = 0x5378;
pub(crate) const CLUSTER: u32 = 0x1F43_B675;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
/// Matroska's default `TimestampScale`: 1 ms in ns.
pub const DEFAULT_TIMESTAMP_SCALE: u64 = 1_000_000;

const EBML_ID: [u8; 4] = EBML.to_be_bytes();
/// Room for any element ID and the first byte of its size, which give the header's length.
/// It never passes the end of a Cluster's header, whose ID alone is 4 bytes.
const HEADER_PROBE: u64 = 5;
// ponytail: each element body is read whole, up to 64 MB. The Cues of a very long file
// with many cued tracks can pass that. Upgrade path: parse Cues in chunks.
const BODY_MAX: u64 = 64_000_000;

/// What a Matroska file says about its tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mkv {
    pub tracks: Vec<Track>,
    /// `NUMBER_OF_FRAMES` statistics tag by `TrackUID`, from every Tags element in the head
    /// or indexed by the `SeekHead`. Empty when the file has none.
    pub frames: BTreeMap<u64, u64>,
    /// `None` when the file has no Cues element the reader could find.
    pub cues: Option<Cues>,
    /// Absolute range of the `Info` body, when an `Info` element comes before the first
    /// Cluster. Its body is not read.
    pub info: Option<ByteRange>,
    /// Every `Seek` of every `SeekHead` read, in read order.
    pub seeks: Vec<Seek>,
}

/// One `Seek` entry of a `SeekHead`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seek {
    /// `SeekID`: the ID of the element it points at.
    pub id: u32,
    /// Absolute offset the `SeekPosition` names.
    pub target: u64,
    /// Absolute range of the whole `Seek` element, header included.
    pub element: ByteRange,
    /// Absolute range of the whole `CRC-32` element of the `SeekHead` that holds this
    /// `Seek`, when it has one: changing the `Seek` makes that CRC wrong.
    pub crc: Option<ByteRange>,
}

impl Mkv {
    /// How many cue positions point at blocks of track number `track`.
    #[must_use]
    pub fn cue_count(&self, track: u64) -> usize {
        self.cues
            .iter()
            .flat_map(|cues| &cues.points)
            .flat_map(|point| &point.positions)
            .filter(|position| position.track == track)
            .count()
    }
}

/// One `TrackEntry`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    /// `TrackNumber`: the number blocks use.
    pub number: u64,
    pub uid: Option<u64>,
    pub kind: TrackKind,
    pub codec: String,
    /// `LanguageBCP47` when present, else Language, else `eng` (the Matroska default).
    pub language: String,
    pub forced: bool,
    pub default: bool,
    /// Absolute range of the whole `TrackEntry` element, header included.
    pub entry: ByteRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
    Subtitle,
    /// Any other `TrackType` value.
    Other(u64),
}

impl TrackKind {
    const fn from_type(value: u64) -> Self {
        match value {
            1 => Self::Video,
            2 => Self::Audio,
            17 => Self::Subtitle,
            other => Self::Other(other),
        }
    }
}

/// The Cues element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cues {
    /// Absolute range of the whole element, header included.
    pub element: ByteRange,
    /// The body bytes, which end at `element.end`.
    pub body: Vec<u8>,
    pub points: Vec<CuePoint>,
}

/// One `CuePoint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuePoint {
    /// `CueTime`, in Segment timestamp units.
    pub time: u64,
    pub positions: Vec<CuePosition>,
    /// Absolute range of the whole `CuePoint` element, header included.
    pub range: ByteRange,
}

/// One `CueTrackPositions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuePosition {
    pub track: u64,
    /// Absolute file offset of the Cluster that holds the block.
    pub cluster_at: u64,
    /// `CueRelativePosition`: the block's offset from the start of the Cluster's data.
    pub relative: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Call [`Reader::next`] again with a buffer that covers this range.
    Need(ByteRange),
    Done(Mkv),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("not a Matroska file: {0}")]
    NotMatroska(&'static str),
    #[error("file cut short at offset {offset}: {reason}")]
    Truncated { offset: u64, reason: &'static str },
    #[error("corrupt Matroska data at offset {offset}: {reason}")]
    Corrupt { offset: u64, reason: &'static str },
    #[error("the reader has already finished")]
    Finished,
}

const fn corrupt(offset: u64, reason: &'static str) -> Error {
    Error::Corrupt { offset, reason }
}

/// Reads the head, Tags and Cues of one Matroska file of a known size.
#[derive(Debug)]
pub struct Reader {
    file_size: u64,
    phase: Phase,
    /// Segment data: from the end of the Segment header to the Segment end.
    segment: ByteRange,
    /// `SeekHead` entries not yet visited, as (element ID, absolute offset).
    targets: VecDeque<(u32, u64)>,
    /// Start offsets of the elements whose bodies were read.
    read: BTreeSet<u64>,
    tracks: Option<Vec<Track>>,
    /// From every Tags element read, the first count for each `TrackUID` winning.
    frames: BTreeMap<u64, u64>,
    cues: Option<Cues>,
    info: Option<ByteRange>,
    /// Every `Seek` read, in read order.
    seeks: Vec<Seek>,
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    Start,
    EbmlBody(ByteRange),
    /// The header of a top-level element before the Segment.
    BeforeSegment(u64),
    /// The header of a top-level element inside the Segment, walking from its start.
    Walk(u64),
    /// The header of a `SeekHead` target.
    Target {
        id: u32,
        at: u64,
    },
    /// The body of the `SeekHead`, Tracks, Tags or Cues element that starts at `at`.
    Body {
        id: u32,
        at: u64,
        body: ByteRange,
        walking: bool,
    },
    /// Visit the next `SeekHead` target, or finish.
    Targets,
    Finished,
}

struct Header {
    id: u32,
    start: u64,
    data: u64,
    /// `None`: unknown size.
    size: Option<u64>,
}

/// Why an element header could not be decoded.
pub(crate) enum Bad {
    /// The bytes ran out.
    Short,
    Invalid(&'static str),
}

impl Reader {
    #[must_use]
    pub fn new(file_size: u64) -> Self {
        Self {
            file_size,
            phase: Phase::Start,
            segment: ByteRange::default(),
            targets: VecDeque::new(),
            read: BTreeSet::new(),
            tracks: None,
            frames: BTreeMap::new(),
            cues: None,
            info: None,
            seeks: Vec::new(),
        }
    }

    /// Continues reading using `buf`, which holds file bytes starting at `at`. A buffer
    /// that does not cover the range asked for gets the same [`Step::Need`] back. A buffer
    /// that covers more than that range is used for the steps after it too, so a caller
    /// may read ahead in one fetch.
    pub fn next(&mut self, at: u64, buf: &[u8]) -> Result<Step, Error> {
        let step = self.run(at, buf);
        if step.is_err() {
            self.phase = Phase::Finished;
        }
        step
    }

    fn run(&mut self, at: u64, buf: &[u8]) -> Result<Step, Error> {
        loop {
            match self.phase {
                Phase::Finished => return Err(Error::Finished),
                Phase::Targets => {
                    if let Some(phase) = self.next_target()? {
                        self.phase = phase;
                    } else {
                        self.phase = Phase::Finished;
                        return self.finish().map(Step::Done);
                    }
                }
                Phase::Walk(pos) if pos >= self.segment.end => self.phase = Phase::Targets,
                phase => {
                    let need = self.need(phase, at, buf);
                    let Some(bytes) = cover(need, at, buf) else {
                        return Ok(Step::Need(need));
                    };
                    self.phase = self.advance(phase, bytes)?;
                }
            }
        }
    }

    /// The header at `pos`: first [`HEADER_PROBE`] bytes, then, once `buf` holds them,
    /// exactly the header's length, so a Cluster's body is never asked for.
    fn header_range(&self, pos: u64, at: u64, buf: &[u8]) -> ByteRange {
        let clip = |len: u64| ByteRange {
            start: pos,
            end: pos.saturating_add(len).min(self.file_size),
        };
        let len = cover(clip(HEADER_PROBE), at, buf)
            .and_then(header_len)
            .unwrap_or(HEADER_PROBE);
        clip(len)
    }

    fn need(&self, phase: Phase, at: u64, buf: &[u8]) -> ByteRange {
        match phase {
            Phase::Start => self.header_range(0, at, buf),
            Phase::EbmlBody(body) | Phase::Body { body, .. } => body,
            Phase::BeforeSegment(pos) | Phase::Walk(pos) | Phase::Target { at: pos, .. } => {
                self.header_range(pos, at, buf)
            }
            Phase::Targets | Phase::Finished => ByteRange::default(),
        }
    }

    fn advance(&mut self, phase: Phase, bytes: &[u8]) -> Result<Phase, Error> {
        match phase {
            Phase::Start => self.ebml_header(bytes),
            Phase::EbmlBody(body) => {
                doc_type(bytes, body.start)?;
                self.before_segment(body.end)
            }
            Phase::BeforeSegment(pos) => {
                let h = header(pos, bytes)?;
                if h.id != SEGMENT {
                    let end = self.end(&h, self.file_size)?;
                    return self.before_segment(end);
                }
                let end = if h.size.is_some() {
                    self.end(&h, self.file_size)?
                } else {
                    self.file_size
                };
                self.segment = ByteRange { start: h.data, end };
                Ok(Phase::Walk(h.data))
            }
            Phase::Walk(pos) => {
                let h = header(pos, bytes)?;
                // A known Cluster size is checked too: a cut can show in its header.
                let end = match h.size {
                    None if h.id == CLUSTER => self.segment.end,
                    _ => self.end(&h, self.segment.end)?,
                };
                if h.id == CLUSTER {
                    return Ok(Phase::Targets);
                }
                if h.id == INFO && self.info.is_none() {
                    self.info = Some(ByteRange { start: h.data, end });
                }
                if self.wanted(h.id, pos) {
                    body(&h, end, true)
                } else {
                    Ok(Phase::Walk(end))
                }
            }
            Phase::Target { id, at } => {
                let h = header(at, bytes)?;
                if h.id != id {
                    return Err(corrupt(at, "SeekHead points at a different element"));
                }
                let end = self.end(&h, self.segment.end)?;
                body(&h, end, false)
            }
            Phase::Body {
                id,
                at,
                body,
                walking,
            } => {
                self.read.insert(at);
                match id {
                    SEEK_HEAD => {
                        let found = seek_head(bytes, body.start, self.segment.start)?;
                        // Visited in file order; `wanted` drops the IDs not read.
                        self.targets
                            .extend(found.iter().map(|seek| (seek.id, seek.target)));
                        self.seeks.extend(found);
                        self.targets.make_contiguous().sort_by_key(|&(_, at)| at);
                    }
                    TRACKS => self.tracks = Some(tracks(bytes, body.start)?),
                    TAGS => {
                        for (uid, count) in tags(bytes, body.start)? {
                            self.frames.entry(uid).or_insert(count);
                        }
                    }
                    _ => {
                        self.cues = Some(Cues {
                            element: ByteRange {
                                start: at,
                                end: body.end,
                            },
                            points: cues(bytes, body.start, self.segment.start)?,
                            body: bytes.to_vec(),
                        });
                    }
                }
                Ok(if walking {
                    Phase::Walk(body.end)
                } else {
                    Phase::Targets
                })
            }
            Phase::Targets | Phase::Finished => Ok(phase),
        }
    }

    fn ebml_header(&self, bytes: &[u8]) -> Result<Phase, Error> {
        if self.file_size == 0 {
            return Err(Error::NotMatroska("the file is empty"));
        }
        match bytes.get(..EBML_ID.len()) {
            Some(id) if id == EBML_ID => {}
            None if EBML_ID.starts_with(bytes) => {
                return Err(Error::Truncated {
                    offset: 0,
                    reason: "the file ends inside the EBML header",
                });
            }
            _ => return Err(Error::NotMatroska("no EBML header")),
        }
        let h = header(0, bytes)?;
        let end = self.end(&h, self.file_size)?;
        let range = ByteRange { start: h.data, end };
        if range.len() > BODY_MAX {
            return Err(corrupt(0, "EBML header over the 64 MB read cap"));
        }
        Ok(Phase::EbmlBody(range))
    }

    fn before_segment(&self, pos: u64) -> Result<Phase, Error> {
        if pos >= self.file_size {
            return Err(Error::Truncated {
                offset: pos,
                reason: "no Segment after the EBML header",
            });
        }
        Ok(Phase::BeforeSegment(pos))
    }

    /// The end of a known-size element that must lie inside `parent_end`.
    fn end(&self, h: &Header, parent_end: u64) -> Result<u64, Error> {
        let size = h
            .size
            .ok_or_else(|| corrupt(h.start, "unknown size outside a Cluster"))?;
        let end = h
            .data
            .checked_add(size)
            .ok_or_else(|| corrupt(h.start, "element size overflows"))?;
        if end > self.file_size {
            return Err(Error::Truncated {
                offset: h.start,
                reason: "an element runs past the end of the file",
            });
        }
        if end > parent_end {
            return Err(corrupt(h.start, "element runs past its parent's end"));
        }
        Ok(end)
    }

    fn wanted(&self, id: u32, at: u64) -> bool {
        !self.read.contains(&at)
            && match id {
                SEEK_HEAD | TAGS => true,
                TRACKS => self.tracks.is_none(),
                CUES => self.cues.is_none(),
                _ => false,
            }
    }

    fn next_target(&mut self) -> Result<Option<Phase>, Error> {
        while let Some((id, at)) = self.targets.pop_front() {
            if !self.wanted(id, at) {
                continue;
            }
            if at >= self.file_size {
                return Err(Error::Truncated {
                    offset: at,
                    reason: "a SeekHead target lies past the end of the file",
                });
            }
            if at < self.segment.start || at >= self.segment.end {
                return Err(corrupt(at, "SeekHead target outside the Segment"));
            }
            return Ok(Some(Phase::Target { id, at }));
        }
        Ok(None)
    }

    fn finish(&mut self) -> Result<Mkv, Error> {
        let tracks = self
            .tracks
            .take()
            .ok_or_else(|| corrupt(self.segment.start, "no Tracks element"))?;
        Ok(Mkv {
            tracks,
            frames: std::mem::take(&mut self.frames),
            cues: self.cues.take(),
            info: self.info.take(),
            seeks: std::mem::take(&mut self.seeks),
        })
    }
}

fn header(start: u64, bytes: &[u8]) -> Result<Header, Error> {
    let (id, len, size) = match element_header(bytes) {
        Ok(header) => header,
        Err(Bad::Short) => {
            return Err(Error::Truncated {
                offset: start,
                reason: "the file ends inside an element header",
            });
        }
        Err(Bad::Invalid(reason)) => return Err(corrupt(start, reason)),
    };
    let data = start
        .checked_add(len as u64)
        .ok_or_else(|| corrupt(start, "element offset overflows"))?;
    Ok(Header {
        id,
        start,
        data,
        size,
    })
}

fn body(h: &Header, end: u64, walking: bool) -> Result<Phase, Error> {
    let body = ByteRange { start: h.data, end };
    if body.len() > BODY_MAX {
        return Err(corrupt(h.start, "element body over the 64 MB read cap"));
    }
    Ok(Phase::Body {
        id: h.id,
        at: h.start,
        body,
        walking,
    })
}

/// The part of `buf` (file bytes from `at`) that covers `need`.
pub(crate) fn cover(need: ByteRange, at: u64, buf: &[u8]) -> Option<&[u8]> {
    if need.is_empty() {
        return Some(&[]);
    }
    let start = usize::try_from(need.start.checked_sub(at)?).ok()?;
    let end = start.checked_add(usize::try_from(need.len()).ok()?)?;
    buf.get(start..end)
}

/// The length of the element header that starts `b`, from its ID's and its size's first
/// bytes; `None` when they are missing or invalid.
fn header_len(b: &[u8]) -> Option<u64> {
    let id_len = b.first()?.leading_zeros() + 1;
    let size_first = *b.get(usize::try_from(id_len).ok()?)?;
    (id_len <= 4 && size_first != 0).then(|| u64::from(id_len + size_first.leading_zeros() + 1))
}

/// Element ID, header length and size (`None`: unknown) at the start of `b`.
pub(crate) fn element_header(b: &[u8]) -> Result<(u32, usize, Option<u64>), Bad> {
    let first = *b.first().ok_or(Bad::Short)?;
    let id_len = first.leading_zeros() as usize + 1;
    if id_len > 4 {
        return Err(Bad::Invalid("bad element ID"));
    }
    let id = b
        .get(..id_len)
        .ok_or(Bad::Short)?
        .iter()
        .fold(0u32, |v, &x| (v << 8) | u32::from(x));

    let (size, size_len) = vint(b.get(id_len..).unwrap_or_default())?;
    let unknown = size == (1u64 << (7 * size_len)) - 1;
    Ok((id, id_len + size_len, (!unknown).then_some(size)))
}

/// The EBML variable-length integer at the start of `b`: its value with the marker bit
/// removed, and its length.
pub(crate) fn vint(b: &[u8]) -> Result<(u64, usize), Bad> {
    let first = *b.first().ok_or(Bad::Short)?;
    if first == 0 {
        return Err(Bad::Invalid("bad element size"));
    }
    let len = first.leading_zeros() as usize + 1;
    let value = b
        .get(1..len)
        .ok_or(Bad::Short)?
        .iter()
        .fold(u64::from(first) & (0xFF >> len), |v, &x| {
            (v << 8) | u64::from(x)
        });
    Ok((value, len))
}

/// One child element inside a body that was read.
pub(crate) struct Child<'a> {
    pub(crate) id: u32,
    /// Absolute offset of the child's header.
    at: u64,
    pub(crate) body: &'a [u8],
    /// Absolute offset of the child's body.
    body_at: u64,
}

impl Child<'_> {
    /// The whole element, header included.
    fn range(&self) -> ByteRange {
        ByteRange {
            start: self.at,
            end: self.body_at.saturating_add(self.body.len() as u64),
        }
    }

    /// An unsigned integer; an empty element takes the schema's `default`, as EBML says.
    pub(crate) fn uint_or(&self, default: u64) -> Result<u64, Error> {
        if self.body.is_empty() {
            return Ok(default);
        }
        self.uint()
    }

    pub(crate) fn uint(&self) -> Result<u64, Error> {
        if self.body.len() > 8 {
            return Err(corrupt(self.at, "integer longer than 8 bytes"));
        }
        Ok(self.body.iter().fold(0u64, |v, &x| (v << 8) | u64::from(x)))
    }

    fn string(&self) -> String {
        String::from_utf8_lossy(self.body)
            .trim_end_matches('\0')
            .to_owned()
    }

    fn children(&self) -> Children<'_> {
        children(self.body, self.body_at)
    }
}

/// The child elements of a body that starts at absolute offset `base`.
pub(crate) struct Children<'a> {
    body: &'a [u8],
    base: u64,
    pos: usize,
    failed: bool,
}

pub(crate) const fn children(body: &[u8], base: u64) -> Children<'_> {
    Children {
        body,
        base,
        pos: 0,
        failed: false,
    }
}

impl<'a> Iterator for Children<'a> {
    type Item = Result<Child<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.pos >= self.body.len() {
            return None;
        }
        let child = self.child();
        self.failed = child.is_err();
        Some(child)
    }
}

impl<'a> Children<'a> {
    fn child(&mut self) -> Result<Child<'a>, Error> {
        let at = self.base.saturating_add(self.pos as u64);
        let rest = self.body.get(self.pos..).unwrap_or_default();
        let (id, len, size) = element_header(rest).map_err(|bad| match bad {
            Bad::Short => corrupt(at, "child runs past its parent's end"),
            Bad::Invalid(reason) => corrupt(at, reason),
        })?;
        let size = size.ok_or_else(|| corrupt(at, "unknown size inside a master element"))?;
        let start = self.pos.saturating_add(len);
        let body = usize::try_from(size)
            .ok()
            .and_then(|size| start.checked_add(size))
            .and_then(|end| self.body.get(start..end))
            .ok_or_else(|| corrupt(at, "child runs past its parent's end"))?;
        self.pos = start.saturating_add(body.len());
        Ok(Child {
            id,
            at,
            body,
            body_at: self.base.saturating_add(start as u64),
        })
    }
}

fn doc_type(body: &[u8], base: u64) -> Result<(), Error> {
    let mut doc_type = None;
    for child in children(body, base) {
        let child = child?;
        if child.id == DOC_TYPE {
            doc_type = Some(child.string());
        }
    }
    match doc_type.as_deref() {
        Some("matroska" | "webm") => Ok(()),
        Some(_) => Err(Error::NotMatroska("DocType is neither matroska nor webm")),
        None => Err(Error::NotMatroska("the EBML header has no DocType")),
    }
}

/// `SeekHead` entries, in order.
fn seek_head(body: &[u8], base: u64, segment: u64) -> Result<Vec<Seek>, Error> {
    let mut found = Vec::new();
    let mut crc = None;
    for seek in children(body, base) {
        let seek = seek?;
        if seek.id == CRC_32 {
            crc = Some(seek.range());
        }
        if seek.id != SEEK {
            continue;
        }
        let (mut id, mut position) = (None, None);
        for child in seek.children() {
            let child = child?;
            match child.id {
                SEEK_ID => {
                    id = Some(
                        u32::try_from(child.uint()?)
                            .map_err(|_| corrupt(child.at, "SeekID longer than 4 bytes"))?,
                    );
                }
                SEEK_POSITION => position = Some(child.uint()?),
                _ => {}
            }
        }
        let (Some(id), Some(position)) = (id, position) else {
            return Err(corrupt(seek.at, "Seek without SeekID or SeekPosition"));
        };
        let target = segment
            .checked_add(position)
            .ok_or_else(|| corrupt(seek.at, "SeekPosition overflows"))?;
        found.push(Seek {
            id,
            target,
            element: seek.range(),
            crc: None,
        });
    }
    for seek in &mut found {
        seek.crc = crc;
    }
    Ok(found)
}

/// The `TimestampScale` in ns from an `Info` body that starts at absolute offset `at`
/// ([`Mkv::info`] says where; the reader does not read it). An absent or empty element is
/// [`DEFAULT_TIMESTAMP_SCALE`], as Matroska says; 0 is corrupt.
pub fn timestamp_scale(info_body: &[u8], at: u64) -> Result<u64, Error> {
    for child in children(info_body, at) {
        let child = child?;
        if child.id == TIMESTAMP_SCALE {
            return match child.uint_or(DEFAULT_TIMESTAMP_SCALE)? {
                0 => Err(corrupt(child.at, "TimestampScale 0")),
                scale => Ok(scale),
            };
        }
    }
    Ok(DEFAULT_TIMESTAMP_SCALE)
}

fn tracks(body: &[u8], base: u64) -> Result<Vec<Track>, Error> {
    let mut tracks = Vec::new();
    for entry in children(body, base) {
        let entry = entry?;
        if entry.id == TRACK_ENTRY {
            tracks.push(track(&entry)?);
        }
    }
    Ok(tracks)
}

fn track(entry: &Child<'_>) -> Result<Track, Error> {
    let (mut number, mut uid, mut kind) = (None, None, None);
    let (mut language, mut bcp47) = (None, None);
    let mut codec = String::new();
    let (mut forced, mut default) = (false, true);
    for child in entry.children() {
        let child = child?;
        match child.id {
            TRACK_NUMBER => number = Some(child.uint()?),
            TRACK_UID => uid = Some(child.uint()?),
            TRACK_TYPE => kind = Some(TrackKind::from_type(child.uint()?)),
            FLAG_DEFAULT => default = child.uint_or(1)? != 0,
            FLAG_FORCED => forced = child.uint_or(0)? != 0,
            CODEC_ID => codec = child.string(),
            LANGUAGE => language = Some(child.string()),
            LANGUAGE_BCP47 => bcp47 = Some(child.string()),
            _ => {}
        }
    }
    let number = match number {
        Some(0) => return Err(corrupt(entry.at, "TrackNumber 0")),
        Some(number) => number,
        None => return Err(corrupt(entry.at, "TrackEntry without TrackNumber")),
    };
    let kind = kind.ok_or_else(|| corrupt(entry.at, "TrackEntry without TrackType"))?;
    let language = bcp47
        .filter(|l| !l.is_empty())
        .or_else(|| language.filter(|l| !l.is_empty()))
        .unwrap_or_else(|| "eng".to_owned());
    Ok(Track {
        number,
        uid,
        kind,
        codec,
        language,
        forced,
        default,
        entry: entry.range(),
    })
}

/// `NUMBER_OF_FRAMES` by `TrackUID`, from Tags that target exactly one track.
fn tags(body: &[u8], base: u64) -> Result<BTreeMap<u64, u64>, Error> {
    let mut frames = BTreeMap::new();
    for tag in children(body, base) {
        let tag = tag?;
        if tag.id != TAG {
            continue;
        }
        let mut uids = Vec::new();
        let mut count = None;
        for child in tag.children() {
            let child = child?;
            match child.id {
                TARGETS => {
                    for target in child.children() {
                        let target = target?;
                        if target.id == TAG_TRACK_UID {
                            uids.push(target.uint()?);
                        }
                    }
                }
                SIMPLE_TAG => {
                    let (mut name, mut value) = (None, None);
                    for field in child.children() {
                        let field = field?;
                        match field.id {
                            TAG_NAME => name = Some(field.string()),
                            TAG_STRING => value = Some(field.string()),
                            _ => {}
                        }
                    }
                    if name.as_deref() == Some("NUMBER_OF_FRAMES") && count.is_none() {
                        count = value.and_then(|v| v.trim().parse::<u64>().ok());
                    }
                }
                _ => {}
            }
        }
        // TagTrackUID 0 means every track, so it says nothing about one track.
        if let ([uid], Some(count)) = (uids.as_slice(), count)
            && *uid != 0
        {
            frames.entry(*uid).or_insert(count);
        }
    }
    Ok(frames)
}

fn cues(body: &[u8], base: u64, segment: u64) -> Result<Vec<CuePoint>, Error> {
    let mut points = Vec::new();
    for point in children(body, base) {
        let point = point?;
        if point.id != CUE_POINT {
            continue;
        }
        let mut time = None;
        let mut positions = Vec::new();
        for child in point.children() {
            let child = child?;
            match child.id {
                CUE_TIME => time = Some(child.uint()?),
                CUE_TRACK_POSITIONS => positions.push(cue_position(&child, segment)?),
                _ => {}
            }
        }
        let time = time.ok_or_else(|| corrupt(point.at, "CuePoint without CueTime"))?;
        points.push(CuePoint {
            time,
            positions,
            range: point.range(),
        });
    }
    Ok(points)
}

fn cue_position(positions: &Child<'_>, segment: u64) -> Result<CuePosition, Error> {
    let (mut track, mut cluster, mut relative) = (None, None, None);
    for child in positions.children() {
        let child = child?;
        match child.id {
            CUE_TRACK => track = Some(child.uint()?),
            CUE_CLUSTER_POSITION => cluster = Some(child.uint()?),
            CUE_RELATIVE_POSITION => relative = Some(child.uint()?),
            _ => {}
        }
    }
    let track = track.ok_or_else(|| corrupt(positions.at, "CueTrackPositions without CueTrack"))?;
    let cluster = cluster
        .ok_or_else(|| corrupt(positions.at, "CueTrackPositions without CueClusterPosition"))?;
    let cluster_at = segment
        .checked_add(cluster)
        .ok_or_else(|| corrupt(positions.at, "CueClusterPosition overflows"))?;
    Ok(CuePosition {
        track,
        cluster_at,
        relative,
    })
}
