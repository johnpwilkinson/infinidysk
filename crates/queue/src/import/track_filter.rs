//! The track-filter step of an import, run only with the `track-filter` experiment on: for
//! each video output, reads the Matroska head, Tags and Cues and works out its patch. The
//! patch is the trim by default (every track kept, the subtitle cue points removed). With
//! the `track-filter-hide` experiment on as well, the patch that hides surplus subtitle
//! tracks is preferred, and a file that has none gets the trim. The outcome is stored with
//! the file; serving it is not done here.
//!
//! In [`Mode::Trim`], the import rules' [`CuesVariant`] may serve thinner Cues than the
//! trim. A variant that picks cue points by time reads the file's `Info` body too, for its
//! `TimestampScale`. A variant that cannot be worked out warns once and the trim's outcome
//! is stored; one that would leave the Cues as they are, or a file with no Cues or two
//! `TrackEntries` with one number (which the trim refuses too), gives the trim's outcome
//! quietly. The default variant is the trim, with no extra read.
//!
//! The step never fails the import. A file that could not be read (a provider failure, a
//! missing article) is stored with that reason, like any other file with no patch.

use std::sync::Arc;

use infinidysk_core::mkv::{self, Mkv, Reader, Step};
use infinidysk_core::track_filter::{
    CuesVariant, Mode, NoPatch, Outcome, Patch, work_out as patch_of, work_out_cues,
};
use infinidysk_core::{ByteRange, media};

use super::articles::join_all;
use super::{Error, Job, Output, Volume, failed};

/// The largest `Info` body read for its `TimestampScale`. mkvmerge's is under 1 KB.
const INFO_MAX_BYTES: u64 = 1_000_000;

/// Each output's outcome in `mode` by output index: `None` for a file that is not video.
/// In [`Mode::Trim`], each patch serves `cues` when it can.
pub(super) async fn work_out(
    job: &Arc<Job>,
    outputs: &[Output],
    mode: Mode,
    cues: CuesVariant,
) -> Vec<Option<Outcome>> {
    join_all(outputs.iter().map(|o| {
        let job = Arc::clone(job);
        let video = o.path.last().is_some_and(|n| media::is_video(n));
        let file = video.then(|| Volume::of(o.path.join("/"), &o.meta));
        async move { Some(outcome(&job, &file?, mode, cues).await) }
    }))
    .await
}

/// The outcome of one video file, logged once at debug. The file's head, Tags and Cues
/// are read once, and its `Info` body once more only for a variant that needs it.
async fn outcome(job: &Job, file: &Volume, mode: Mode, cues: CuesVariant) -> Outcome {
    let name = &file.name;
    let (outcome, served) = match read(job, file).await {
        Ok(read) => {
            let scale = match &read {
                Ok(mkv) if mode == Mode::Trim && cues.needs_time() => {
                    timestamp_scale(job, file, mkv).await
                }
                _ => None,
            };
            let (result, served) = patch(name, read, mode, cues, file.plain_size(), scale);
            (Outcome::from(result), served)
        }
        Err(error) => (
            Outcome::NoPatch {
                reason: format!("the file could not be read: {error}"),
            },
            CuesVariant::default(),
        ),
    };
    match &outcome {
        Outcome::Patch(patch) => tracing::debug!(
            target: "infinidysk_queue::import",
            file = %name,
            mode = ?patch.mode,
            cues = %served,
            edits = patch.edits.len(),
            hidden = patch.hidden.len(),
            blocks = patch.blocks.len(),
            "track filter: patch worked out"
        ),
        Outcome::NoPatch { reason } => tracing::debug!(
            target: "infinidysk_queue::import",
            file = %name,
            reason = %reason,
            "track filter: no patch"
        ),
    }
    outcome
}

