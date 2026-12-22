//! The answers of the places API as types, so the OpenAPI spec is generated from what the handlers
//! really send (spec §6.3, aret-backend#5). Field names are the API's: change them only with the
//! app.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// `[longitude, latitude]` in WGS 84 degrees.
pub type Position = [f64; 2];

/// Credit, licence and dates of the data; every answer has it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct DataInfo {
    /// Credit to show: "© OpenStreetMap contributors".
    pub attribution: String,
    /// Licence of the data: `ODbL-1.0`.
    pub license: String,
    /// When aret-maps built the catalogue (RFC 3339).
    pub catalogue_built_at: Option<String>,
    /// When the OpenStreetMap data was current (RFC 3339).
    pub osm_data_at: Option<String>,
    /// Elevation credit, on answers with computed elevation (planned routes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elevation: Option<String>,
}

/// A GeoJSON LineString.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct LineString {
    /// Always `LineString`.
    #[serde(rename = "type")]
    #[schema(example = "LineString")]
    pub kind: String,
    /// Points along the line.
    #[schema(value_type = Vec<Vec<f64>>)]
    pub coordinates: Vec<Position>,
}

/// A GeoJSON MultiLineString: one line per piece (gaps between pieces are never joined).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct MultiLineString {
    /// Always `MultiLineString`.
    #[serde(rename = "type")]
    #[schema(example = "MultiLineString")]
    pub kind: String,
    /// The pieces.
    #[schema(value_type = Vec<Vec<Vec<f64>>>)]
    pub coordinates: Vec<Vec<Position>>,
}

/// Where a place is, from OpenStreetMap's administrative boundaries (Italy only). Each part is
/// absent when unknown, e.g. Valle d'Aosta has no province.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PlaceArea {
    /// Comune, e.g. `Stazzema`.
    pub comune: Option<String>,
    /// Province or metropolitan city, e.g. `Lucca`.
    pub province: Option<String>,
    /// The province's two-letter code, e.g. `LU`.
    pub province_code: Option<String>,
    /// Region, e.g. `Toscana`.
    pub region: Option<String>,
}

impl PlaceArea {
    /// The area, or `None` when no part of it is known (outside Italy, or an older catalogue).
    pub fn known(self) -> Option<Self> {
        let known = self.comune.is_some()
            || self.province.is_some()
            || self.province_code.is_some()
            || self.region.is_some();
        known.then_some(self)
    }
}

/// A place found by name.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PlaceHit {
    /// OpenStreetMap id, e.g. `node/3140315349`.
    pub id: String,
    /// `peak`, `pass`, `hut`, `trailhead` or `settlement`.
    pub kind: String,
    /// Finer type, e.g. `alpine_hut`, `saddle`, `village`.
    #[serde(rename = "type")]
    pub place_type: String,
    /// Name.
    pub name: Option<String>,
    /// Elevation in metres.
    pub ele: Option<f64>,
    /// Where it is.
    #[schema(value_type = Vec<f64>, example = json!([10.324105, 44.034456]))]
    pub position: Position,
    /// Comune, province and region: tells same-named places apart.
    pub area: Option<PlaceArea>,
    /// Match quality (higher is better).
    pub score: f64,
}

/// `GET /v1/places`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PlacesAnswer {
    /// Best matches first.
    pub places: Vec<PlaceHit>,
    /// Credits.
    pub data: DataInfo,
}

/// A pre-built route's summary.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RouteSummary {
    /// OpenStreetMap relation id.
    pub osm_id: i64,
    /// Name.
    pub name: Option<String>,
    /// Trail number, e.g. `126`.
    #[serde(rename = "ref")]
    pub reference: Option<String>,
    /// `lwn`, `rwn`, `nwn` or `iwn`.
    pub network: Option<String>,
    /// A CAI trail.
    pub cai: bool,
    /// CAI grade (`T`, `E`, `EE`, `EEA…`) or `unknown`.
    pub difficulty: String,
    /// Length in metres.
    pub length_m: f64,
    /// One piece without gaps.
    pub complete: bool,
    /// Climbing in metres.
    pub ascent_m: Option<f64>,
    /// Descending in metres.
    pub descent_m: Option<f64>,
    /// Highest point in metres.
    pub ele_max: Option<f64>,
    /// Elevation at the start.
    pub ele_start: Option<f64>,
    /// DIN 33466 walking time from the start, in minutes.
    pub duration_min: Option<i32>,
    /// Walking time the other way.
    pub duration_reverse_min: Option<i32>,
    /// Where it starts.
    #[schema(value_type = Vec<f64>)]
    pub start: Position,
}

/// Whether a route reaches the place or only passes nearby.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Relation {
    /// Within 200 m of the place.
    Reaches,
    /// Farther, within the radius.
    Nearby,
}

