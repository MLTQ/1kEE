//! Sparse multi-resolution reader for Global + Regional Orbital InSAR VLM (mm/yr).
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

pub(super) const OVERVIEW: [usize; 2] = [4096, 2048];
const NODATA: i16 = i16::MIN;

#[derive(Deserialize)]
pub(super) struct TileEntry {
    pub size: [usize; 2],
    pub source: String,
}

#[derive(Deserialize)]
pub(super) struct Manifest {
    pub schema: u32,
    pub units: String,
    pub scale: f32,
    pub nodata: i16,
    pub tiles: HashMap<String, TileEntry>,
}

/// Geographic bounding window snapped to whole degrees.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Window {
    pub west_deg: i32,
    pub south_deg: i32,
    pub east_deg: i32,
    pub north_deg: i32,
}

impl Window {
    pub fn from_bounds(west: f32, south: f32, east: f32, north: f32) -> Option<Self> {
        if ![west, south, east, north].iter().all(|v| v.is_finite()) {
            return None;
        }
        let w = west.floor() as i32;
        let e = (east.ceil() as i32).min(w + 360);
        let s = (south.floor() as i32).max(-90);
        let n = (north.ceil() as i32).min(90);
        if e <= w || n <= s {
            return None;
        }
        Some(Self {
            west_deg: w,
            south_deg: s,
            east_deg: e,
            north_deg: n,
        })
    }

    pub fn around(lat: f32, lon: f32, half: f32) -> Option<Self> {
        let margin = (half * 2.2).clamp(0.5, 25.0);
        Self::from_bounds(lon - margin, lat - margin, lon + margin, lat + margin)
    }

    pub fn bounds(self) -> [f32; 4] {
        [
            self.west_deg as f32,
            self.south_deg as f32,
            self.east_deg as f32,
            self.north_deg as f32,
        ]
    }

    pub fn lon_span(self) -> usize {
        (self.east_deg - self.west_deg).max(0) as usize
    }

    pub fn lat_span(self) -> usize {
        (self.north_deg - self.south_deg).max(0) as usize
    }
}

pub(super) struct ReadResult {
    pub image: egui::ColorImage,
    pub tiles_used: usize,
    pub total_tiles: usize,
    pub best_spacing_m: Option<u32>,
    pub sources: Vec<String>,
}

pub(super) fn tile_key(lat_south: i32, lon_west: i32) -> String {
    format!("lat{lat_south:+03}_lon{lon_west:+04}")
}

/// Diverging perceptual colormap for Vertical Land Motion (mm/yr):
/// Negative (subsidence) = amber -> crimson-orange; Zero = dark slate; Positive (uplift) = cyan-blue.
pub(super) fn color(raw_tenths: i16, limit_mm_yr: f32) -> egui::Color32 {
    if raw_tenths == NODATA || !limit_mm_yr.is_finite() || limit_mm_yr <= 0.0 {
        return egui::Color32::TRANSPARENT;
    }
    let mm_yr = raw_tenths as f32 * 0.1;
    let t = (mm_yr / limit_mm_yr).clamp(-1.0, 1.0);
    let neutral = [32.0, 38.0, 46.0];
    let mag = t.abs().powf(0.75);
    let end = if t < 0.0 {
        // Subsiding / downward deflection: hot orange-red
        [242.0, 82.0, 44.0]
    } else {
        // Uplifting / upward deflection: crisp cyan-blue
        [44.0, 186.0, 238.0]
    };
    let r = (neutral[0] + (end[0] - neutral[0]) * mag).round() as u8;
    let g = (neutral[1] + (end[1] - neutral[1]) * mag).round() as u8;
    let b = (neutral[2] + (end[2] - neutral[2]) * mag).round() as u8;
    // Keep near-zero pixels subtle so basemap & terrain stay readable underneath.
    let alpha = (135.0 + 120.0 * mag).round().clamp(135.0, 255.0) as u8;
    egui::Color32::from_rgba_unmultiplied(r, g, b, alpha)
}

fn load_manifest(root: &Path) -> Result<Manifest, String> {
    let path = root.join("manifest.json");
    let raw = std::fs::read(&path).map_err(|e| {
        format!(
            "Orbital InSAR data unavailable at {}: {e}. Run scripts/fetch_insar.py first.",
            path.display()
        )
    })?;
    let meta: Manifest = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    if meta.schema != 1
        || meta.units != "mm/yr"
        || (meta.scale - 0.1).abs() > 1e-4
        || meta.nodata != NODATA
    {
        return Err("Invalid Orbital InSAR manifest metadata".into());
    }
    Ok(meta)
}

pub(super) fn read_image(
    root: &Path,
    window: Option<Window>,
    limit_mm_yr: f32,
    max_edge: usize,
) -> Result<ReadResult, String> {
    if max_edge == 0 || max_edge > 4096 {
        return Err("Invalid InSAR texture limit".into());
    }
    let meta = load_manifest(root)?;
    match window {
        None => read_overview(root, &meta, limit_mm_yr),
        Some(win) => read_window(root, &meta, win, limit_mm_yr, max_edge),
    }
}

