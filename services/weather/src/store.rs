//! What weather-svc keeps on disk (`WEATHER_DATA_DIR`), so a restart doesn't fetch again what it
//! already has: the forecast cells, the radar frames of the last two hours and the Open-Meteo call
//! record ([`crate::budget`]). Without a folder everything stays in memory (tests, `cargo run`).
//!
//! ```text
//! forecast-cells/<column>_<row>.json   one cell's forecast (crate::cache)
//! forecast-asked.json      [[column, row, unix seconds], …]: when each cell was last asked for
//! forecast-calls.json      {"spent": [[unix seconds, calls], …], "paused_until": …}
//! radar-blue/<YYYYMMDDhhmm>/<z>-<x>-<y>.png   repainted in Aret's scale (crate::palette)
//! ```
//!
//! Files are written to a temporary name and renamed, so a crash never leaves half a file. A file
//! that can't be read is ignored (and fetched again), never fatal.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use axum::body::Bytes;
use serde::Serialize;
use serde::de::DeserializeOwned;
use time::OffsetDateTime;

use crate::budget::Ledger;
use crate::forecast::{Cell, CellForecast};
use crate::radar::{self, Frame};
use crate::region::TileId;

/// Environment variable: the folder for the files.
pub const DATA_DIR_ENV: &str = "WEATHER_DATA_DIR";
/// The whole-region grid of before the cells: deleted at start.
const OLD_GRID_FILE: &str = "forecast.json";
const CELLS_DIR: &str = "forecast-cells";
const ASKED_FILE: &str = "forecast-asked.json";
const CALLS_FILE: &str = "forecast-calls.json";
/// Frames in Aret's blue scale. Frames saved before it (`radar/`, Radar-DPC's colours) are deleted
/// at start, so an animation never mixes the two.
const RADAR_DIR: &str = "radar-blue";
const OLD_RADAR_DIR: &str = "radar";

