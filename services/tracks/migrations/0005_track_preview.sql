-- A small line of each track for the cards of `GET /v1/tracks` (aret-app: past hikes that are only
-- on the account). Stored, not computed per request: a list of 100 tracks of 5,000 points would read
-- 500,000 points; with the column it reads 100 short JSON arrays.

-- The line simplified with Douglas–Peucker at 5 m (about a phone's GPS accuracy: every bend that
-- leaves the straight line by more, switchbacks included, keeps its corner), as [lon, lat] rounded
-- to 5 decimals (about 1 m). Longitudes are scaled by cos(latitude) of the start first, so the
-- tolerance is 5 m in every direction. At most 1,000 points, evenly picked by index, against
-- pathological input (GPS noise of many metres at one fix a second). NULL for a NULL line.
CREATE FUNCTION track_preview(line geometry) RETURNS jsonb
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
AS $$
    WITH squeeze AS (
        SELECT greatest(cos(radians(ST_Y(ST_StartPoint(line)))), 0.01) AS across
    ), simple AS (
        -- 111,320 m per degree of latitude; `true` keeps a line that collapses (a hiker standing still)
        SELECT ST_Scale(ST_Simplify(ST_Scale(ST_Force2D(line), across, 1), 5 / 111320.0, true),
                        1 / across, 1) AS geom
        FROM squeeze
    ), sized AS (
        SELECT geom, ST_NPoints(geom) AS total, least(ST_NPoints(geom), 1000) AS kept FROM simple
    )
    SELECT jsonb_agg(
               jsonb_build_array(round(ST_X(point)::numeric, 5), round(ST_Y(point)::numeric, 5))
               ORDER BY step)
    FROM sized, generate_series(0, sized.kept - 1) AS step,
         ST_PointN(sized.geom, 1 + round(step * (sized.total - 1) / (sized.kept - 1.0))::integer)
             AS point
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
