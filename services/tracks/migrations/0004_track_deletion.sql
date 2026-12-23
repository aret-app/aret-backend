-- Deleting one track (aret-app#63).

-- Tombstones of deleted tracks: the id, its owner and when, nothing else. Every write to a track id
-- checks this table, so a late batch, retried upload, GPX import or rename from a phone that was
-- offline can't bring a deleted track back (the API answers 410 Gone). Removed with the account
-- (`purge_user`) and after 90 days (`store::TOMBSTONE_RETENTION`).
CREATE TABLE deleted_tracks (
    id          uuid PRIMARY KEY,
    owner_id    uuid NOT NULL,
    deleted_at  timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX deleted_tracks_owner_idx ON deleted_tracks (owner_id);
CREATE INDEX deleted_tracks_deleted_at_idx ON deleted_tracks (deleted_at);
