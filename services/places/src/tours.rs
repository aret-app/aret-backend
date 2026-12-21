//! Tours to a place: ready-to-walk round trips from an accessible start (aret-backend#24).
//!
//! A hiker searching "Pania della Croce" wants a few complete outings, each from a car park or a
//! village to the top and back, with round-trip totals, not the whole trail network. Using the
//! [`Network`] of marked trails (joined only where routes really meet):
//!
//! - **Starts:** car parks and trailheads within 300 m of a trail, villages within 800 m.
//! - **Way up:** the least effort from the start through the network to the place.
//! - **Loop:** a second search that avoids the way up; if it shares at most 30% of it and takes at
//!   most 1.5 times as long, the tour goes up one way and down the other. Otherwise it's an
//!   out-and-back.
//! - **Totals:** distance, climbing and DIN 33466 time per direction (as the catalogue); difficulty
//!   is the hardest along the way, and "unknown" if any stretch's is unknown.
//! - Up to `limit` tours from starts at least 1 km apart, quickest first.

use crate::network::{self, Network, Part, Reach, Step};

/// (longitude, latitude) points, or (distance, elevation) samples.
type Points = Vec<(f64, f64)>;

/// Furthest one-way effort considered, in hours of the network's additive effort (distance time +
/// climbing time), which runs higher than DIN 33466's walking time: 9 h is about 6–6.5 h of
/// walking one way, enough for the long classics (Fornovolasco to Pania della Croce).
pub const MAX_ONE_WAY_H: f64 = 9.0;
/// Starts closer than this give the same tour.
const DISTINCT_STARTS_M: f64 = 1_000.0;
/// A way down may share at most this share of the way up to count as a loop.
const LOOP_MAX_OVERLAP: f64 = 0.3;
/// ... and take at most this many times the way up's effort.
const LOOP_MAX_LONGER: f64 = 1.5;
/// Extra cost of the way up's edges when looking for a different way down.
const LOOP_PENALTY: f64 = 4.0;
/// For a place no tour reaches, tours come near it from network points within this distance.
pub const NEAR_RADIUS_M: f64 = 3_000.0;
/// At most this many points to come near from (one network search each, plus the loops' searches).
const MAX_APPROACHES: usize = 3;
/// Points to come near from at least this far apart.
const DISTINCT_APPROACHES_M: f64 = 500.0;

/// What kind of start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessKind {
    /// Car park or trailhead.
    CarPark,
    /// Village, town or hamlet.
    Village,
}

impl AccessKind {
    /// Car parks before villages at the same effort.
    fn rank(self) -> u8 {
        match self {
            Self::CarPark => 0,
            Self::Village => 1,
        }
    }
}

/// A place a tour can start from, attached to the network.
#[derive(Debug, Clone, PartialEq)]
pub struct Access {
    /// Places id, e.g. `way/123`.
    pub id: String,
    /// "Piglionico", "car park near Levigliani".
    pub name: String,
    /// Car park or village.
    pub kind: AccessKind,
    /// Where it is.
    pub position: (f64, f64),
    /// The network node it is attached to.
    pub node: usize,
}

/// One way between the start and the place, as walked up.
#[derive(Debug, Clone, PartialEq)]
pub struct Leg {
    /// Points from the start to the top.
    pub line: Vec<(f64, f64)>,
    /// (distance from the start in metres, elevation in metres).
    pub profile: Vec<(f64, f64)>,
    /// Routes followed, in order (e.g. "CAI 7", "CAI 126").
    pub via: Vec<String>,
    /// Their relation ids.
    pub route_ids: Vec<i64>,
    /// Hardest difficulty along it.
    pub difficulty: String,
    /// The difficulty stretch by stretch, along `profile`'s distances.
    pub grades: Vec<Graded>,
    /// Length in metres.
    pub length_m: f64,
    /// Climbing walking up.
    pub ascent_m: f64,
    /// Descending walking up.
    pub descent_m: f64,
    /// Elevation at the start.
    pub start_ele: f64,
    /// Elevation at the top.
    pub top_ele: f64,
    /// Highest point.
    pub max_ele: f64,
    /// Network edges used, with the metres walked on each (to find a different way down).
    used: Vec<(usize, f64)>,
}

