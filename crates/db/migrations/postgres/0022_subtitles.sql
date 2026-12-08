-- An English SRT file made at import from an MKV's own subtitle blocks, listed beside
-- the file as `<stem>.en.srt`: the blob holding it (kind 3) and its size in bytes. Both
-- are NULL for files without one. No foreign key: the blob is deleted with its item.
ALTER TABLE items ADD COLUMN subtitle_blob UUID;
ALTER TABLE items ADD COLUMN subtitle_size BIGINT;
-- Finds the item holding a subtitle blob when blobs are checked for references.
CREATE INDEX items_subtitle_blob ON items (subtitle_blob) WHERE subtitle_blob IS NOT NULL;
