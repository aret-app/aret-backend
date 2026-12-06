//! Aret's rain colours: a blue scale, light for drizzle to deep blue for downpours and violet for
//! the extreme, as on weather radar apps. Radar-DPC's tiles come in its own colours (cyan, green,
//! yellow, red, purple); weather-svc reads the rain rate back from each pixel and repaints it, so
//! every radar picture in Aret, demo included, uses one scale. Radar-DPC's licence (CC BY-SA)
//! allows adapting it, credited and shared alike.

use std::collections::HashMap;

use axum::body::Bytes;

/// One step of the scale: from this rain rate on, this colour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RainStep {
    /// Rain rate where the step starts, mm/h.
    pub from_mm_h: f64,
    /// Colour and opacity.
    pub rgba: [u8; 4],
}

/// The scale. Below the first step there is no rain to show (Radar-DPC: "assente" under 0.5 mm/h).
pub const RAIN_SCALE: [RainStep; 7] = [
    RainStep {
        from_mm_h: 0.5,
        rgba: [0xA6, 0xD8, 0xFF, 140],
    },
    RainStep {
        from_mm_h: 2.0,
        rgba: [0x6F, 0xB4, 0xFF, 165],
    },
    RainStep {
        from_mm_h: 5.0,
        rgba: [0x3D, 0x85, 0xF0, 185],
    },
    RainStep {
        from_mm_h: 10.0,
        rgba: [0x1F, 0x5B, 0xD6, 200],
    },
    RainStep {
        from_mm_h: 20.0,
        rgba: [0x13, 0x3A, 0xA8, 215],
    },
    RainStep {
        from_mm_h: 50.0,
        rgba: [0x0B, 0x1D, 0x75, 225],
    },
    RainStep {
        from_mm_h: 100.0,
        rgba: [0x5A, 0x1A, 0x9E, 230],
    },
];

/// The colour for a rain rate in mm/h; transparent when there is none to show.
pub fn rain_rgba(mm_h: f64) -> [u8; 4] {
    RAIN_SCALE
        .iter()
        .rev()
        .find(|step| mm_h >= step.from_mm_h)
        .map_or([0, 0, 0, 0], |step| step.rgba)
}

/// `#RRGGBB` of a colour.
pub fn hex(rgba: [u8; 4]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgba[0], rgba[1], rgba[2])
}

/// Radar-DPC's colour ramp for SRI (its WMS legend, `GetLegendGraphic`): rain rate (mm/h), colour
/// and opacity at each point; colours in between are interpolated. Starts at the grey veil that
/// marks the area the radar covers.
const DPC_RAMP: [(f64, [f64; 4]); 8] = [
    (0.0, [0.0, 0.0, 0.0, 51.0]),
    (0.5, [0.0, 255.0, 246.0, 0.0]),
    (10.0, [0.0, 250.0, 250.0, 153.0]),
    (20.0, [0.0, 250.0, 0.0, 178.5]),
    (40.0, [250.0, 250.0, 0.0, 178.5]),
    (60.0, [250.0, 100.0, 0.0, 204.0]),
    (100.0, [250.0, 0.0, 0.0, 178.5]),
    (255.0, [195.0, 0.0, 255.0, 178.5]),
];

/// The rain rate (mm/h) a Radar-DPC pixel shows: the nearest point on its colour ramp. Fully
/// transparent pixels (outside the radar's area) show none.
pub fn dpc_rain(rgba: [u8; 4]) -> f64 {
    if rgba[3] == 0 {
        return 0.0;
    }
    let pixel = rgba.map(f64::from);
    let mut best = (f64::INFINITY, 0.0);
    for pair in DPC_RAMP.windows(2) {
        let ((from_q, from), (to_q, to)) = (pair[0], pair[1]);
        let direction: [f64; 4] = std::array::from_fn(|i| to[i] - from[i]);
        let length2: f64 = direction.iter().map(|d| d * d).sum();
        let along: f64 = (0..4)
            .map(|i| (pixel[i] - from[i]) * direction[i])
            .sum::<f64>()
            / length2;
        let t = along.clamp(0.0, 1.0);
        let distance2: f64 = (0..4)
            .map(|i| (pixel[i] - (from[i] + t * direction[i])).powi(2))
            .sum();
        if distance2 < best.0 {
            best = (distance2, from_q + t * (to_q - from_q));
        }
    }
    best.1
}