/// A stretch with one difficulty (the hardest of the routes running along it).
#[derive(Debug, Clone, PartialEq)]
pub struct Graded {
    /// Where it starts, in metres from the start of the leg (or tour).
    pub from_m: f64,
    /// Where it ends.
    pub to_m: f64,
    /// CAI grade from OpenStreetMap (T, E, EE, EEA…) or "unknown".
    pub difficulty: String,
}

/// How the tour comes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// Back the same way.
    OutAndBack,
    /// Down another way to the same start.
    Loop,
}

/// A round trip from a start to the place and back.
#[derive(Debug, Clone, PartialEq)]
pub struct Tour {
    /// Out-and-back or loop.
    pub shape: Shape,
    /// Where it starts and ends.
    pub start: Access,
    /// Way up.
    pub up: Leg,
    /// Way down for a loop (stored as walked up; walk it backwards).
    pub down: Option<Leg>,
    /// Round-trip distance in metres.
    pub length_m: f64,
    /// Round-trip climbing.
    pub ascent_m: f64,
    /// Round-trip descending.
    pub descent_m: f64,
    /// Walking time in minutes, DIN 33466, no breaks.
    pub duration_min: u32,
    /// Hardest difficulty of the tour.
    pub difficulty: String,
    /// Highest point reached.
    pub max_ele: f64,
    /// Only for a tour that doesn't reach the place ([`tours_near`]): where it comes closest.
    pub approach: Option<Approach>,
}

/// Where a tour comes closest to a place it doesn't reach.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Approach {
    /// Straight-line metres from there to the place.
    pub offset_m: f64,
    /// Metres from the tour's start (the way out, for an out-and-back).
    pub distance_m: f64,
    /// (longitude, latitude).
    pub position: (f64, f64),
    /// Elevation in metres.
    pub ele: f64,
}

/// The tours from `starts` to `place`, quickest first.
pub fn tours(
    network: &Network,
    starts: &[Access],
    place: (f64, f64),
    reach_m: f64,
    limit: usize,
) -> Vec<Tour> {
    let mut tours: Vec<Tour> = Vec::new();
    if let Some(target) = network.snap(place, reach_m) {
        pick(network, starts, target, place, limit, &mut tours);
    }
    tours.sort_by_key(|tour| tour.duration_min);
    tours
}

/// For a place no tour reaches: the tours to the points of the network closest to it (within
/// [`NEAR_RADIUS_M`], straight line), quickest first, each with its [`Approach`]. Tries the
/// closest point first, then up to [`MAX_APPROACHES`] in all, at least [`DISTINCT_APPROACHES_M`]
/// apart: a few ways to come near, not many tours to the same spot.
pub fn tours_near(
    network: &Network,
    starts: &[Access],
    place: (f64, f64),
    limit: usize,
) -> Vec<Tour> {
    let mut approaches: Vec<network::Snap> = Vec::new();
    for snap in network.closest_points(place, NEAR_RADIUS_M) {
        if approaches.len() >= MAX_APPROACHES {
            break;
        }
        let distinct = approaches
            .iter()
            .all(|a| network::distance(a.point, snap.point) >= DISTINCT_APPROACHES_M);
        if distinct {
            approaches.push(snap);
        }
    }
    // The same picking order whatever `limit` is: a longer list holds every shorter one, so the
    // detail (asked with the longest) finds each listed tour
    let mut tours: Vec<Tour> = Vec::new();
    for target in approaches {
        pick(network, starts, target, place, limit, &mut tours);
    }
    for tour in &mut tours {
        tour.approach = approach(tour, place);
    }
    tours.sort_by_key(|tour| tour.duration_min);
    tours
}