/// The data folder.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// Uses `dir`, creating it if needed.
    pub fn try_new(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir.join(RADAR_DIR))?;
        std::fs::create_dir_all(dir.join(CELLS_DIR))?;
        if dir.join(OLD_GRID_FILE).is_file() {
            std::fs::remove_file(dir.join(OLD_GRID_FILE))?;
        }
        let old = dir.join(OLD_RADAR_DIR);
        if old.is_dir() {
            std::fs::remove_dir_all(old)?;
        }
        Ok(Self {
            dir: dir.to_owned(),
        })
    }

    async fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        let temporary = path.with_extension("part");
        tokio::fs::write(&temporary, bytes).await?;
        tokio::fs::rename(&temporary, path).await
    }

    async fn save_json<T: Serialize>(&self, name: &str, value: &T) -> std::io::Result<()> {
        let json = serde_json::to_vec(value).map_err(std::io::Error::other)?;
        self.write(&self.dir.join(name), &json).await
    }

    async fn load_json<T: DeserializeOwned>(&self, name: &str) -> Option<T> {
        let bytes = tokio::fs::read(self.dir.join(name)).await.ok()?;
        match serde_json::from_slice(&bytes) {
            Ok(value) => Some(value),
            Err(error) => {
                tracing::warn!(file = name, %error, "unreadable weather file ignored");
                None
            }
        }
    }

    fn cell_file(cell: Cell) -> String {
        format!("{CELLS_DIR}/{}_{}.json", cell.column, cell.row)
    }

    /// Saves one cell's forecast.
    pub async fn save_cell(&self, forecast: &CellForecast) -> std::io::Result<()> {
        self.save_json(&Self::cell_file(forecast.cell), forecast)
            .await
    }

    /// Deletes one cell's forecast.
    pub async fn remove_cell(&self, cell: Cell) -> std::io::Result<()> {
        match tokio::fs::remove_file(self.dir.join(Self::cell_file(cell))).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Every saved cell forecast that can be read.
    pub async fn load_cells(&self) -> Vec<CellForecast> {
        let mut cells = Vec::new();
        let Ok(mut files) = tokio::fs::read_dir(self.dir.join(CELLS_DIR)).await else {
            return cells;
        };
        while let Ok(Some(file)) = files.next_entry().await {
            let name = file.file_name().to_string_lossy().into_owned();
            if name.ends_with(".json")
                && let Some(forecast) = self
                    .load_json::<CellForecast>(&format!("{CELLS_DIR}/{name}"))
                    .await
            {
                cells.push(forecast);
            }
        }
        cells
    }

    /// Saves when each cell was last asked for: `(cell, unix seconds)`.
    pub async fn save_asked(&self, asked: &[(Cell, i64)]) -> std::io::Result<()> {
        let rows: Vec<(i64, i64, i64)> = asked
            .iter()
            .map(|&(cell, at)| (cell.column, cell.row, at))
            .collect();
        self.save_json(ASKED_FILE, &rows).await
    }

    /// When each cell was last asked for (empty if never saved).
    pub async fn load_asked(&self) -> Vec<(Cell, i64)> {
        let rows: Vec<(i64, i64, i64)> = self.load_json(ASKED_FILE).await.unwrap_or_default();
        rows.into_iter()
            .map(|(column, row, at)| (Cell { column, row }, at))
            .collect()
    }

    /// Saves the Open-Meteo call record.
    pub async fn save_calls(&self, ledger: &Ledger) -> std::io::Result<()> {
        self.save_json(CALLS_FILE, ledger).await
    }

    /// The saved call record (empty if none). Reads the older format too (a bare list of calls),
    /// so an upgrade never forgets what was spent.
    pub async fn load_calls(&self) -> Ledger {
        let Ok(bytes) = tokio::fs::read(self.dir.join(CALLS_FILE)).await else {
            return Ledger::default();
        };
        if let Ok(ledger) = serde_json::from_slice::<Ledger>(&bytes) {
            return ledger;
        }
        match serde_json::from_slice::<Vec<(i64, u32)>>(&bytes) {
            Ok(spent) => Ledger {
                spent,
                ..Ledger::default()
            },
            Err(error) => {
                tracing::warn!(%error, "unreadable forecast call record ignored");
                Ledger::default()
            }
        }
    }

    /// Saves one radar frame's tiles: into `<id>.part`, renamed to `<id>` once complete, so a
    /// restart midway never leaves a frame with holes (loading skips `.part`; pruning removes it).
    pub async fn save_frame(&self, frame: &Frame) -> std::io::Result<()> {
        let radar = self.dir.join(RADAR_DIR);
        let partial = radar.join(format!("{}.part", frame.id()));
        if tokio::fs::try_exists(&partial).await? {
            tokio::fs::remove_dir_all(&partial).await?;
        }
        tokio::fs::create_dir_all(&partial).await?;
        for (tile, png) in &frame.tiles {
            let name = format!("{}-{}-{}.png", tile.zoom, tile.x, tile.y);
            self.write(&partial.join(name), png).await?;
        }
        let folder = radar.join(frame.id());
        if tokio::fs::try_exists(&folder).await? {
            tokio::fs::remove_dir_all(&folder).await?;
        }
        tokio::fs::rename(&partial, &folder).await
    }

    /// Saved radar frames newer than `since`, oldest first. A frame with a tile that isn't a PNG
    /// (a damaged disk, a crash before the data reached it) is skipped whole: a hole would look like
    /// no rain.
    pub async fn load_frames(&self, since: OffsetDateTime) -> Vec<Frame> {
        let mut frames = Vec::new();
        let Ok(mut folders) = tokio::fs::read_dir(self.dir.join(RADAR_DIR)).await else {
            return frames;
        };
        'frames: while let Ok(Some(folder)) = folders.next_entry().await {
            let id = folder.file_name().to_string_lossy().into_owned();
            let Some(time) = radar::parse_frame_id(&id) else {
                continue;
            };
            if time <= since {
                continue;
            }
            let mut tiles = HashMap::new();
            let Ok(mut files) = tokio::fs::read_dir(folder.path()).await else {
                continue;
            };
            while let Ok(Some(file)) = files.next_entry().await {
                let name = file.file_name().to_string_lossy().into_owned();
                let Some(tile) = parse_tile_name(&name) else {
                    continue;
                };
                match tokio::fs::read(file.path()).await {
                    Ok(png) if png.starts_with(b"\x89PNG") => {
                        tiles.insert(tile, Bytes::from(png));
                    }
                    _ => {
                        tracing::warn!(frame = id, tile = name, "damaged radar frame ignored");
                        continue 'frames;
                    }
                }
            }
            frames.push(Frame { time, tiles });
        }
        frames.sort_by_key(|frame| frame.time);
        frames
    }

    /// Deletes saved radar frames other than `keep` (frame ids).
    pub async fn keep_frames(&self, keep: &[String]) -> std::io::Result<()> {
        let mut folders = tokio::fs::read_dir(self.dir.join(RADAR_DIR)).await?;
        while let Some(folder) = folders.next_entry().await? {
            let id = folder.file_name().to_string_lossy().into_owned();
            if !keep.contains(&id) {
                tokio::fs::remove_dir_all(folder.path()).await?;
            }
        }
        Ok(())
    }
}

/// `<z>-<x>-<y>.png`.
fn parse_tile_name(name: &str) -> Option<TileId> {
    let stem = name.strip_suffix(".png")?;
    let mut parts = stem.split('-');
    let tile = TileId {
        zoom: parts.next()?.parse().ok()?,
        x: parts.next()?.parse().ok()?,
        y: parts.next()?.parse().ok()?,
    };
    parts.next().is_none().then_some(tile)
}

#[cfg(test)]
mod tests {
    use super::*;

    use time::macros::datetime;

    use crate::forecast::Hour;