/// A route near a place.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct NearbyRoute {
    /// The route.
    #[serde(flatten)]
    pub summary: RouteSummary,
    /// Reaches the place or passes nearby.
    pub relation: Relation,
    /// Closest distance to the place, in metres.
    pub distance_m: f64,
}

/// The place or position routes were searched around.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct NearPlace {
    /// Place id, when searched by place.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Its name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Its kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Where.
    #[schema(value_type = Vec<f64>, example = json!([10.324105, 44.034456]))]
    pub position: Position,
    /// Its comune, province and region.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<PlaceArea>,
}

/// `GET /v1/routes`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RoutesNearAnswer {
    /// Searched around.
    pub place: NearPlace,
    /// Search radius in metres.
    pub radius_m: f64,
    /// Routes reaching the place first, then nearby ones.
    pub routes: Vec<NearbyRoute>,
    /// Credits.
    pub data: DataInfo,
}

/// One pre-built route with everything known about it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RouteDetail {
    /// The summary fields.
    #[serde(flatten)]
    pub summary: RouteSummary,
    /// Who maintains it.
    pub operator: Option<String>,
    /// Where the difficulty comes from (`cai_scale`, `sac_scale`).
    pub difficulty_source: Option<String>,
    /// Start name from OpenStreetMap.
    pub from: Option<String>,
    /// End name from OpenStreetMap.
    pub to: Option<String>,
    /// Waymark, OSM `osmc:symbol`.
    pub osmc_symbol: Option<String>,
    /// Number of pieces (1 when complete).
    pub pieces: i32,
    /// Member ways missing from the extract.
    pub missing_ways: i32,
    /// A super-route made of sub-routes.
    pub has_sub_routes: bool,
    /// Lowest point.
    pub ele_min: Option<f64>,
    /// Elevation at the end.
    pub ele_end: Option<f64>,
    /// Elevation profile per piece: `[distance_m, ele]` pairs.
    #[schema(value_type = Option<Vec<Vec<Vec<f64>>>>)]
    pub profiles: Option<Vec<Vec<[f64; 2]>>>,
    /// The route.
    pub geometry: MultiLineString,
    /// The relation on openstreetmap.org.
    pub osm_url: String,
}

/// `GET /v1/routes/{osm_id}`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct RouteDetailAnswer {
    /// The route.
    pub route: RouteDetail,
    /// Credits.
    pub data: DataInfo,
}

/// The place a tour goes to.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct TargetPlace {
    /// Place id.
    pub id: String,
    /// Name.
    pub name: Option<String>,
    /// Kind.
    pub kind: String,
    /// Elevation.
    pub ele: Option<f64>,
    /// Where.
    #[schema(value_type = Vec<f64>, example = json!([10.324105, 44.034456]))]
    pub position: Position,
    /// Comune, province and region.
    pub area: Option<PlaceArea>,
}

/// Where a tour starts.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StartKind {
    /// Car park or trailhead.
    CarPark,
    /// Village.
    Village,
}

/// A tour's start.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct TourStart {
    /// Place id (pass it as `from` for the detail).
    pub id: String,
    /// Name, e.g. "car park near Foce di Pianza".
    pub name: String,
    /// Car park or village.
    pub kind: StartKind,
    /// Where.
    #[schema(value_type = Vec<f64>, example = json!([10.324105, 44.034456]))]
    pub position: Position,
    /// Elevation in metres.
    pub ele: f64,
}

/// Up and back the same way, or a loop.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TourShape {
    /// Back the same way.
    OutAndBack,
    /// Down another way.
    Loop,
}

/// A ready-to-walk round trip to a place.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct TourSummary {
    /// `<place id>~<start id>`.
    pub id: String,
    /// Loop or out-and-back.
    pub shape: TourShape,
    /// "<place> from <start>"; "Towards <place> from <start>" when it doesn't reach the place.
    pub title: String,
    /// Where it starts and ends.
    pub start: TourStart,
    /// Routes followed up, in order.
    pub via_up: Vec<String>,
    /// Routes followed down, in order.
    pub via_down: Vec<String>,
    /// Their relation ids.
    pub route_ids: Vec<i64>,
    /// Round-trip length in metres.
    pub length_m: f64,
    /// Climbing.
    pub ascent_m: f64,
    /// Descending.
    pub descent_m: f64,
    /// DIN 33466 walking time, no breaks.
    pub duration_min: u32,
    /// Hardest CAI grade, or `unknown`.
    pub difficulty: String,
    /// Highest point.
    pub ele_max: f64,
    /// The walked lines (one for out-and-back, two for a loop).
    pub geometry: MultiLineString,
    /// Only for a tour that doesn't reach the place (`reaches: false`): straight-line metres from
    /// its closest point to the place. No claim that the place can be seen from there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approach_m: Option<f64>,
    /// That closest point (on the way out, for an out-and-back).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approach: Option<PointOnTrack>,
}