/// Where a tour passes closest to `place`.
fn approach(tour: &Tour, place: (f64, f64)) -> Option<Approach> {
    let track = crate::detail::track(tour);
    let near = network::nearest_on_line(place, &track.line)?;
    Some(Approach {
        offset_m: near.offset_m,
        distance_m: near.distance_m,
        position: near.point,
        ele: network::elevation_at(&track.profile, near.distance_m)?,
    })
}

/// Adds to `tours`, up to `limit`, the tours from `starts` to `target` (whose place is `place`),
/// from starts at least 1 km from those already there; the quickest starts first.
fn pick(
    network: &Network,
    starts: &[Access],
    target: network::Snap,
    place: (f64, f64),
    limit: usize,
    tours: &mut Vec<Tour>,
) {
    if tours.len() >= limit {
        return; // full: no search
    }
    let reach = network.reach(target, MAX_ONE_WAY_H, &[], 1.0);

    let mut candidates: Vec<&Access> = starts
        .iter()
        .filter(|start| reach.hours(start.node).is_finite())
        .collect();
    candidates.sort_by(|a, b| {
        reach
            .hours(a.node)
            .total_cmp(&reach.hours(b.node))
            .then(a.kind.rank().cmp(&b.kind.rank()))
    });

    for start in candidates {
        if tours.len() >= limit {
            break;
        }
        if network::distance(start.position, place) < 1.0 {
            continue; // the place is this car park or village itself: nothing to walk
        }
        let too_close = tours
            .iter()
            .any(|t| network::distance(t.start.position, start.position) < DISTINCT_STARTS_M);
        if too_close {
            continue;
        }
        let Some(up) = leg(network, &reach, start.node) else {
            continue;
        };
        if up.top_ele <= up.start_ele {
            continue; // a walk down to the place, not up
        }
        tours.push(match different_way_down(network, target, start.node, &up) {
            Some(down) => loop_tour(start, up, down),
            None => out_and_back(start, up),
        });
    }
}

/// A second way between the start and the place that avoids the way up, if there is a good one.
fn different_way_down(
    network: &Network,
    target: network::Snap,
    start: usize,
    up: &Leg,
) -> Option<Leg> {
    let up_edges: Vec<usize> = up.used.iter().map(|&(edge, _)| edge).collect();
    let reach = network.reach(
        target,
        MAX_ONE_WAY_H * LOOP_MAX_LONGER,
        &up_edges,
        LOOP_PENALTY,
    );
    let other = leg(network, &reach, start)?;
    // Metres both ways walk on the same edges (a partial edge counts only the part walked)
    let shared: f64 = other
        .used
        .iter()
        .filter_map(|&(edge, metres)| {
            up.used
                .iter()
                .find(|&&(e, _)| e == edge)
                .map(|&(_, up_metres)| metres.min(up_metres))
        })
        .sum();
    let effort = |leg: &Leg| network::effort_hours(leg.length_m, leg.ascent_m, leg.descent_m);
    let different = shared <= LOOP_MAX_OVERLAP * up.length_m;
    (different && effort(&other) <= LOOP_MAX_LONGER * effort(up)).then_some(other)
}