/// The patch of a file read whole, and the Cues variant it serves. In [`Mode::Hide`] the
/// hiding patch is tried first and the trim is the fallback; a file core refuses to hide
/// for its few subtitle tracks falls back quietly, any other refusal (more subtitle tracks
/// than the threshold) warns once. In [`Mode::Trim`], a `cues` variant other than the trim
/// is tried first, in a file of `file_size` bytes whose `TimestampScale` is `scale`; the
/// trim is the fallback, with one warning unless the variant would leave the Cues as they
/// are or the file has no Cues or a duplicate track number, which the trim shares. The
/// variant returned is the default for the trim and for the hiding patch.
fn patch(
    name: &str,
    read: Result<Mkv, mkv::Error>,
    mode: Mode,
    cues: CuesVariant,
    file_size: u64,
    scale: Option<u64>,
) -> (Result<Patch, NoPatch>, CuesVariant) {
    match (&read, mode) {
        (Ok(mkv), Mode::Hide) => match patch_of(Ok(mkv.clone()), Mode::Hide) {
            Ok(patch) => return (Ok(patch), CuesVariant::default()),
            Err(NoPatch::FewSubtitles { .. }) => {}
            Err(no) => tracing::warn!(
                target: "infinidysk_queue::import",
                file = %name,
                reason = %no,
                "track filter: many subtitle tracks, but none can be hidden"
            ),
        },
        (Ok(mkv), Mode::Trim) if !cues.is_trim() => {
            match work_out_cues(mkv, &cues, file_size, scale) {
                Ok(patch) => return (Ok(patch), cues),
                // Cues left as they are, or a file the trim refuses too.
                Err(
                    NoPatch::CuesUnchanged | NoPatch::NoCues | NoPatch::DuplicateTrackNumber { .. },
                ) => {}
                Err(no) => tracing::warn!(
                    target: "infinidysk_queue::import",
                    file = %name,
                    variant = %cues,
                    reason = %no,
                    "track filter: the Cues variant cannot apply; the trim is served"
                ),
            }
        }
        _ => {}
    }
    (patch_of(read, Mode::Trim), CuesVariant::default())
}

/// The `TimestampScale` of `file`, from its `Info` body (at most [`INFO_MAX_BYTES`]).
/// `None`, logged at debug, when there is no `Info` before the first Cluster or it cannot
/// be read.
async fn timestamp_scale(job: &Job, file: &Volume, mkv: &Mkv) -> Option<u64> {
    let unread = |reason: &dyn std::fmt::Display| {
        tracing::debug!(
            target: "infinidysk_queue::import",
            file = %file.name,
            reason = %reason,
            "track filter: the TimestampScale could not be read"
        );
    };
    let Some(info) = mkv.info else {
        unread(&"no Info element before the first Cluster");
        return None;
    };
    if info.len() > INFO_MAX_BYTES {
        unread(&"the Info element is over 1 MB");
        return None;
    }
    let data = if info.is_empty() {
        Vec::new()
    } else {
        match file.read(job, info.start, info.len()).await {
            Ok(mut data) if data.len() as u64 >= info.len() => {
                data.truncate(usize::try_from(info.len()).unwrap_or(usize::MAX));
                data
            }
            Ok(data) => {
                unread(&format!("read {} of {} Info bytes", data.len(), info.len()));
                return None;
            }
            Err(error) => {
                unread(&error);
                return None;
            }
        }
    };
    mkv::timestamp_scale(&data, info.start)
        .inspect_err(|error| unread(error))
        .ok()
}

/// What the Matroska reader makes of `file`. The outer error is a read that failed, which
/// says nothing about the file; the inner one is what the reader found wrong with it.
async fn read(job: &Job, file: &Volume) -> Result<Result<Mkv, mkv::Error>, Error> {
    // The reader's first range is the EBML header, in the first article the job holds, so
    // a file that is not Matroska costs no request.
    let mut reader = Reader::new(file.plain_size());
    let mut step = reader.next(0, &[]);
    let mut served: Option<ByteRange> = None;
    loop {
        match step {
            Ok(Step::Done(mkv)) => return Ok(Ok(mkv)),
            Err(error) => return Ok(Err(error)),
            Ok(Step::Need(range)) => {
                if served == Some(range) {
                    return Err(failed(format!(
                        "{}: the Matroska reader asked for bytes {}..{} again",
                        file.name, range.start, range.end
                    )));
                }
                // Exactly the range: segments are fetched whole and held by the job anyway.
                let data = file.read(job, range.start, range.len()).await?;
                if (data.len() as u64) < range.len() {
                    return Err(failed(format!(
                        "{}: read {} of bytes {}..{}",
                        file.name,
                        data.len(),
                        range.start,
                        range.end
                    )));
                }
                served = Some(range);
                step = reader.next(range.start, &data);
            }
        }
    }
}
