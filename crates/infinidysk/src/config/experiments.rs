//! Experiments users may switch on.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// An unfinished change users may switch on while it is measured.
#[derive(Debug, Serialize, ToSchema)]
pub struct Experiment {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
}

pub(crate) const IDLE_MEMORY_TRIM: &str = "idle-memory-trim";
pub(crate) const TRACK_FILTER: &str = "track-filter";
pub(crate) const TRACK_FILTER_HIDE: &str = "track-filter-hide";
pub(crate) const ENGLISH_SUBTITLES: &str = "english-subtitles";
pub(crate) const ENGLISH_SUBTITLES_ON_REQUEST: &str = "english-subtitles-on-request";

pub const EXPERIMENTS: [Experiment; 8] = [
    Experiment {
        name: IDLE_MEMORY_TRIM,
        title: "Release unused memory when idle",
        description: "On Linux, return unused memory to the OS after two minutes without playback or other work. The log shows the observed drop in process memory in MB. Keeps the segment cache. The next playback may take slightly longer to start.",
    },
    Experiment {
        name: "par2-repair",
        title: "Repair original articles with PAR2",
        description: "Repairs damaged files with their PAR2 recovery data when Arr replacement cannot, and checks degraded files before they fail. Repairs are stored on disk. Kernel and throughput validation is still pending; back up your config before enabling.",
    },
    Experiment {
        name: "win-floor",
        title: "Deeper read-ahead for large articles",
        description: "Files posted in articles of 2.1 MB or more may keep two articles per connection in flight, so one stream can use every connection. Faster sequential reads in testing; jumping backwards may start slower.",
    },
    Experiment {
        name: "weight-large",
        title: "Large articles use a whole connection",
        description: "Articles of 2.1 MB or more count as a full connection's pipeline, so a deep pipeline cannot stack them on one connection. Matters most with a high pipeline depth.",
    },
    Experiment {
        name: TRACK_FILTER,
        title: "Trim subtitle cue points",
        description: "When a Matroska file is imported, works out how to remove the cue points of its subtitle tracks from its index without moving a byte, keeping every track, and stores that with the file. While this is on, those files are served with the change applied through every way into them (WebDAV, /view, FUSE and STRM). Files imported while it was off are served unchanged.",
    },
    Experiment {
        name: TRACK_FILTER_HIDE,
        title: "Hide surplus subtitle tracks",
        description: "Needs \"Trim subtitle cue points\" on. When a Matroska file with more than 8 subtitle tracks is imported, works out how to hide all but its English subtitle tracks (the first one and any forced ones) without moving a byte, and stores that with the file. A file that cannot be patched that way gets the trim. While \"Trim subtitle cue points\" is on, those files are served with the change applied through every way into them (WebDAV, /view, FUSE and STRM), and a hidden track's blocks are hidden only where their bytes show they are. Files imported while it was off are served unchanged.",
    },
    Experiment {
        name: ENGLISH_SUBTITLES,
        title: "English subtitles as a separate file",
        description: "When an MKV is imported, reads only the blocks of its English text subtitle track, found through the file's index, and stores them as an SRT file. The SRT is listed beside the MKV as <name>.en.srt in /content and /completed-symlinks, so media servers can show it without reading the whole release. Imports take longer while the blocks are read. Files imported while this was off get no SRT.",
    },
    Experiment {
        name: ENGLISH_SUBTITLES_ON_REQUEST,
        title: "English subtitles made on request",
        description: "Needs \"English subtitles as a separate file\" on. Imports no longer read subtitle blocks, so they finish sooner. An MKV's SRT is made only when asked for through the API (POST /api/v1/files/{id}/subtitle), in the background, starting no new read while anything plays, and is then listed beside the MKV. SRTs already stored stay.",
    },
];

/// Keeps names from [`EXPERIMENTS`] once each; others (retired, or a typo) are dropped.
pub(super) fn known_experiments<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<String>, D::Error> {
    let names = Vec::<String>::deserialize(d)?;
    Ok(EXPERIMENTS
        .iter()
        .filter(|e| names.iter().any(|n| n == e.name))
        .map(|e| e.name.to_owned())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_subtitles_is_listed_and_off_by_default() {
        let experiment = EXPERIMENTS
            .iter()
            .find(|e| e.name == ENGLISH_SUBTITLES)
            .expect("the experiment is listed");
        assert_eq!(experiment.name, "english-subtitles");
        assert_eq!(experiment.title, "English subtitles as a separate file");
        assert!(experiment.description.contains("SRT"));
        assert!(
            !crate::config::Settings::default()
                .experiments
                .iter()
                .any(|e| e == ENGLISH_SUBTITLES)
        );
    }

    #[test]
    fn english_subtitles_on_request_is_listed_and_off_by_default() {
        let experiment = EXPERIMENTS
            .iter()
            .find(|e| e.name == ENGLISH_SUBTITLES_ON_REQUEST)
            .expect("the experiment is listed");
        assert_eq!(experiment.name, "english-subtitles-on-request");
        assert_eq!(experiment.title, "English subtitles made on request");
        assert!(
            experiment
                .description
                .contains("POST /api/v1/files/{id}/subtitle")
        );
        assert!(
            !crate::config::Settings::default()
                .experiments
                .iter()
                .any(|e| e == ENGLISH_SUBTITLES_ON_REQUEST)
        );
    }
}
