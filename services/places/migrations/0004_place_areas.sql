-- Where each place is: comune, province (two-letter code too) and region, from OpenStreetMap's
-- administrative boundaries (aret-maps catalogue), so same-named places can be told apart
-- ("Monte Croce · Stazzema (LU), Toscana"). NULL when unknown: outside Italy, Valle d'Aosta's
-- province, and every place of a catalogue built before aret-maps added them.
ALTER TABLE places
    ADD COLUMN comune        text,
    ADD COLUMN province      text,
    ADD COLUMN province_code text,
    ADD COLUMN region        text;
