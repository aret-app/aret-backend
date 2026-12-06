//! Elevation from aret-maps' terrain tiles (Terrain-RGB PNG, 512 px, zoom 12, from TINITALY 10 m,
//! CC BY 4.0), for routes planned on the fly. The same model as the catalogue's profiles, so a
//! planned route and a tour over the same trail climb the same metres.
//!
//! Tiles are read from `terrain.pmtiles` in the maps folder ([`crate::maps`]), the file the map's
//! relief comes from, and the most recent ones kept in memory (1 MB each).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use pmtiles::TileCoord;

use crate::maps::Reader;

/// The zoom read: the most detailed one built (~14 m per pixel).
pub const ZOOM: u8 = 12;
/// Pixels per tile side.
const SIZE: usize = 512;
/// Tiles kept in memory.
const CACHED: usize = 48;

/// Heights of one tile, row by row from the north-west corner, in metres.
type Heights = Arc<Vec<f32>>;
/// Cached tiles (`None`: no such tile, so a route off the map doesn't fetch it at every point),
/// and the order they came in (oldest first, dropped first).
type Cache = (HashMap<(u32, u32), Option<Heights>>, VecDeque<(u32, u32)>);

/// Reading the terrain failed.
#[must_use]
#[derive(Debug, thiserror::Error)]
pub enum TerrainError {
    /// Reading the file failed.
    #[error("terrain tile {0}: {1}")]
    Read(String, String),
    /// Not a 512 × 512 RGB(A) PNG.
    #[error("terrain tile {0}: {1}")]
    Format(String, String),
}

/// Terrain tiles with a small cache. Cheap to share (`Arc`).
#[derive(Default)]
pub struct Terrain {
    /// `terrain.pmtiles`; `None` until downloaded: no elevation then.
    tiles: Option<Arc<Reader>>,
    cache: tokio::sync::Mutex<Cache>,
}

impl std::fmt::Debug for Terrain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Terrain")
            .field("tiles", &self.tiles.is_some())
            .finish()
    }
}

impl Terrain {
    /// From the terrain tiles, if downloaded.
    pub fn new(tiles: Option<Arc<Reader>>) -> Self {
        Self {
            tiles,
            cache: tokio::sync::Mutex::default(),
        }
    }

    /// Elevation in metres at each (longitude, latitude); `None` where there's no tile (outside the
    /// relief's area, or not downloaded).
    pub async fn heights(&self, points: &[(f64, f64)]) -> Result<Vec<Option<f64>>, TerrainError> {
        let mut out = Vec::with_capacity(points.len());
        for &point in points {
            let (tile, (px, py)) = pixel(point);
            out.push(
                self.tile(tile)
                    .await?
                    .map(|heights| bilinear(&heights, px, py)),
            );
        }
        Ok(out)
    }

    async fn tile(&self, key: (u32, u32)) -> Result<Option<Heights>, TerrainError> {
        if let Some(found) = self.cache.lock().await.0.get(&key) {
            return Ok(found.clone());
        }
        let heights: Option<Heights> = match self.read(key).await? {
            Some(bytes) => {
                let name = format!("{ZOOM}/{}/{}.png", key.0, key.1);
                Some(Arc::new(
                    decode(&bytes).map_err(|e| TerrainError::Format(name, e))?,
                ))
            }
            None => None,
        };
        let mut cache = self.cache.lock().await;
        let (tiles, order) = &mut *cache;
        tiles.insert(key, heights.clone());
        order.push_back(key);
        while order.len() > CACHED {
            if let Some(old) = order.pop_front() {
                tiles.remove(&old);
            }
        }
        Ok(heights)
    }

    async fn read(&self, (x, y): (u32, u32)) -> Result<Option<Vec<u8>>, TerrainError> {
        let Some(tiles) = &self.tiles else {
            return Ok(None);
        };
        let name = format!("{ZOOM}/{x}/{y}.png");
        let coord = TileCoord::new(ZOOM, x, y)
            .map_err(|e| TerrainError::Read(name.clone(), e.to_string()))?;
        match tiles.get_tile_decompressed(coord).await {
            Ok(tile) => Ok(tile.map(|bytes| bytes.to_vec())),
            Err(error) => Err(TerrainError::Read(name, error.to_string())),
        }
    }
}

/// The zoom-12 tile holding a point, and the point's position in it in pixels.
fn pixel((lon, lat): (f64, f64)) -> ((u32, u32), (f64, f64)) {
    let n = f64::from(1u32 << ZOOM);
    let x = (lon + 180.0) / 360.0 * n;
    let y = (1.0 - lat.to_radians().tan().asinh() / std::f64::consts::PI) / 2.0 * n;
    let size = SIZE as f64;
    (
        (x.floor() as u32, y.floor() as u32),
        (x.fract() * size, y.fract() * size),
    )
}

