-- Aret doesn't tell hikers where to find drinking water (springs, fountains): it can't vouch for a
-- source being there, flowing or safe. Water points are no longer loaded from the catalogue, so the
-- column that described them goes too.
DELETE FROM places WHERE kind = 'water';
ALTER TABLE places DROP COLUMN drinking_water;
