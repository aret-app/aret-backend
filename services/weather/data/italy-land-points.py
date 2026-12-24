"""The forecast cells on Italian land and coasts, written to italy-land-points.txt (one per line,
`i j`: column i, row j of weather-svc's cell grid, `forecast::Cell`).

Rows are 0.063° of latitude (7.0 km); each row's columns are 7.0 km wide at its edge nearer the
equator (the longitude step, rounded to 0.0001°, grows with latitude). So no place is more than
5 km from its cell's centre. Must match `forecast::lon_step` in Rust (a test checks a few cells).

Italian land is the union of the Protezione Civile's alert zones (any national criticality
bulletin's GeoJSON, CC BY 4.0: pcm-dpc/DPC-Bollettini-Criticita-Idrogeologica-Idraulica), which
cover exactly the territory. A cell is kept when its centre is on land, or when a corner of some
coastline or border lies in it, so coasts and islands of any size keep their forecast. Standard
library only. Run again only if the grid or the box changes:

    python3 italy-land-points.py <bulletin>.json > italy-land-points.txt
"""

import json
import math
import sys

LAT_STEP = 0.063
CELL_KM = 7.0
KM_PER_DEGREE = 111.32
WEST, SOUTH, EAST, NORTH = 6.6, 35.4, 18.6, 47.1


def lon_step(j):
    edge = min(abs(j * LAT_STEP), abs((j + 1) * LAT_STEP))
    return math.floor(CELL_KM / (KM_PER_DEGREE * math.cos(math.radians(edge))) * 1e4 + 0.5) / 1e4


def cell(x, y):
    j = math.floor(y / LAT_STEP)
    return math.floor(x / lon_step(j)), j


polygons = []  # (bounding box, rings)
for feature in json.load(open(sys.argv[1]))["features"]:
    geometry = feature["geometry"]
    parts = [geometry["coordinates"]] if geometry["type"] == "Polygon" else geometry["coordinates"]
    for rings in parts:
        xs = [p[0] for p in rings[0]]
        ys = [p[1] for p in rings[0]]
        polygons.append(((min(xs), min(ys), max(xs), max(ys)), [[(p[0], p[1]) for p in r] for r in rings]))


def in_ring(x, y, ring):
    inside = False
    for (x1, y1), (x2, y2) in zip(ring, ring[1:] + ring[:1]):
        if (y1 > y) != (y2 > y) and x < (x2 - x1) * (y - y1) / (y2 - y1) + x1:
            inside = not inside
    return inside


def on_land(x, y):
    return any(
        west <= x <= east and south <= y <= north
        and in_ring(x, y, rings[0]) and not any(in_ring(x, y, hole) for hole in rings[1:])
        for (west, south, east, north), rings in polygons
    )


kept = set()
for j in range(math.floor(SOUTH / LAT_STEP), math.floor(NORTH / LAT_STEP) + 1):
    step = lon_step(j)
    for i in range(math.floor(WEST / step), math.floor(EAST / step) + 1):
        if on_land((i + 0.5) * step, (j + 0.5) * LAT_STEP):
            kept.add((i, j))
# Every corner of every coastline brings its cell: coasts, and islands of any size
for _, rings in polygons:
    for ring in rings:
        for x, y in ring:
            kept.add(cell(x, y))
for i, j in sorted(kept, key=lambda p: (p[1], p[0])):
    print(i, j)
