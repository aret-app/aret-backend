//! The area weather-svc covers, and web-map tile numbering (the usual XYZ scheme: x from the
//! antimeridian eastwards, y from the north edge southwards).

use std::f64::consts::PI;

/// Environment variable: the covered area as `west,south,east,north` in degrees.
pub const REGION_ENV: &str = "WEATHER_REGION";

/// A longitude/latitude box, in degrees (WGS 84).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Region {
    /// Western edge.
    pub west: f64,
    /// Southern edge.
    pub south: f64,
    /// Eastern edge.
    pub east: f64,
    /// Northern edge.
    pub north: f64,
}

impl Default for Region {
    /// The pilot region of the maps (aret-maps `config/pilot-region.env`).
    fn default() -> Self {
        Self {
            west: 9.29,
            south: 43.38,
            east: 11.38,
            north: 44.45,
        }
    }
}

impl std::str::FromStr for Region {
    type Err = String;

    /// Parses `west,south,east,north`.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let numbers: Vec<f64> = text
            .split(',')
            .map(|part| part.trim().parse::<f64>())
            .collect::<Result<_, _>>()
            .map_err(|_| format!("{REGION_ENV}: expected west,south,east,north, got {text}"))?;
        let [west, south, east, north] = numbers[..] else {
            return Err(format!("{REGION_ENV}: expected four numbers, got {text}"));
        };
        let valid = (-180.0..=180.0).contains(&west)
            && (-180.0..=180.0).contains(&east)
            && (-85.0..=85.0).contains(&south)
            && (-85.0..=85.0).contains(&north)
            && west < east
            && south < north;
        if !valid {
            return Err(format!("{REGION_ENV}: not a box: {text}"));
        }
        Ok(Self {
            west,
            south,
            east,
            north,
        })
    }
}

impl Region {
    /// Whether the point is inside the box.
    pub fn contains(&self, lon: f64, lat: f64) -> bool {
        (self.west..=self.east).contains(&lon) && (self.south..=self.north).contains(&lat)
    }

    /// The box as `[west, south, east, north]`.
    pub fn bounds(&self) -> [f64; 4] {
        [self.west, self.south, self.east, self.north]
    }

    /// Every tile at `zoom` that overlaps the box.
    pub fn tiles(&self, zoom: u8) -> Vec<TileId> {
        let (x_min, x_max) = (tile_x(self.west, zoom), tile_x(self.east, zoom));
        let (y_min, y_max) = (tile_y(self.north, zoom), tile_y(self.south, zoom));
        (x_min..=x_max)
            .flat_map(|x| (y_min..=y_max).map(move |y| TileId { zoom, x, y }))
            .collect()
    }
}

/// One web-map tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TileId {
    /// Zoom level.
    pub zoom: u8,
    /// Column, from the antimeridian eastwards.
    pub x: u32,
    /// Row, from the north edge southwards.
    pub y: u32,
}

/// Tile side, pixels.
pub const TILE_SIZE: u32 = 256;

impl TileId {
    /// Longitude and latitude of the centre of pixel (`px`, `py`) of the tile.
    pub fn pixel_position(&self, px: u32, py: u32) -> (f64, f64) {
        let tiles = f64::from(1_u32 << self.zoom);
        let size = f64::from(TILE_SIZE);
        let x = (f64::from(self.x) + (f64::from(px) + 0.5) / size) / tiles;
        let y = (f64::from(self.y) + (f64::from(py) + 0.5) / size) / tiles;
        let lon = x * 360.0 - 180.0;
        let lat = (PI * (1.0 - 2.0 * y)).sinh().atan().to_degrees();
        (lon, lat)
    }
}

/// Column of the tile holding `lon`.
fn tile_x(lon: f64, zoom: u8) -> u32 {
    let tiles = f64::from(1_u32 << zoom);
    (((lon + 180.0) / 360.0 * tiles).floor() as u32).min((1_u32 << zoom) - 1)
}

/// Row of the tile holding `lat`.
fn tile_y(lat: f64, zoom: u8) -> u32 {
    let tiles = f64::from(1_u32 << zoom);
    let lat = lat.to_radians();
    let y = (1.0 - lat.tan().asinh() / PI) / 2.0 * tiles;
    (y.floor().max(0.0) as u32).min((1_u32 << zoom) - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_box_and_refuses_nonsense() {
        let region: Region = "9.29,43.38,11.38,44.45".parse().expect("valid");
        assert_eq!(region, Region::default());
        assert!("9.29,43.38,11.38".parse::<Region>().is_err());
        assert!("11.38,43.38,9.29,44.45".parse::<Region>().is_err());
        assert!("a,b,c,d".parse::<Region>().is_err());
    }

    #[test]
    fn finds_the_tiles_over_the_apuane() {
        // 10.3 E, 44.1 N (Garfagnana) at zoom 8 is tile 135/92, as on any web map
        assert_eq!(tile_x(10.3, 8), 135);
        assert_eq!(tile_y(44.1, 8), 92);
        let tiles = Region::default().tiles(8);
        assert!(tiles.contains(&TileId {
            zoom: 8,
            x: 135,
            y: 92
        }));
        assert_eq!(tiles.len(), 6, "2 rows × 3 columns at zoom 8");
        assert_eq!(Region::default().tiles(4).len(), 1);
    }
}
