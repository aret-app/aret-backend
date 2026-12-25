-- A small line of each track for the cards of `GET /v1/tracks` (aret-app: past hikes that are only
-- on the account). Stored, not computed per request: a list of 100 tracks of 5,000 points would read
-- 500,000 points; with the column it reads 100 short JSON arrays.

-- At most 64 of the line's points, evenly spaced by index and always with the first and the last,
-- as [lon, lat] rounded to 5 decimals (about 1 m). NULL for a NULL line (fewer than 2 points).
CREATE FUNCTION track_preview(line geometry) RETURNS jsonb
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    SELECT jsonb_agg(
               jsonb_build_array(round(ST_X(dump.geom)::numeric, 5),
                                 round(ST_Y(dump.geom)::numeric, 5))
               ORDER BY dump.path)
    FROM ST_DumpPoints(line) AS dump
    WHERE dump.path[1] IN (
        SELECT 1 + round(step * (ST_NPoints(line) - 1) / 63.0)::integer
        FROM generate_series(0, 63) AS step)
$$;

-- Written with the geometry on every save and batch (`store::update_stats`); goes with the row.
ALTER TABLE tracks ADD COLUMN preview jsonb;
UPDATE tracks SET preview = track_preview(geom) WHERE geom IS NOT NULL;

CREATE OR REPLACE VIEW track_summaries AS
SELECT
    tracks.id, tracks.owner_id, tracks.title, tracks.started_at, tracks.ended_at,
    tracks.distance_m, tracks.ascent_m, tracks.descent_m, tracks.point_count, tracks.completed,
    CASE WHEN tracks.route_kind IS NOT NULL
         THEN jsonb_build_object('kind', tracks.route_kind, 'ref', tracks.route_ref)
    END AS route,
    (SELECT count(*) FROM track_breaks WHERE track_breaks.track_id = tracks.id)::integer
        AS break_count,
    tracks.preview
FROM tracks;
