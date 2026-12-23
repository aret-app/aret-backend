//! Rain along a route (aret-backend#27): when the hiker reaches each point at their pace, and the
//! forecast there for that hour.
//!
//! Arrival times share out the route's DIN 33466 walking time (the time on the route cards) by
//! each stretch's own DIN effort, so a climb takes longer than the same distance on the flat. The
//! hiker's pace factor scales it; the phone computes it from the hiker's own tracks, so the tracks
//! never leave the phone (design doc).

use geo::Distance;
use geo::Haversine;
use time::OffsetDateTime;

use crate::forecast::Grid;
use crate::schema::{RouteMoment, RouteSample};

/// Distance between samples, metres.
pub const SAMPLE_STEP_M: f64 = 500.0;
/// Most points accepted.
pub const MAX_POINTS: usize = 20_000;
/// Longest route accepted, metres: bounds the samples (one every 500 m) a request can ask for.
pub const MAX_LENGTH_M: f64 = 500_000.0;
/// Accepted pace factors.
pub const PACE_RANGE: std::ops::RangeInclusive<f64> = 0.5..=3.0;
/// Rain counts as likely from this chance on, percent.
pub const LIKELY_PCT: f64 = 50.0;
/// Elevation changes smaller than this are GPS or model noise, not climbing.
const CLIMB_THRESHOLD_M: f64 = 3.0;
/// Walking speed on the flat (DIN 33466), metres per hour.
const FLAT_M_PER_H: f64 = 4000.0;
/// Climbing speed (DIN 33466), metres per hour.
const UP_M_PER_H: f64 = 300.0;
/// Descending speed (DIN 33466), metres per hour.
const DOWN_M_PER_H: f64 = 500.0;

/// A route point: longitude, latitude, elevation if known.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    /// Longitude.
    pub lon: f64,
    /// Latitude.
    pub lat: f64,
    /// Elevation, metres.
    pub ele: Option<f64>,
}

/// Reads `[lon, lat]` / `[lon, lat, ele]` arrays.
pub fn parse_points(raw: &[Vec<f64>]) -> Result<Vec<Point>, String> {
    if !(2..=MAX_POINTS).contains(&raw.len()) {
        return Err(format!("a route needs between 2 and {MAX_POINTS} points"));
    }
    let points: Vec<Point> = raw
        .iter()
        .enumerate()
        .map(|(index, values)| {
            let point = match values[..] {
                [lon, lat] => Point {
                    lon,
                    lat,
                    ele: None,
                },
                [lon, lat, ele] => Point {
                    lon,
                    lat,
                    ele: Some(ele),
                },
                _ => {
                    return Err(format!(
                        "point {index} is not [lon, lat] or [lon, lat, ele]"
                    ));
                }
            };
            let valid = (-180.0..=180.0).contains(&point.lon)
                && (-90.0..=90.0).contains(&point.lat)
                && point.ele.is_none_or(|e| (-500.0..=9_000.0).contains(&e));
            if valid {
                Ok(point)
            } else {
                Err(format!("point {index} is out of range"))
            }
        })
        .collect::<Result<Vec<Point>, String>>()?;
    if timeline(&points)
        .last()
        .is_some_and(|&(metres, _)| metres > MAX_LENGTH_M)
    {
        return Err(format!(
            "a route can be at most {} km long",
            MAX_LENGTH_M / 1000.0
        ));
    }
    Ok(points)
}

/// DIN 33466: the longer of the horizontal and vertical times plus half the shorter, hours.
fn din_hours(length_m: f64, ascent_m: f64, descent_m: f64) -> f64 {
    let horizontal = length_m / FLAT_M_PER_H;
    let vertical = ascent_m / UP_M_PER_H + descent_m / DOWN_M_PER_H;
    horizontal.max(vertical) + horizontal.min(vertical) / 2.0
}

/// Per point: distance from the start (m) and hours from the start at DIN pace.
pub fn timeline(points: &[Point]) -> Vec<(f64, f64)> {
    // Climb and descent per stretch, counting only changes beyond the noise threshold
    let mut reference = points.first().and_then(|p| p.ele);
    let mut stretches = Vec::with_capacity(points.len());
    for pair in points.windows(2) {
        let length = Haversine.distance(
            geo::Point::new(pair[0].lon, pair[0].lat),
            geo::Point::new(pair[1].lon, pair[1].lat),
        );
        let (mut up, mut down) = (0.0, 0.0);
        if let (Some(from), Some(to)) = (reference, pair[1].ele) {
            let change = to - from;
            if change.abs() >= CLIMB_THRESHOLD_M {
                if change > 0.0 {
                    up = change;
                } else {
                    down = -change;
                }
                reference = Some(to);
            }
        }
        stretches.push((length, up, down));
    }
    let total_effort: f64 = stretches
        .iter()
        .map(|&(length, up, down)| din_hours(length, up, down))
        .sum();
    let (length, up, down) = stretches.iter().fold((0.0, 0.0, 0.0), |sum, s| {
        (sum.0 + s.0, sum.1 + s.1, sum.2 + s.2)
    });
    let total_hours = din_hours(length, up, down);

    let mut result = Vec::with_capacity(points.len());
    let (mut distance, mut effort) = (0.0, 0.0);
    result.push((0.0, 0.0));
    for &(length, up, down) in &stretches {
        distance += length;
        effort += din_hours(length, up, down);
        let hours = if total_effort > 0.0 {
            total_hours * effort / total_effort
        } else {
            0.0
        };
        result.push((distance, hours));
    }
    result
}