/// The way from `start` to the target as a leg: the path's edges, then the partial stretch.
fn leg(network: &Network, reach: &Reach, start: usize) -> Option<Leg> {
    let steps = network.path(reach, start)?;
    let mut builder = LegBuilder::default();
    let mut node = start;
    for &Step { edge, forward } in &steps {
        let e = &network.edges[edge];
        let (line, profile): (Points, Points) = if forward {
            (e.line.clone(), e.profile.clone())
        } else {
            (
                e.line.iter().rev().copied().collect(),
                e.profile
                    .iter()
                    .rev()
                    .map(|&(d, el)| (e.length_m - d, el))
                    .collect(),
            )
        };
        builder.add(&line, &profile, edge, network);
        node = if forward { e.b } else { e.a };
    }
    // Last stretch: along the target's edge from `node` to the target point
    let target = reach.target;
    let e = &network.edges[target.edge];
    let (from_a, from_b) = network::split_edge(e, target.distance_m);
    let along = network::cumulative(&e.line);
    let (part, mut line): (Part, Vec<(f64, f64)>) = if node == e.a {
        let points = e
            .line
            .iter()
            .zip(&along)
            .take_while(|&(_, &d)| d < target.distance_m)
            .map(|(&p, _)| p)
            .collect();
        (from_a, points)
    } else {
        let points = e
            .line
            .iter()
            .zip(&along)
            .rev()
            .take_while(|&(_, &d)| d > target.distance_m)
            .map(|(&p, _)| p)
            .collect();
        (from_b, points)
    };
    line.push(target.point);
    builder.add_part(&line, &part, target.edge, network);
    builder.finish()
}

#[derive(Default)]
struct LegBuilder {
    line: Vec<(f64, f64)>,
    profile: Vec<(f64, f64)>,
    via: Vec<String>,
    route_ids: Vec<i64>,
    grades: Vec<Graded>,
    used: Vec<(usize, f64)>,
}

impl LegBuilder {
    fn append(&mut self, line: &[(f64, f64)], profile: &[(f64, f64)]) {
        let offset = self.profile.last().map_or(0.0, |&(d, _)| d);
        let skip_point = usize::from(!self.line.is_empty());
        let skip_sample = usize::from(!self.profile.is_empty());
        self.line.extend(line.iter().skip(skip_point));
        self.profile.extend(
            profile
                .iter()
                .skip(skip_sample)
                .map(|&(d, e)| (offset + d, e)),
        );
    }

    fn add(&mut self, line: &[(f64, f64)], profile: &[(f64, f64)], edge: usize, network: &Network) {
        let metres = profile.last().map_or(0.0, |&(d, _)| d);
        let from_m = self.profile.last().map_or(0.0, |&(d, _)| d);
        self.append(line, profile);
        let to_m = self.profile.last().map_or(0.0, |&(d, _)| d);
        // A stretch of (almost) no length, where a way arrives at the target's own edge end,
        // walks none of that edge
        if metres >= 1.0 {
            self.used.push((edge, metres));
            self.note_routes(network, edge, from_m, to_m);
        }
    }

    fn add_part(&mut self, line: &[(f64, f64)], part: &Part, edge: usize, network: &Network) {
        let start = part.profile.first().map_or(0.0, |&(d, _)| d);
        let profile: Vec<(f64, f64)> = part.profile.iter().map(|&(d, e)| (d - start, e)).collect();
        self.add(line, &profile, edge, network);
    }

    /// Follows the same route through shared stretches when it can, so "via" stays short.
    fn note_routes(&mut self, network: &Network, edge: usize, from_m: f64, to_m: f64) {
        let routes = &network.edges[edge].routes;
        let current = self.route_ids.last().copied();
        // Keep following the current route; otherwise prefer a numbered CAI route over a
        // long-distance trail sharing the stretch ("CAI 126" says more than a 300 km Cammino)
        let route = routes
            .iter()
            .find(|r| Some(r.osm_id) == current)
            .or_else(|| routes.iter().find(|r| r.label.starts_with("CAI ")))
            .unwrap_or(&routes[0]);
        if Some(route.osm_id) != current {
            self.route_ids.push(route.osm_id);
            self.via.push(route.label.clone());
        }
        // The stretch's difficulty: the hardest known among its routes, else unknown
        let stretch = routes
            .iter()
            .map(|r| r.difficulty.as_str())
            .filter(|d| *d != "unknown")
            .fold(None::<String>, |acc, d| {
                Some(acc.map_or(d.to_owned(), |a| hardest(&a, d)))
            });
        let difficulty = stretch.unwrap_or_else(|| "unknown".to_owned());
        match self.grades.last_mut() {
            Some(last) if last.difficulty == difficulty => last.to_m = to_m,
            _ => self.grades.push(Graded {
                from_m,
                to_m,
                difficulty,
            }),
        }
    }