fn read_overview(root: &Path, meta: &Manifest, limit_mm_yr: f32) -> Result<ReadResult, String> {
    let path = root.join("overview_4096x2048.bil");
    let expected = (OVERVIEW[0] * OVERVIEW[1] * 2) as u64;
    let bytes = std::fs::read(&path)
        .map_err(|e| format!("Cannot open InSAR overview {}: {e}", path.display()))?;
    if bytes.len() as u64 != expected {
        return Err(format!("Incomplete InSAR overview: {}", path.display()));
    }
    let pixels = bytes
        .chunks_exact(2)
        .map(|b| color(i16::from_le_bytes([b[0], b[1]]), limit_mm_yr))
        .collect();
    let sources: BTreeSet<String> = meta.tiles.values().map(|t| t.source.clone()).collect();
    Ok(ReadResult {
        image: egui::ColorImage {
            size: OVERVIEW,
            pixels,
        },
        tiles_used: 0,
        total_tiles: meta.tiles.len(),
        best_spacing_m: None,
        sources: sources.into_iter().collect(),
    })
}

fn read_window(
    root: &Path,
    meta: &Manifest,
    win: Window,
    limit_mm_yr: f32,
    max_edge: usize,
) -> Result<ReadResult, String> {
    let lon_span = win.lon_span();
    let lat_span = win.lat_span();
    if lon_span == 0 || lat_span == 0 || lon_span > 360 || lat_span > 180 {
        return Err("Invalid InSAR window".into());
    }

    let tiles_dir = root.join("tiles");
    let mut loaded: HashMap<(i32, i32), (usize, usize, Vec<u8>)> = HashMap::new();
    let mut max_ppd = 0usize;
    let mut sources = BTreeSet::new();

    for lat_s in win.south_deg..win.north_deg {
        for lon_raw in win.west_deg..win.east_deg {
            let lon_w = (lon_raw + 180).rem_euclid(360) - 180;
            let key = tile_key(lat_s, lon_w);
            let Some(entry) = meta.tiles.get(&key) else {
                continue;
            };
            let [tw, th] = entry.size;
            if tw == 0 || th == 0 || tw > 4096 || th > 4096 {
                continue;
            }
            let path = tiles_dir.join(format!("{key}.bil"));
            if let Ok(buf) = std::fs::read(&path)
                && buf.len() == tw * th * 2
            {
                max_ppd = max_ppd.max(tw).max(th);
                sources.insert(entry.source.clone());
                loaded.insert((lat_s, lon_w), (tw, th, buf));
            }
        }
    }

    if loaded.is_empty() {
        return Ok(ReadResult {
            image: egui::ColorImage {
                size: [1, 1],
                pixels: vec![egui::Color32::TRANSPARENT],
            },
            tiles_used: 0,
            total_tiles: meta.tiles.len(),
            best_spacing_m: None,
            sources: Vec::new(),
        });
    }

    let out_w = (lon_span * max_ppd).min(max_edge).max(1);
    let out_h = (lat_span * max_ppd).min(max_edge).max(1);
    let mut pixels = Vec::with_capacity(out_w * out_h);

    let west_f = win.west_deg as f64;
    let north_f = win.north_deg as f64;
    let lon_span_f = lon_span as f64;
    let lat_span_f = lat_span as f64;

    for out_y in 0..out_h {
        let lat = north_f - ((out_y as f64 + 0.5) / out_h as f64) * lat_span_f;
        let lat_s = (lat.floor() as i32).clamp(-90, 89);
        let frac_y = ((lat_s as f64 + 1.0) - lat).clamp(0.0, 0.999_999);

        for out_x in 0..out_w {
            let lon = west_f + ((out_x as f64 + 0.5) / out_w as f64) * lon_span_f;
            let lon_raw = lon.floor() as i32;
            let lon_w = (lon_raw + 180).rem_euclid(360) - 180;

            let pixel = if let Some((tw, th, buf)) = loaded.get(&(lat_s, lon_w)) {
                let frac_x = (lon - lon_raw as f64).clamp(0.0, 0.999_999);
                let px = (frac_x * *tw as f64) as usize;
                let py = (frac_y * *th as f64) as usize;
                let off = (py * *tw + px) * 2;
                let raw = i16::from_le_bytes([buf[off], buf[off + 1]]);
                color(raw, limit_mm_yr)
            } else {
                egui::Color32::TRANSPARENT
            };
            pixels.push(pixel);
        }
    }

    let best_spacing_m = Some((111_320.0 / max_ppd as f64).round() as u32);
    Ok(ReadResult {
        image: egui::ColorImage {
            size: [out_w, out_h],
            pixels,
        },
        tiles_used: loaded.len(),
        total_tiles: meta.tiles.len(),
        best_spacing_m,
        sources: sources.into_iter().collect(),
    })
}

#[cfg(test)]
#[path = "grid_tests.rs"]
mod tests;