/// How the hiker walks the route.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Walk {
    /// Setting off.
    pub start: OffsetDateTime,
    /// Pace factor against DIN 33466 (1.2 = 20 % slower).
    pub pace: f64,
    /// The route's known DIN walking time in minutes (its card's), if given: arrivals are scaled to
    /// it, so they agree with the card even when the points are a simplified line.
    pub walking_min: Option<u32>,
    /// The route's known length in metres (its card's), if given: distances are scaled to it, as
    /// straight lines between sampled points cut the corners of switchbacks.
    pub length_m: Option<f64>,
}

/// The route's samples every [`SAMPLE_STEP_M`] and at the end, with the forecast for the hour of
/// arrival; plus the walking time in minutes at the hiker's pace.
pub fn samples(points: &[Point], walk: Walk, grid: &Grid) -> (Vec<RouteSample>, u32) {
    let mut timeline = timeline(points);
    let din_h = timeline.last().map_or(0.0, |t| t.1);
    let scale = match walk.walking_min {
        Some(minutes) if din_h > 0.0 => f64::from(minutes) / 60.0 / din_h,
        _ => 1.0,
    } * walk.pace;
    let line_m = timeline.last().map_or(0.0, |t| t.0);
    let stretch = match walk.length_m {
        Some(length) if line_m > 0.0 => length / line_m,
        _ => 1.0,
    };
    for point in &mut timeline {
        point.0 *= stretch;
        point.1 *= scale;
    }
    let total_m = timeline.last().map_or(0.0, |t| t.0);
    let total_h = timeline.last().map_or(0.0, |t| t.1);

    let mut wanted: Vec<f64> = (0..)
        .map(|i| f64::from(i) * SAMPLE_STEP_M)
        .take_while(|&d| d < total_m)
        .collect();
    wanted.push(total_m);

    let mut samples = Vec::with_capacity(wanted.len());
    let mut segment = 0;
    for distance in wanted {
        while segment + 2 < timeline.len() && timeline[segment + 1].0 < distance {
            segment += 1;
        }
        let (a, b) = (timeline[segment], timeline[segment + 1]);
        let share = if b.0 > a.0 {
            ((distance - a.0) / (b.0 - a.0)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let lon = points[segment].lon + (points[segment + 1].lon - points[segment].lon) * share;
        let lat = points[segment].lat + (points[segment + 1].lat - points[segment].lat) * share;
        let hours = a.1 + (b.1 - a.1) * share;
        let arrival = walk.start + time::Duration::seconds_f64(hours * 3600.0);
        let hour = grid
            .nearest(lon, lat)
            .and_then(|point| grid.at(point, arrival));
        samples.push(RouteSample {
            distance_m: distance.round(),
            arrival: arrival.replace_millisecond(0).unwrap_or(arrival),
            precipitation_mm: hour.and_then(|h| h.precipitation_mm).map(f64::from),
            probability_pct: hour.and_then(|h| h.probability_pct).map(f64::from),
            storm: hour.is_some_and(|h| h.storm()),
        });
    }
    let minutes = ((total_h * 60.0 / 5.0).round() * 5.0) as u32;
    (samples, minutes)
}

/// The first sample where rain is likely.
pub fn rain_likely_from(samples: &[RouteSample]) -> Option<RouteMoment> {
    samples
        .iter()
        .find(|s| s.probability_pct.is_some_and(|p| p >= LIKELY_PCT))
        .map(moment)
}

/// The first sample with a thunderstorm forecast.
pub fn storm_risk_from(samples: &[RouteSample]) -> Option<RouteMoment> {
    samples.iter().find(|s| s.storm).map(moment)
}

fn moment(sample: &RouteSample) -> RouteMoment {
    RouteMoment {
        distance_m: sample.distance_m,
        arrival: sample.arrival,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use time::macros::datetime;

    use crate::forecast::Hour;
    use crate::forecast::tests::grid;

    /// Points every ~80 m due north from 10.1 E, 44.0 N, climbing `climb_per_point` metres each.
    fn north(count: usize, climb_per_point: f64) -> Vec<Point> {
        (0..count)
            .map(|i| Point {
                lon: 10.1,
                lat: 44.0 + i as f64 * 0.00072,
                ele: Some(500.0 + i as f64 * climb_per_point),
            })
            .collect()
    }

    #[test]
    fn walking_time_matches_din() {
        // 4 km on the flat: one hour
        let flat = north(51, 0.0);
        let (distance, hours) = *timeline(&flat).last().expect("points");
        assert!((distance - 4000.0).abs() < 20.0, "{distance}");
        assert!((hours - distance / 4000.0).abs() < 1e-9);

        // 4 km and 600 m up: 2 h climbing + 0.5 h = 2.5 h, and the climb is spread evenly
        let climb = north(51, 12.0);
        let line = timeline(&climb);
        let hours = line.last().expect("points").1;
        assert!((hours - (2.0 + line.last().expect("points").0 / 4000.0 / 2.0)).abs() < 1e-9);
        assert!((line[25].1 - hours / 2.0).abs() < 1e-9);
    }

    #[test]
    fn ignores_elevation_noise() {
        let mut points = north(51, 0.0);
        for (i, point) in points.iter_mut().enumerate() {
            point.ele = Some(500.0 + if i % 2 == 0 { 0.0 } else { 2.0 });
        }
        let hours = timeline(&points).last().expect("points").1;
        assert!((hours - 1.0).abs() < 0.01, "{hours}");
    }

    #[test]
    fn finds_where_rain_becomes_likely() {
        // Dry first hour, rain likely in the second, a storm in the third, everywhere
        let hour = |probability: f32, code: u8| Hour {
            precipitation_mm: Some(probability / 20.0),
            probability_pct: Some(probability),
            weather_code: Some(code),
        };
        let grid = grid(vec![vec![hour(10.0, 2), hour(70.0, 61), hour(90.0, 95)]; 6]);
        let points = parse_points(
            &(0..51)
                .map(|i| vec![10.1, 44.0 + f64::from(i) * 0.00072])
                .collect::<Vec<_>>(),
        )
        .expect("valid");

        // Start 11:35, 4 km at 4 km/h: rain likely from the 2 km sample (12:05); slower, sooner
        let walk = |pace: f64, walking_min: Option<u32>| Walk {
            start: datetime!(2026-08-01 11:35 UTC),
            pace,
            walking_min,
            length_m: None,
        };
        let (on_foot, minutes) = samples(&points, walk(1.0, None), &grid);
        assert_eq!(minutes, 60);
        assert_eq!(on_foot.len(), 10, "every 500 m and the end");
        let likely = rain_likely_from(&on_foot).expect("rain");
        assert!((likely.distance_m - 2000.0).abs() < 1.0, "{likely:?}");
        assert_eq!(storm_risk_from(&on_foot), None);

        let (slow, minutes) = samples(&points, walk(2.0, None), &grid);
        assert_eq!(minutes, 120);
        assert!((rain_likely_from(&slow).expect("rain").distance_m - 1000.0).abs() < 1.0);
        let storm = storm_risk_from(&slow).expect("storm");
        assert!((storm.distance_m - 3000.0).abs() < 1.0, "{storm:?}");

        // The card says 90 minutes: arrivals follow it, then the pace
        let (card, minutes) = samples(&points, walk(1.0, Some(90)), &grid);
        assert_eq!(minutes, 90);
        let (same, _) = samples(&points, walk(1.5, None), &grid);
        assert_eq!(
            rain_likely_from(&card).map(|m| m.distance_m),
            rain_likely_from(&same).map(|m| m.distance_m),
            "60 min of DIN stretched to 90"
        );
        let (_, minutes) = samples(&points, walk(1.2, Some(90)), &grid);
        assert_eq!(minutes, 110, "90 × 1.2 = 108, rounded to 5");

        // The card says 5 km: samples run to 5 km, every 500 m of it
        let (longer, _) = samples(
            &points,
            Walk {
                length_m: Some(5000.0),
                ..walk(1.0, Some(60))
            },
            &grid,
        );
        assert_eq!(longer.len(), 11);
        assert_eq!(longer.last().map(|s| s.distance_m), Some(5000.0));

        // Past the forecast: no values, never a "dry"
        let late_start = Walk {
            start: datetime!(2026-08-01 14:30 UTC),
            ..walk(1.0, None)
        };
        let (late, _) = samples(&points, late_start, &grid);
        assert!(late.iter().all(|s| s.probability_pct.is_none() && !s.storm));
    }

    #[test]
    fn refuses_bad_points() {
        assert!(parse_points(&[vec![10.0, 44.0]]).is_err());
        assert!(parse_points(&[vec![10.0, 44.0], vec![10.0]]).is_err());
        assert!(parse_points(&[vec![10.0, 44.0], vec![10.0, 95.0]]).is_err());
        assert!(parse_points(&[vec![10.0, 44.0, 900.0], vec![10.1, 44.0]]).is_ok());
        // Few points, but each hop half the globe: would ask for millions of samples
        let zigzag: Vec<Vec<f64>> = (0..20)
            .map(|i| vec![f64::from(i % 2) * 180.0, 0.0])
            .collect();
        assert!(parse_points(&zigzag).is_err());
    }
}