/// `GET /v1/tours`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct ToursAnswer {
    /// The place.
    pub place: TargetPlace,
    /// `true`: the tours reach the place. `false`: none does; `tours` are then the ones coming
    /// closest to it if asked with `closest=true` (each with `approach_m`), else empty.
    pub reaches: bool,
    /// Quickest first.
    pub tours: Vec<TourSummary>,
    /// Credits.
    pub data: DataInfo,
}

/// A stretch with one difficulty.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct GradedStretch {
    /// From, metres from the start.
    pub from_m: f64,
    /// To.
    pub to_m: f64,
    /// CAI grade (tours), SAC `T1`–`T6` (planned routes), or `road`, `track`, `path`, `unknown`.
    pub difficulty: String,
}

/// Elevation samples every 50 m.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Profile {
    /// Distance between samples, metres.
    pub step_m: f64,
    /// Always `["distance_m", "ele", "lon", "lat"]`.
    pub columns: Vec<String>,
    /// `[distance_m, ele, lon, lat]` per sample: the position lets a chart cursor mark the map.
    #[schema(value_type = Vec<Vec<f64>>)]
    pub samples: Vec<[f64; 4]>,
}

/// A climb or descent of at least 100 m.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct Slope {
    /// Start, metres from the start.
    pub from_m: f64,
    /// End.
    pub to_m: f64,
    /// Metres up or down.
    pub change_m: f64,
    /// Average gradient, percent.
    pub gradient_pct: f64,
    /// Steepest over 100 m, percent.
    pub max_gradient_pct: f64,
}

/// A named place passed along the way.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PlacePassed {
    /// Place id.
    pub id: String,
    /// Name.
    pub name: String,
    /// `peak`, `pass`, `hut` or `settlement`.
    pub kind: String,
    /// Elevation.
    pub ele: Option<f64>,
    /// Where it's passed, metres from the start.
    pub distance_m: f64,
    /// Where the place is.
    #[schema(value_type = Vec<f64>, example = json!([10.324105, 44.034456]))]
    pub position: Position,
}

/// A point of the track.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PointOnTrack {
    /// Elevation.
    pub ele: f64,
    /// Metres from the start.
    pub distance_m: f64,
    /// Where.
    #[schema(value_type = Vec<f64>, example = json!([10.324105, 44.034456]))]
    pub position: Position,
}

/// The detail of a walked line, shared by tours and planned routes.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct TrackCard {
    /// The difficulty stretch by stretch, back to back.
    pub difficulties: Vec<GradedStretch>,
    /// Elevation profile with positions.
    pub profile: Profile,
    /// Climbs of 100 m or more, in order.
    pub climbs: Vec<Slope>,
    /// Descents of 100 m or more, in order.
    pub descents: Vec<Slope>,
    /// Named places passed, in order.
    pub waypoints: Vec<PlacePassed>,
    /// Highest point.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub highest: Option<PointOnTrack>,
    /// Lowest point.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lowest: Option<PointOnTrack>,
}

/// One tour with its detail card.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct TourDetail {
    /// As in the list.
    #[serde(flatten)]
    pub summary: TourSummary,
    /// Profile, difficulty, climbs, places passed.
    #[serde(flatten)]
    pub card: TrackCard,
    /// Path of the GPX download, relative to the API root.
    pub gpx: String,
}

/// `GET /v1/tours/detail`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct TourDetailAnswer {
    /// The place.
    pub place: TargetPlace,
    /// The tour.
    pub tour: TourDetail,
    /// Credits.
    pub data: DataInfo,
}

/// A planned route.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PlannedRoute {
    /// The points asked for; along a trace, its start and end.
    #[schema(value_type = Vec<Vec<f64>>)]
    pub points: Vec<Position>,
    /// Back to the start.
    pub round_trip: bool,
    /// Hardest SAC grade allowed, as asked; `null`: no limit.
    pub max_sac: Option<u8>,
    /// Length in metres.
    pub length_m: f64,
    /// Climbing.
    pub ascent_m: f64,
    /// Descending.
    pub descent_m: f64,
    /// DIN 33466 walking time, no breaks.
    pub duration_min: u32,
    /// Hardest SAC grade met, `null` if no stretch is graded.
    pub difficulty: Option<String>,
    /// For a round trip, the percentage of the way back on the same ways as the way out.
    pub shared_back_pct: Option<f64>,
    /// The route.
    pub geometry: LineString,
    /// Profile, difficulty, climbs, places passed.
    #[serde(flatten)]
    pub card: TrackCard,
}

/// `POST /v1/plan`.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct PlanAnswer {
    /// The route.
    pub route: PlannedRoute,
    /// Credits (with elevation).
    pub data: DataInfo,
}
