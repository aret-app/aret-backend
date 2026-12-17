//! The trail network saved to disk, so a restart loads it in seconds instead of reading every route
//! and building it again: building the network of all of Italy holds the routes and the network at
//! once, the memory peak of places-svc, and takes a minute or more. It's built only when a new
//! catalogue is loaded (weekly).
//!
//! One gzip JSON file in [`DATA_DIR_ENV`], named after the catalogue version it was built from;
//! older ones are deleted once a new one is saved. A missing, older or unreadable file means the
//! network is built from the database as before.

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::network::{Edge, Network};

/// The folder the network is saved in; unset, it isn't saved.
pub const DATA_DIR_ENV: &str = "PLACES_DATA_DIR";

const PREFIX: &str = "network-";
const SUFFIX: &str = ".json.gz";

/// What is written: the network's nodes and edges; its lookups are rebuilt on loading.
#[derive(Serialize)]
struct Written<'a> {
    nodes: &'a [(f64, f64)],
    edges: &'a [Edge],
}

#[derive(Deserialize)]
struct Read {
    nodes: Vec<(f64, f64)>,
    edges: Vec<Edge>,
}

/// The file for a catalogue `version` (the routes' and places' SHA-256, hex).
fn file(folder: &Path, version: &str) -> PathBuf {
    folder.join(format!("{PREFIX}{version}{SUFFIX}"))
}

/// The network saved for `version`, or `None` if there is none (or it can't be read: a warning,
/// and the caller builds it).
pub fn load(folder: &Path, version: &str) -> Option<Network> {
    let path = file(folder, version);
    let reader = match File::open(&path) {
        Ok(reader) => reader,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "can't open the saved trail network");
            return None;
        }
    };
    let decoder = flate2::read::GzDecoder::new(BufReader::new(reader));
    match serde_json::from_reader::<_, Read>(BufReader::new(decoder)) {
        Ok(read) => Some(Network::from_parts(read.nodes, read.edges)),
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "the saved trail network is unreadable");
            None
        }
    }
}

/// Saves `network` for `version`, then deletes networks saved for other versions. Written to a
/// temporary file first: a crash never leaves half a file under the real name.
pub fn save(folder: &Path, version: &str, network: &Network) -> std::io::Result<()> {
    let path = file(folder, version);
    let partial = path.with_extension("partial");
    {
        let mut encoder = flate2::write::GzEncoder::new(
            BufWriter::new(File::create(&partial)?),
            flate2::Compression::fast(),
        );
        let written = Written {
            nodes: &network.nodes,
            edges: &network.edges,
        };
        serde_json::to_writer(&mut encoder, &written)?;
        encoder.finish()?.flush()?;
    }
    std::fs::rename(&partial, &path)?;
    for entry in std::fs::read_dir(folder)? {
        let other = entry?.path();
        let name = other
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if other != path && name.starts_with(PREFIX) {
            std::fs::remove_file(&other)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::tests::straight;

    #[test]
    fn a_saved_network_loads_the_same() {
        let folder = std::env::temp_dir().join(format!("places-saved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).expect("folder");
        // Two routes crossing: a junction, four edges
        let north = straight(1, (10.0, 44.0), 5, 500.0, 10.0);
        let mut east = straight(2, (9.998, 44.002), 5, 500.0, 0.0);
        east.lines[0] = (0..5)
            .map(|i| (9.998 + 0.001 * f64::from(i), 44.002))
            .collect();
        let built = Network::build(&[north, east]);
        assert!(built.edges.len() >= 4, "a junction");

        assert!(load(&folder, "v1").is_none(), "nothing saved yet");
        save(&folder, "v1", &built).expect("save");
        let loaded = load(&folder, "v1").expect("load");
        assert_eq!(loaded.nodes, built.nodes);
        assert_eq!(loaded.edges, built.edges);
        // Its lookups work as the built one's
        assert_eq!(
            loaded.nearest_node((10.0, 44.002), 50.0),
            built.nearest_node((10.0, 44.002), 50.0)
        );
        assert!(load(&folder, "v2").is_none(), "another catalogue");

        // A newer catalogue's network replaces the old file
        save(&folder, "v2", &built).expect("save");
        assert!(load(&folder, "v1").is_none(), "old one deleted");
        assert!(load(&folder, "v2").is_some());

        // A damaged file is ignored: the network gets built again
        std::fs::write(file(&folder, "v3"), b"not gzip").expect("write");
        assert!(load(&folder, "v3").is_none());
        let _ = std::fs::remove_dir_all(&folder);
    }
}