/// Repainting a tile failed: not a PNG this code reads.
#[must_use]
#[derive(Debug, thiserror::Error)]
#[error("radar tile: {0}")]
pub struct RecolourError(String);

/// A PNG's pixels as RGBA, with its width and height.
pub fn decode_rgba(png_bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), RecolourError> {
    let fail = |e: &dyn std::fmt::Display| RecolourError(e.to_string());
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| fail(&e))?;
    let mut buffer = vec![
        0;
        reader
            .output_buffer_size()
            .ok_or_else(|| fail(&"too large"))?
    ];
    let info = reader.next_frame(&mut buffer).map_err(|e| fail(&e))?;
    let pixels = &buffer[..info.buffer_size()];
    let channels = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        png::ColorType::Indexed => return Err(fail(&"palette not expanded")),
    };
    let mut rgba = Vec::with_capacity(pixels.len() / channels * 4);
    for pixel in pixels.chunks_exact(channels) {
        rgba.extend_from_slice(&match *pixel {
            [r, g, b, a] => [r, g, b, a],
            [r, g, b] => [r, g, b, 255],
            [v, a] => [v, v, v, a],
            [v] => [v, v, v, 255],
            _ => unreachable!("chunks of 1 to 4 bytes"),
        });
    }
    Ok((rgba, info.width, info.height))
}

/// Radar-DPC RGBA pixels repainted in [`RAIN_SCALE`].
pub fn recolour_rgba(pixels: &[u8]) -> Vec<u8> {
    // Tiles have few distinct colours: repaint each once
    let mut repainted: HashMap<[u8; 4], [u8; 4]> = HashMap::new();
    let mut out = Vec::with_capacity(pixels.len());
    for &rgba in pixels.as_chunks::<4>().0 {
        let colour = *repainted
            .entry(rgba)
            .or_insert_with(|| rain_rgba(dpc_rain(rgba)));
        out.extend_from_slice(&colour);
    }
    out
}

/// A Radar-DPC PNG tile repainted in [`RAIN_SCALE`] (same size, RGBA).
pub fn recolour_dpc(png_bytes: &[u8]) -> Result<Bytes, RecolourError> {
    let (pixels, width, height) = decode_rgba(png_bytes)?;
    encode_rgba(&recolour_rgba(&pixels), width, height).map_err(|e| RecolourError(e.to_string()))
}

/// The tile one zoom out, from four Radar-DPC tiles of `width` × `height` RGBA pixels (north-west,
/// north-east, south-west, south-east; `None` where there is none, read as no rain). Each pixel
/// keeps the heaviest rain of the four it stands for, so an intense cell never fades out when the
/// map zooms out.
pub fn halve_dpc(quads: [Option<&[u8]>; 4], width: u32, height: u32) -> Vec<u8> {
    let (width, height) = (width as usize, height as usize);
    // The four tiles side by side, 2 × width by 2 × height
    let pixel = |x: usize, y: usize| -> [u8; 4] {
        let quad = (y / height) * 2 + x / width;
        let Some(tile) = quads[quad] else {
            return [0; 4];
        };
        let i = ((y % height) * width + x % width) * 4;
        [tile[i], tile[i + 1], tile[i + 2], tile[i + 3]]
    };
    let mut rain: HashMap<[u8; 4], f64> = HashMap::new();
    let mut out = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let mut heaviest = ([0_u8; 4], -1.0);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let rgba = pixel(2 * x + dx, 2 * y + dy);
                let mm_h = *rain.entry(rgba).or_insert_with(|| dpc_rain(rgba));
                if mm_h > heaviest.1 {
                    heaviest = (rgba, mm_h);
                }
            }
            out.extend_from_slice(&heaviest.0);
        }
    }
    out
}

