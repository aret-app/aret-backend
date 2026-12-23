//! Aret's rain colours: a blue scale, light for drizzle to deep blue for downpours and violet for
//! the extreme, as on weather radar apps. Radar-DPC's pictures are rain rates; weather-svc paints
//! them in this scale, so every radar picture in Aret, demo included, uses one scale. Radar-DPC's
//! licence (CC BY-SA) allows adapting it, credited and shared alike.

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
}
