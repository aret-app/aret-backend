-- "Routes near a place" measured distances on the spheroid (geography) along every point of every
-- candidate line, three times per route: ~380 ms for one search near Pania della Croce (59 lines,
-- 77,000 points). The same lines kept once in a flat projection in metres answer in 11-20 ms.
-- ETRS89-LAEA (EPSG:3035) covers all of Italy within 0.7 % (Sicily; 0.1 % in the Alps).
ALTER TABLE routes
    ADD COLUMN geom_m geometry(MultiLineString, 3035)
    GENERATED ALWAYS AS (ST_Transform(geom, 3035)) STORED;
CREATE INDEX routes_geom_m_idx ON routes USING gist (geom_m);
DROP INDEX routes_geog_idx;