    /// A fresh folder under the system's temporary directory.
    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aret-weather-{name}-{}",
            OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[tokio::test]
    async fn keeps_the_cells_and_the_call_record() {
        let dir = folder("cells");
        // The whole-region grid of before is deleted
        std::fs::write(dir.join(OLD_GRID_FILE), b"{}").expect("old grid");
        let store = Store::try_new(&dir).expect("store");
        assert!(!dir.join(OLD_GRID_FILE).exists());
        assert_eq!(store.load_cells().await, vec![]);
        assert_eq!(store.load_calls().await, Ledger::default());
        assert_eq!(store.load_asked().await, vec![]);

        let forecast = crate::forecast::tests::cell_forecast(vec![
            Hour {
                precipitation_mm: Some(1.5),
                probability_pct: Some(70.0),
                weather_code: Some(95),
                temperature_c: Some(-2.5),
                ..Hour::default()
            };
            3
        ]);
        store.save_cell(&forecast).await.expect("save");
        assert_eq!(store.load_cells().await, vec![forecast.clone()]);
        let asked = vec![(forecast.cell, 1_798_000_000)];
        store.save_asked(&asked).await.expect("save");
        assert_eq!(store.load_asked().await, asked);
        store.remove_cell(forecast.cell).await.expect("remove");
        store
            .remove_cell(forecast.cell)
            .await
            .expect("removing twice is fine");
        assert_eq!(store.load_cells().await, vec![]);

        let ledger = Ledger {
            spent: vec![(100, 299)],
            paused_until: Some(160),
            users: [("0193a1b2".to_owned(), vec![(100, 3)])].into(),
        };
        store.save_calls(&ledger).await.expect("save");
        assert_eq!(store.load_calls().await, ledger);
        // The record of before (a bare list) is still read: nothing spent is forgotten
        std::fs::write(dir.join(CALLS_FILE), b"[[100,299]]").expect("old record");
        assert_eq!(store.load_calls().await.spent, vec![(100, 299)]);

        // A damaged file is ignored, not fatal
        std::fs::write(dir.join(CELLS_DIR).join("1_2.json"), b"{not json").expect("write");
        assert_eq!(store.load_cells().await, vec![]);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[tokio::test]
    async fn keeps_radar_frames_and_drops_old_ones() {
        let dir = folder("radar");
        // Frames in Radar-DPC's colours from before the repainting are dropped
        std::fs::create_dir_all(dir.join(OLD_RADAR_DIR).join("202612010900")).expect("old frame");
        let store = Store::try_new(&dir).expect("store");
        assert!(!dir.join(OLD_RADAR_DIR).exists());
        let frame = |time: OffsetDateTime| Frame {
            time,
            tiles: HashMap::from([(
                TileId {
                    zoom: 8,
                    x: 135,
                    y: 92,
                },
                Bytes::from_static(b"\x89PNG"),
            )]),
        };
        let (old, new) = (
            datetime!(2026-12-01 10:00 UTC),
            datetime!(2026-12-01 12:00 UTC),
        );
        store.save_frame(&frame(old)).await.expect("save");
        store.save_frame(&frame(new)).await.expect("save");
        assert_eq!(
            store.load_frames(datetime!(2026-12-01 09:00 UTC)).await,
            vec![frame(old), frame(new)]
        );
        assert_eq!(
            store.load_frames(datetime!(2026-12-01 11:00 UTC)).await,
            vec![frame(new)]
        );
        store
            .keep_frames(&["202612011200".to_owned()])
            .await
            .expect("prune");
        assert_eq!(
            store.load_frames(datetime!(2026-12-01 09:00 UTC)).await,
            vec![frame(new)]
        );

        // A save cut short by a restart: never loaded, removed by the next pruning
        let cut = dir.join(RADAR_DIR).join("202612011205.part");
        std::fs::create_dir_all(&cut).expect("partial frame");
        std::fs::write(cut.join("8-135-92.png"), b"\x89PNG").expect("one tile of many");
        assert_eq!(
            store.load_frames(datetime!(2026-12-01 09:00 UTC)).await,
            vec![frame(new)]
        );
        store
            .keep_frames(&["202612011200".to_owned()])
            .await
            .expect("prune");
        assert!(!cut.exists());
        // A complete frame with a damaged tile (e.g. emptied by a power cut): skipped whole
        let damaged = dir.join(RADAR_DIR).join("202612011155");
        std::fs::create_dir_all(&damaged).expect("damaged frame");
        std::fs::write(damaged.join("8-135-92.png"), b"").expect("empty tile");
        assert_eq!(
            store.load_frames(datetime!(2026-12-01 09:00 UTC)).await,
            vec![frame(new)]
        );
        // Saving a frame again replaces it whole
        store.save_frame(&frame(new)).await.expect("save again");
        assert_eq!(
            store.load_frames(datetime!(2026-12-01 09:00 UTC)).await,
            vec![frame(new)]
        );
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn reads_tile_names() {
        assert_eq!(
            parse_tile_name("8-135-92.png"),
            Some(TileId {
                zoom: 8,
                x: 135,
                y: 92
            })
        );
        assert_eq!(parse_tile_name("8-135.png"), None);
        assert_eq!(parse_tile_name("8-135-92-1.png"), None);
        assert_eq!(parse_tile_name("8-135-92.part"), None);
    }
}