    fn finish(self) -> Option<Leg> {
        let (&(_, start_ele), &(length_m, top_ele)) = (self.profile.first()?, self.profile.last()?);
        let elevations: Vec<f64> = self.profile.iter().map(|&(_, e)| e).collect();
        let (ascent_m, descent_m) = network::climb(&elevations);
        let difficulty = self
            .grades
            .iter()
            .fold(None::<String>, |acc, g| {
                Some(acc.map_or(g.difficulty.clone(), |a| hardest(&a, &g.difficulty)))
            })
            .unwrap_or_else(|| "unknown".to_owned());
        Some(Leg {
            line: self.line,
            profile: self.profile,
            via: self.via,
            route_ids: self.route_ids,
            difficulty,
            grades: self.grades,
            length_m,
            ascent_m,
            descent_m,
            start_ele,
            top_ele,
            max_ele: elevations.iter().copied().fold(f64::MIN, f64::max),
            used: self.used,
        })
    }
}

fn out_and_back(start: &Access, up: Leg) -> Tour {
    Tour {
        shape: Shape::OutAndBack,
        start: start.clone(),
        length_m: 2.0 * up.length_m,
        // Up climbs the ascent and the dips; back climbs out of the dips again
        ascent_m: up.ascent_m + up.descent_m,
        descent_m: up.ascent_m + up.descent_m,
        duration_min: walking_minutes(up.length_m, up.ascent_m, up.descent_m)
            + walking_minutes(up.length_m, up.descent_m, up.ascent_m),
        difficulty: up.difficulty.clone(),
        max_ele: up.max_ele,
        up,
        down: None,
        approach: None,
    }
}

fn loop_tour(start: &Access, up: Leg, down: Leg) -> Tour {
    Tour {
        shape: Shape::Loop,
        start: start.clone(),
        length_m: up.length_m + down.length_m,
        // `down` is stored as walked up: walking it down swaps its climbs and descents
        ascent_m: up.ascent_m + down.descent_m,
        descent_m: up.descent_m + down.ascent_m,
        duration_min: walking_minutes(up.length_m, up.ascent_m, up.descent_m)
            + walking_minutes(down.length_m, down.descent_m, down.ascent_m),
        difficulty: hardest(&up.difficulty, &down.difficulty),
        max_ele: up.max_ele.max(down.max_ele),
        up,
        down: Some(down),
        approach: None,
    }
}

/// The harder of two difficulties; "unknown" if either is unknown (never assume a stretch is easy).
pub fn hardest(a: &str, b: &str) -> String {
    let rank = |grade: &str| match grade {
        "T" => Some(0),
        "E" => Some(1),
        "EE" => Some(2),
        g if g.starts_with("EEA") => Some(3),
        _ => None,
    };
    match (rank(a), rank(b)) {
        (Some(x), Some(y)) => (if x >= y { a } else { b }).to_owned(),
        _ => "unknown".to_owned(),
    }
}

