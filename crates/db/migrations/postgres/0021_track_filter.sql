-- What the import worked out for a video file's subtitle tracks with the track-filter
-- experiment on: a track-filter blob (kind 3) holding its patch (the trim of subtitle
-- cue points, or with the hiding option the patch that hides surplus subtitle tracks), or
-- why the file gets none. NULL when nothing was worked out. No
-- foreign key, as repair_coverage.meta_blob: deleting the item deletes the blob, and the
-- cleanup of unused blobs counts this reference.
ALTER TABLE items ADD COLUMN track_filter_blob UUID;
CREATE INDEX items_track_filter_blob ON items (track_filter_blob) WHERE track_filter_blob IS NOT NULL;
