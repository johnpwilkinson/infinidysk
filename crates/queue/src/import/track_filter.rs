//! The track-filter step of an import, run only with the `track-filter` experiment on: for
//! each video output, reads the Matroska head, Tags and Cues and works out its patch. The
//! patch is the trim by default (every track kept, the subtitle cue points removed). With
//! the `track-filter-hide` experiment on as well, the patch that hides surplus subtitle
//! tracks is preferred, and a file that has none gets the trim. The outcome is stored with
//! the file; serving it is not done here.
//!
//! The step never fails the import. A file that could not be read (a provider failure, a
//! missing article) is stored with that reason, like any other file with no patch.

use std::sync::Arc;

use infinidysk_core::mkv::{self, Mkv, Reader, Step, TrackKind};
use infinidysk_core::track_filter::{Mode, Outcome, Patch, SUBTITLE_THRESHOLD};
use infinidysk_core::{ByteRange, media};

use super::articles::join_all;
use super::{Error, Job, Output, Volume, failed};

/// Each output's outcome in `mode` by output index: `None` for a file that is not video.
pub(super) async fn work_out(
    job: &Arc<Job>,
    outputs: &[Output],
    mode: Mode,
) -> Vec<Option<Outcome>> {
    join_all(outputs.iter().map(|o| {
        let job = Arc::clone(job);
        let video = o.path.last().and_then(|n| media::kind(n)) == Some(media::Kind::Video);
        let file = video.then(|| Volume::of(o.path.join("/"), &o.meta));
        async move { Some(outcome(&job, &file?, mode).await) }
    }))
    .await
}

/// The outcome of one video file, logged. In [`Mode::Hide`] the hiding patch is tried
/// first and the trim is the fallback; the file is read once either way.
async fn outcome(job: &Job, file: &Volume, mode: Mode) -> Outcome {
    let name = &file.name;
    let read = match read(job, file).await {
        Ok(read) => read,
        Err(error) => {
            let reason = format!("the file could not be read: {error}");
            no_patch(name, &reason);
            return Outcome::NoPatch { reason };
        }
    };
    // The hiding patch is wanted only above the threshold; at or below it, it is refused
    // for its few subtitle tracks and the trim follows anyway.
    if mode == Mode::Hide
        && let Ok(mkv) = &read
        && subtitles(mkv) > SUBTITLE_THRESHOLD
    {
        match infinidysk_core::track_filter::work_out(Ok(mkv.clone()), Mode::Hide) {
            Ok(patch) => {
                patched(name, &patch);
                return Outcome::Patch(patch);
            }
            Err(no) => tracing::warn!(
                target: "infinidysk_queue::import",
                file = %name,
                reason = %no,
                "track filter: many subtitle tracks, but none can be hidden"
            ),
        }
    }
    let result = infinidysk_core::track_filter::work_out(read, Mode::Trim);
    match &result {
        Ok(patch) => patched(name, patch),
        Err(no) => no_patch(name, &no.to_string()),
    }
    result.into()
}

/// How many subtitle tracks `mkv` has.
fn subtitles(mkv: &Mkv) -> usize {
    mkv.tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Subtitle)
        .count()
}

fn patched(name: &str, patch: &Patch) {
    tracing::debug!(
        target: "infinidysk_queue::import",
        file = %name,
        mode = ?patch.mode,
        edits = patch.edits.len(),
        hidden = patch.hidden.len(),
        blocks = patch.blocks.len(),
        "track filter: patch worked out"
    );
}

fn no_patch(name: &str, reason: &str) {
    tracing::debug!(
        target: "infinidysk_queue::import",
        file = %name,
        reason = %reason,
        "track filter: no patch"
    );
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