/// DIN 33466 walking time in minutes, rounded to 5 (same rule as the catalogue, aret-maps#5).
pub fn walking_minutes(length_m: f64, ascent_m: f64, descent_m: f64) -> u32 {
    let horizontal_h = length_m / 4000.0;
    let vertical_h = ascent_m / 300.0 + descent_m / 500.0;
    let hours = horizontal_h.max(vertical_h) + horizontal_h.min(vertical_h) / 2.0;
    // Never "0 min" for a walk that exists: the shortest is 5 (the rain forecast refuses 0)
    let steps = (hours * 12.0)
        .round()
        .max(if hours > 0.0 { 1.0 } else { 0.0 });
    (steps * 5.0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::tests::{route, straight};

    fn village(network: &Network, at: (f64, f64), name: &str) -> Access {
        Access {
            id: format!("node/{name}"),
            name: name.to_owned(),
            kind: AccessKind::Village,
            position: at,
            node: network
                .nodes
                .iter()
                .position(|&p| p == at)
                .expect("start on a node"),
        }
    }

    #[test]
    fn chains_routes_from_a_village_to_the_summit() {
        // CAI 1 from the village to a junction, CAI 2 from the junction to the summit
        let network = Network::build(&[
            straight(1, (10.3, 44.0), 5, 500.0, 50.0),
            straight(2, (10.3, 44.004), 6, 700.0, 60.0),
        ]);
        let start = village(&network, (10.3, 44.0), "Valley");
        let found = tours(&network, &[start], (10.3, 44.009), 200.0, 6);
        assert_eq!(found.len(), 1);
        let tour = &found[0];
        assert_eq!(tour.shape, Shape::OutAndBack);
        assert_eq!(tour.up.via, vec!["CAI 1", "CAI 2"]);
        assert_eq!(tour.up.start_ele, 500.0);
        assert_eq!(tour.up.top_ele, 1000.0);
        assert_eq!(tour.ascent_m, 500.0);
        assert!(
            (tour.length_m - 2.0 * 1000.6).abs() < 10.0,
            "{}",
            tour.length_m
        );
    }

    #[test]
    fn a_second_way_down_makes_a_loop() {
        // Two separate routes from the same village to the same summit
        let west = vec![
            (10.3, 44.0),
            (10.298, 44.003),
            (10.298, 44.006),
            (10.3, 44.009),
        ];
        let east = vec![
            (10.3, 44.0),
            (10.302, 44.003),
            (10.302, 44.006),
            (10.3, 44.009),
        ];
        let network = Network::build(&[route(1, west, 500.0, 150.0), route(2, east, 500.0, 150.0)]);
        let start = village(&network, (10.3, 44.0), "Valley");
        let found = tours(&network, &[start], (10.3, 44.009), 200.0, 6);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].shape, Shape::Loop);
        let down = found[0].down.as_ref().expect("a way down");
        let mut ways = vec![found[0].up.via[0].clone(), down.via[0].clone()];
        ways.sort();
        assert_eq!(ways, vec!["CAI 1", "CAI 2"]);
    }

    #[test]
    fn never_crosses_a_gap_between_routes() {
        // CAI 2 to the summit starts 40 m from where CAI 1 ends: they don't connect
        let network = Network::build(&[
            straight(1, (10.3, 44.0), 5, 500.0, 50.0),
            straight(2, (10.3005, 44.004), 6, 700.0, 60.0),
        ]);
        let start = village(&network, (10.3, 44.0), "Valley");
        assert!(tours(&network, &[start], (10.3005, 44.009), 200.0, 6).is_empty());
    }

    #[test]
    fn comes_as_close_as_the_network_goes() {
        // CAI 1 climbs from the village and ends ~667 m south of the peak
        let network = Network::build(&[straight(1, (10.3, 44.0), 5, 500.0, 50.0)]);
        let start = village(&network, (10.3, 44.0), "Valley");
        let peak = (10.3, 44.010);
        let starts = std::slice::from_ref(&start);
        assert!(tours(&network, starts, peak, 200.0, 6).is_empty());

        let near = tours_near(&network, starts, peak, 6);
        assert_eq!(near.len(), 1);
        let tour = &near[0];
        assert_eq!(tour.up.top_ele, 700.0);
        let approach = tour.approach.expect("where it comes closest");
        let end = (10.3, 44.004);
        assert!((approach.offset_m - network::distance(end, peak)).abs() < 1.0);
        assert!(
            (approach.offset_m - 667.0).abs() < 2.0,
            "{}",
            approach.offset_m
        );
        assert!(network::distance(approach.position, end) < 1.0);
        assert!((approach.distance_m - tour.up.length_m).abs() < 1.0);
        assert_eq!(approach.ele, 700.0);
    }

    #[test]
    fn comes_near_from_a_few_distinct_points_closest_first() {
        // CAI 1 ends ~667 m south of the peak; CAI 2, from another village, ends ~560 m east
        let east: Vec<(f64, f64)> = (0..14)
            .map(|i| (10.320 - 0.001 * f64::from(i), 44.010))
            .collect();
        let network = Network::build(&[
            straight(1, (10.3, 44.0), 5, 500.0, 50.0),
            route(2, east, 600.0, 30.0),
        ]);
        let starts = [
            village(&network, (10.3, 44.0), "South"),
            village(&network, (10.32, 44.010), "East"),
        ];
        let peak = (10.3, 44.010);
        let near = tours_near(&network, &starts, peak, 6);
        assert_eq!(near.len(), 2);
        let mut offsets: Vec<f64> = near
            .iter()
            .map(|t| t.approach.expect("approach").offset_m.round())
            .collect();
        offsets.sort_by(f64::total_cmp);
        assert!((offsets[0] - 560.0).abs() < 5.0, "{offsets:?}");
        assert!((offsets[1] - 667.0).abs() < 5.0, "{offsets:?}");

        // With room for one, the closest point's tour; a longer list holds it (the detail's lookup)
        let one = tours_near(&network, &starts, peak, 1);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].start.name, "East");
        assert!(near.iter().any(|t| t.start.id == one[0].start.id));
    }

    #[test]
    fn nothing_near_beyond_the_radius() {
        let network = Network::build(&[straight(1, (10.3, 44.0), 5, 500.0, 50.0)]);
        let start = village(&network, (10.3, 44.0), "Valley");
        // ~4.4 km north of the route's end
        assert!(tours_near(&network, &[start], (10.3, 44.044), 6).is_empty());
    }

    #[test]
    fn a_reached_place_has_no_approach() {
        let network = Network::build(&[straight(1, (10.3, 44.0), 5, 500.0, 50.0)]);
        let start = village(&network, (10.3, 44.0), "Valley");
        let found = tours(&network, &[start], (10.3, 44.004), 200.0, 6);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].approach, None);
    }

    #[test]
    fn hardest_difficulty_and_unknown_wins() {
        assert_eq!(hardest("E", "EE"), "EE");
        assert_eq!(hardest("EEA:F", "E"), "EEA:F");
        assert_eq!(hardest("T", "unknown"), "unknown");
    }

    #[test]
    fn walking_time_is_din_33466() {
        // 1 km and +450 m: 1.5 h + 0.25 h / 2 = 1 h 37.5 → 1 h 40
        assert_eq!(walking_minutes(1000.0, 450.0, 0.0), 100);
        // 100 m from a car park: 1.5 minutes
        assert_eq!(walking_minutes(100.0, 5.0, 0.0), 5);
        assert_eq!(walking_minutes(0.0, 0.0, 0.0), 0);
    }

    #[test]
    fn no_tour_from_the_place_to_itself() {
        // A car park 40 m off the path, reached from its foot: searched for itself, it gave a
        // "tour" of a few metres that took 0 minutes
        let network = Network::build(&[straight(1, (10.3, 44.0), 5, 500.0, 50.0)]);
        let car_park = Access {
            kind: AccessKind::CarPark,
            position: (10.3005, 44.001),
            ..village(&network, (10.3, 44.0), "Piglionico")
        };
        let alone = std::slice::from_ref(&car_park);
        assert!(tours(&network, alone, car_park.position, 200.0, 6).is_empty());
        // From elsewhere, the same car park is still a start
        assert_eq!(
            tours(&network, &[car_park], (10.3, 44.004), 200.0, 6).len(),
            1
        );
    }
}
