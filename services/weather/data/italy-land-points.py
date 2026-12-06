"""The forecast grid's points on Italian land, written to italy-land-points.txt (one per line,
`i j`: the point at longitude i × 0.15°, latitude j × 0.15°, over the box 6.6–18.6 E, 35.4–47.1 N).

Italian land is the union of the Protezione Civile's alert zones (any national criticality
bulletin's GeoJSON, CC BY 4.0: pcm-dpc/DPC-Bollettini-Criticita-Idrogeologica-Idraulica), which
cover exactly the territory. A point is kept when it's on land, or when it's the nearest point to
some corner of a coastline, so coasts and islands of any size keep their forecast. Standard library only. Run again only if the step or the box changes:

    python3 italy-land-points.py <bulletin>.json > italy-land-points.txt
"""

import json
import math
import sys

STEP = 0.15
WEST, SOUTH, EAST, NORTH = 6.6, 35.4, 18.6, 47.1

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
for j in range(math.floor(SOUTH / STEP), math.ceil(NORTH / STEP) + 1):
    for i in range(math.floor(WEST / STEP), math.ceil(EAST / STEP) + 1):
        if on_land(i * STEP, j * STEP):
            kept.add((i, j))
# Every corner of every coastline brings its nearest point: coasts, and islands of any size
for _, rings in polygons:
    for ring in rings:
        for x, y in ring:
            kept.add((round(x / STEP), round(y / STEP)))
for i, j in sorted(kept, key=lambda p: (p[1], p[0])):
    print(i, j)
