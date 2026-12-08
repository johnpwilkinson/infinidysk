//! The import queue.

use infinidysk_core::track_filter::{CuesVariant, Keep};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Import queue choices; everything else is fixed by `infinidysk-lab:docs/import-policy.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Queue {
    /// Jobs importing at once, 1 to 10.
    pub concurrency: u8,
    /// Filename globs (`*`, `?`) dropped from imports on top of the built-in list.
    pub extra_blocklist: Vec<String>,
    /// Days an NZB is kept after nothing uses it anymore; 0 deletes it at once.
    pub nzb_retention_days: u32,
    /// The Cues the track filter's trim serves, worked out when a file is imported. Applies
    /// to imports after a change; files already imported keep theirs.
    pub served_cues: ServedCues,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            concurrency: 2,
            extra_blocklist: Vec::new(),
            nzb_retention_days: 30,
            served_cues: ServedCues::default(),
        }
    }
}

/// Which cue points the track filter's trim serves. A player waits before it starts in
/// proportion to the Cues it is served; fewer cue points start sooner but land a seek
/// further before the time asked for. Applies only while the `track-filter` experiment is
/// on and `track-filter-hide` is off: with hiding on, it is never used, not even for a file
/// that falls back to the trim.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct ServedCues {
    pub variant: ServedCuesVariant,
    /// Seconds between served cue points for `every`, and after the dense start for
    /// `dense-start`; 1 to 3600.
    pub every_s: u32,
    /// Seconds from the start in which `dense-start` serves every cue point; 0 to 36000.
    pub dense_start_s: u32,
    /// The longest spacing `budget` may choose, in seconds; 1 to 3600.
    pub budget_max_s: u32,
    /// Drop exactly `CueRelativePosition`, `CueDuration` and `CueBlockNumber` from each
    /// kept cue point's positions; everything else in them stays. No effect with `none`.
    pub lean: bool,
}

impl Default for ServedCues {
    fn default() -> Self {
        Self {
            variant: ServedCuesVariant::Trim,
            every_s: 10,
            dense_start_s: 600,
            budget_max_s: 15,
            lean: false,
        }
    }
}

/// Which cue points are served, once the subtitle cue points are removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ServedCuesVariant {
    /// Every video cue point: the trim as it is. A seek lands at most one keyframe gap
    /// early.
    #[default]
    Trim,
    /// The first video cue point, then one per `every_s` seconds. A seek lands under
    /// `every_s` plus one keyframe gap early.
    Every,
    /// Every video cue point for the first `dense_start_s` seconds, then one per
    /// `every_s`. A seek lands under `every_s` plus one keyframe gap early.
    DenseStart,
    /// One video cue point per spacing chosen from the file's length and size, at most
    /// `budget_max_s`. A seek lands under that spacing plus one keyframe gap early.
    Budget,
    /// No Cues: there are no Cues to seek by; the player finds its own way to a seek.
    None,
}

impl ServedCues {
    /// The Cues variant the queue's import rules take.
    #[must_use]
    pub fn variant(&self) -> CuesVariant {
        let ms = |s: u32| u64::from(s) * 1000;
        let keep = match self.variant {
            ServedCuesVariant::Trim => Keep::All,
            ServedCuesVariant::Every => Keep::Every {
                every_ms: ms(self.every_s),
            },
            ServedCuesVariant::DenseStart => Keep::DenseStart {
                dense_ms: ms(self.dense_start_s),
                every_ms: ms(self.every_s),
            },
            ServedCuesVariant::Budget => Keep::Budget {
                max_ms: ms(self.budget_max_s),
            },
            ServedCuesVariant::None => Keep::None,
        };
        CuesVariant {
            keep,
            lean: self.lean,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_served_cues_are_the_trim() {
        assert!(ServedCues::default().variant().is_trim());
        assert_eq!(
            Queue::default().served_cues.variant(),
            CuesVariant::default()
        );
    }

    #[test]
    fn each_variant_converts_in_ms() {
        let cues = |variant, lean| {
            ServedCues {
                variant,
                lean,
                ..ServedCues::default()
            }
            .variant()
        };
        assert_eq!(
            cues(ServedCuesVariant::Every, true),
            CuesVariant {
                keep: Keep::Every { every_ms: 10_000 },
                lean: true
            }
        );
        assert_eq!(
            cues(ServedCuesVariant::DenseStart, false).keep,
            Keep::DenseStart {
                dense_ms: 600_000,
                every_ms: 10_000
            }
        );
        assert_eq!(
            cues(ServedCuesVariant::Budget, false).keep,
            Keep::Budget { max_ms: 15_000 }
        );
        assert_eq!(cues(ServedCuesVariant::None, false).keep, Keep::None);
        assert!(!cues(ServedCuesVariant::Trim, true).is_trim());
    }

    #[test]
    fn variants_are_kebab_case() {
        let parsed: ServedCues =
            serde_json::from_str(r#"{"variant":"dense-start","lean":true}"#).unwrap();
        assert_eq!(parsed.variant, ServedCuesVariant::DenseStart);
        assert!(parsed.lean);
        assert_eq!(parsed.every_s, 10);
    }
}
