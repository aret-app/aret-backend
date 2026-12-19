-- Live tracks: the phone uploads points in batches while recording; a hike can be paused and
-- resumed later. Points and breaks get their own tables, the single source of truth for every
-- track; `tracks` keeps the summary and a geometry derived from the points.

-- Every recorded point. The primary key makes re-sent batches idempotent: a point with a time
-- already stored for the track is ignored.
CREATE TABLE track_points (
    track_id  uuid NOT NULL REFERENCES tracks (id) ON DELETE CASCADE,
    time      timestamptz NOT NULL,
    lat       double precision NOT NULL CHECK (lat BETWEEN -90 AND 90),
    lon       double precision NOT NULL CHECK (lon BETWEEN -180 AND 180),
    -- NULL when the phone had no elevation for this fix; stats skip it
    ele       double precision,
    -- Ground speed in m/s, when the phone reported one
    speed     double precision CHECK (speed >= 0),
    PRIMARY KEY (track_id, time)
);

-- Pauses of a hike (a rest, a night in a tent). Keyed by start time so a later batch can close an
-- ongoing break (`ended_at` NULL until then).
CREATE TABLE track_breaks (
    track_id    uuid NOT NULL REFERENCES tracks (id) ON DELETE CASCADE,
    started_at  timestamptz NOT NULL,
    ended_at    timestamptz CHECK (ended_at >= started_at),
    lat         double precision NOT NULL CHECK (lat BETWEEN -90 AND 90),
    lon         double precision NOT NULL CHECK (lon BETWEEN -180 AND 180),
    PRIMARY KEY (track_id, started_at)
);

-- Existing tracks were uploaded whole after the hike: completed, no route.
ALTER TABLE tracks
    ADD COLUMN completed   boolean NOT NULL DEFAULT true,
    -- What the hike follows: a tour id, an OSM route relation id, or a plan (empty ref)
    ADD COLUMN route_kind  text CHECK (route_kind IN ('tour', 'route', 'plan')),
    ADD COLUMN route_ref   text CHECK (char_length(route_ref) <= 200),
    ADD CONSTRAINT tracks_route_check CHECK ((route_kind IS NULL) = (route_ref IS NULL));

-- A live track may have a single point so far. `geom` is NULL until there are two points.
-- Its Z is filled where a point has no elevation (interpolated between the nearest known
-- elevations, 0 if none is known at all): the geometry is only for spatial queries; points,
-- elevations and stats always come from `track_points`.
ALTER TABLE tracks
    DROP CONSTRAINT tracks_point_count_check,
    ADD CONSTRAINT tracks_point_count_check CHECK (point_count >= 1),
    ALTER COLUMN geom DROP NOT NULL,
    ADD CONSTRAINT tracks_geom_check CHECK (point_count < 2 OR geom IS NOT NULL);

-- Points of existing tracks, from their geometry (M = Unix seconds, written with milliseconds).
-- Points with the same time collapse into one, as they would on upload now.
INSERT INTO track_points (track_id, time, lat, lon, ele)
SELECT tracks.id, to_timestamp(ST_M(dump.geom)), ST_Y(dump.geom), ST_X(dump.geom), ST_Z(dump.geom)
FROM tracks CROSS JOIN LATERAL ST_DumpPoints(tracks.geom) AS dump
ORDER BY tracks.id, dump.path
ON CONFLICT DO NOTHING;
UPDATE tracks
SET point_count = (SELECT count(*) FROM track_points WHERE track_points.track_id = tracks.id);

-- What the API returns as a track summary (`TrackSummary` in src/model.rs)
CREATE VIEW track_summaries AS
SELECT
    tracks.id, tracks.owner_id, tracks.title, tracks.started_at, tracks.ended_at,
    tracks.distance_m, tracks.ascent_m, tracks.descent_m, tracks.point_count, tracks.completed,
    CASE WHEN tracks.route_kind IS NOT NULL
         THEN jsonb_build_object('kind', tracks.route_kind, 'ref', tracks.route_ref)
    END AS route,
    (SELECT count(*) FROM track_breaks WHERE track_breaks.track_id = tracks.id)::integer
        AS break_count
FROM tracks;