/// Height between pixel centres (pixel `i` covers `[i, i + 1)`, its value sits at `i + 0.5`).
fn bilinear(heights: &[f32], px: f64, py: f64) -> f64 {
    let max = (SIZE - 1) as f64;
    let (x, y) = ((px - 0.5).clamp(0.0, max), (py - 0.5).clamp(0.0, max));
    let (x0, y0) = (x.floor() as usize, y.floor() as usize);
    let (x1, y1) = ((x0 + 1).min(SIZE - 1), (y0 + 1).min(SIZE - 1));
    let (tx, ty) = (x - x0 as f64, y - y0 as f64);
    let at = |column: usize, row: usize| f64::from(heights[row * SIZE + column]);
    let top = at(x0, y0) * (1.0 - tx) + at(x1, y0) * tx;
    let bottom = at(x0, y1) * (1.0 - tx) + at(x1, y1) * tx;
    top * (1.0 - ty) + bottom * ty
}

/// Heights from a Terrain-RGB PNG: `-10000 + (R × 65536 + G × 256 + B) × 0.1` metres.
fn decode(bytes: &[u8]) -> Result<Vec<f32>, String> {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let mut buffer = vec![0; reader.output_buffer_size().ok_or("PNG too large")?];
    let info = reader.next_frame(&mut buffer).map_err(|e| e.to_string())?;
    let channels = match info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        other => return Err(format!("colour type {other:?}, expected RGB")),
    };
    if info.width as usize != SIZE
        || info.height as usize != SIZE
        || info.bit_depth != png::BitDepth::Eight
    {
        return Err(format!(
            "{} × {} px, expected {SIZE} × {SIZE}, 8 bit",
            info.width, info.height
        ));
    }
    Ok(buffer[..info.buffer_size()]
        .chunks_exact(channels)
        .map(|p| {
            let value = u32::from(p[0]) << 16 | u32::from(p[1]) << 8 | u32::from(p[2]);
            (-10_000.0 + f64::from(value) * 0.1) as f32
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 512 × 512 tile whose height rises 1 m per pixel from west to east, starting at `base`.
    fn ramp_png(base: f64) -> Vec<u8> {
        let mut pixels = Vec::with_capacity(SIZE * SIZE * 3);
        for _row in 0..SIZE {
            for column in 0..SIZE {
                let value = ((base + column as f64 + 0.5 + 10_000.0) * 10.0).round() as u32;
                pixels.extend([(value >> 16) as u8, (value >> 8) as u8, value as u8]);
            }
        }
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, SIZE as u32, SIZE as u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("header");
        writer.write_image_data(&pixels).expect("pixels");
        writer.finish().expect("finish");
        bytes
    }

    #[test]
    fn decodes_terrain_rgb_and_interpolates() {
        let heights = decode(&ramp_png(1000.0)).expect("valid tile");
        assert_eq!(heights.len(), SIZE * SIZE);
        assert!((f64::from(heights[0]) - 1000.5).abs() < 0.06);
        // Halfway between pixel centres 10 and 11
        assert!((bilinear(&heights, 11.0, 200.0) - 1011.0).abs() < 0.06);
    }

    #[tokio::test]
    async fn reads_the_pmtiles_file_and_misses_outside_it() {
        let path = std::env::temp_dir().join(format!("terrain-{}.pmtiles", std::process::id()));
        // Pania della Croce's tile
        let ((x, y), _) = pixel((10.3229, 44.0317));
        let mut writer = pmtiles::PmTilesWriter::new(pmtiles::TileType::Png)
            .create(std::fs::File::create(&path).expect("file"))
            .expect("writer");
        writer
            .add_tile(TileCoord::new(ZOOM, x, y).expect("tile"), &ramp_png(1500.0))
            .expect("add");
        writer.finalize().expect("finalize");
        let reader = crate::maps::Reader::new_with_path(&path)
            .await
            .expect("open");
        let terrain = Terrain::new(Some(Arc::new(reader)));
        let found = terrain
            .heights(&[(10.3229, 44.0317), (0.0, 0.0)])
            .await
            .expect("read");
        assert!(
            found[0].is_some_and(|h| (1500.0..2012.0).contains(&h)),
            "{found:?}"
        );
        assert_eq!(found[1], None, "no tile there");
        assert_eq!(
            Terrain::default()
                .heights(&[(10.3229, 44.0317)])
                .await
                .expect("read"),
            [None],
            "not downloaded"
        );
        let _ = std::fs::remove_file(path);
    }
}