/// RGBA pixels as a PNG.
pub fn encode_rgba(pixels: &[u8], width: u32, height: u32) -> Result<Bytes, png::EncodingError> {
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(pixels)?;
    writer.finish()?;
    Ok(Bytes::from(png))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halving_keeps_the_heaviest_rain() {
        // Radar-DPC colours: light rain (green), heavy rain (red), none (transparent)
        let light = [125, 250, 0, 179];
        let heavy = [250, 0, 0, 179];
        let none = [0, 0, 0, 0];
        assert!(dpc_rain(heavy) > dpc_rain(light));
        // Four 2 × 1 tiles: the north-west one has light rain beside heavy rain
        let north_west = [light, heavy].concat();
        let south_east = [none, light].concat();
        let halved = halve_dpc([Some(&north_west), None, None, Some(&south_east)], 2, 1);
        // Out: 2 × 1. Left pixel stands for the north-west tile's two pixels and the south-west
        // tile's (missing) two: the heavy rain wins. Right: north-east and south-east, light wins.
        assert_eq!(halved, [heavy, light].concat());

        // Decoding and repainting round-trip through PNG
        let png = encode_rgba(&north_west, 2, 1).expect("encode");
        assert_eq!(
            decode_rgba(&png).expect("decode"),
            (north_west.clone(), 2, 1)
        );
        assert_eq!(
            decode_rgba(&recolour_dpc(&png).expect("recolour"))
                .expect("decode")
                .0,
            recolour_rgba(&north_west)
        );
    }

    #[test]
    fn a_blue_scale_from_drizzle_to_downpour() {
        assert_eq!(rain_rgba(0.2)[3], 0, "below 0.5 mm/h: nothing shown");
        assert_eq!(rain_rgba(0.5), RAIN_SCALE[0].rgba);
        assert_eq!(rain_rgba(7.0), RAIN_SCALE[2].rgba);
        assert_eq!(rain_rgba(300.0), RAIN_SCALE[6].rgba);
        // Darker (less light) with every step up to the downpours
        let light = |rgba: [u8; 4]| u32::from(rgba[0]) + u32::from(rgba[1]) + u32::from(rgba[2]);
        assert!(
            RAIN_SCALE[..6]
                .windows(2)
                .all(|w| light(w[1].rgba) < light(w[0].rgba))
        );
        assert!(
            RAIN_SCALE[..6]
                .iter()
                .all(|s| s.rgba[2] > s.rgba[0] && s.rgba[2] > s.rgba[1])
        );
        assert_eq!(hex(RAIN_SCALE[0].rgba), "#A6D8FF");
    }

    #[test]
    fn reads_the_rain_rate_back_from_dpc_colours() {
        // The legend's own colours give their rates back
        assert!((dpc_rain([0, 250, 250, 153]) - 10.0).abs() < 0.01);
        assert!((dpc_rain([0, 250, 0, 179]) - 20.0).abs() < 0.1);
        assert!((dpc_rain([250, 250, 0, 179]) - 40.0).abs() < 0.1);
        assert!((dpc_rain([250, 0, 0, 179]) - 100.0).abs() < 0.1);
        // Halfway along the ramp, halfway between the rates
        assert!((dpc_rain([125, 250, 0, 179]) - 30.0).abs() < 0.5);
        // Pixels seen in real tiles: the grey veil (no rain), faint cyan (light rain)
        assert!(dpc_rain([0, 0, 0, 51]) < 0.5);
        let faint = dpc_rain([0, 255, 246, 13]);
        assert!((0.5..2.0).contains(&faint), "{faint}");
        assert_eq!(dpc_rain([0, 0, 0, 0]), 0.0);
    }

    #[test]
    fn repaints_a_tile() {
        // Four pixels: outside, the veil, 30 mm/h (green-yellow), 150 mm/h (red-purple)
        let dpc = [0, 0, 0, 0, 0, 0, 0, 51, 125, 250, 0, 179, 232, 0, 82, 179];
        let tile = encode_rgba(&dpc, 2, 2).expect("encode");
        let repainted = recolour_dpc(&tile).expect("recolour");

        let decoder = png::Decoder::new(std::io::Cursor::new(repainted.as_ref()));
        let mut reader = decoder.read_info().expect("PNG");
        let mut pixels = vec![0; reader.output_buffer_size().expect("size")];
        reader.next_frame(&mut pixels).expect("pixels");
        assert_eq!(&pixels[0..4], &[0, 0, 0, 0]);
        assert_eq!(&pixels[4..8], &[0, 0, 0, 0], "the veil is dropped");
        assert_eq!(&pixels[8..12], &rain_rgba(30.0));
        assert_eq!(&pixels[12..16], &rain_rgba(150.0));
        assert!(recolour_dpc(b"not a png").is_err());
    }
}
