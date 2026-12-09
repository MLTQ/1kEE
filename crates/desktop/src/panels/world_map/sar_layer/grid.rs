//! 3-tier offline reader for Global Sentinel-1 SAR (4096 overview -> 1 km global -> 90 m tiles).
use crate::model::sar::SarKind;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub(super) const GLOBAL_WIDTH: usize = 36_000;
pub(super) const GLOBAL_HEIGHT: usize = 18_000;
pub(super) const PPD: f32 = 100.0;
pub(super) const OVERVIEW: [usize; 2] = [4096, 2048];
pub(super) const TILE_SIZE: usize = 1200;
const NODATA: u8 = 0;

/// Geographic bounding window (whole-degree snapped for cache stability).
/// `west` and `east` may extend past ±180° for dateline-crossing windows.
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
        let margin = (half * 2.2).clamp(0.5, 30.0);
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TierUsed {
    Overview,
    Global1km,
    Native90m { tiles: usize },
}

pub(super) struct ReadResult {
    pub image: egui::ColorImage,
    pub tier: TierUsed,
}

pub(super) fn canonical_tile_name(lat_south: i32, lon_west: i32) -> String {
    format!("lat{lat_south:+03}_lon{lon_west:+04}.bil")
}

/// Perceptually uniform physical colormap for Sentinel-1 Coherence & Backscatter.
pub(super) fn color(kind: SarKind, value: u8) -> egui::Color32 {
    if value == NODATA {
        return egui::Color32::TRANSPARENT;
    }
    match kind {
        SarKind::Coherence12 => {
            // value 1..100 -> coherence 0.01..1.00
            let t = ((value as f32) / 100.0).clamp(0.0, 1.0);
            // Deep slate-indigo -> cyan-teal -> bright amber-gold (high coherence rock/urban)
            let stops: [(f32, [f32; 3]); 4] = [
                (0.00, [16.0, 22.0, 44.0]),
                (0.35, [22.0, 96.0, 134.0]),
                (0.70, [74.0, 198.0, 178.0]),
                (1.00, [250.0, 224.0, 120.0]),
            ];
            lerp_stops(&stops, t)
        }
        SarKind::Backscatter => {
            // value 1..255 -> -28..+10 dB; enhance mid-range radar contrast
            let t = (((value as f32 - 1.0) / 254.0).clamp(0.0, 1.0)).powf(0.88);
            // Crisp radar charcoal -> steel blue-silver -> icy white-cyan for urban/ridge scatterers
            let stops: [(f32, [f32; 3]); 4] = [
                (0.00, [10.0, 14.0, 22.0]),
                (0.40, [62.0, 78.0, 96.0]),
                (0.75, [168.0, 194.0, 212.0]),
                (1.00, [242.0, 250.0, 255.0]),
            ];
            lerp_stops(&stops, t)
        }
    }
}

fn lerp_stops(stops: &[(f32, [f32; 3])], t: f32) -> egui::Color32 {
    for pair in stops.windows(2) {
        let (t0, c0) = pair[0];
        let (t1, c1) = pair[1];
        if t <= t1 {
            let f = if t1 > t0 { (t - t0) / (t1 - t0) } else { 0.0 };
            let r = (c0[0] + (c1[0] - c0[0]) * f).round() as u8;
            let g = (c0[1] + (c1[1] - c0[1]) * f).round() as u8;
            let b = (c0[2] + (c1[2] - c0[2]) * f).round() as u8;
            return egui::Color32::from_rgb(r, g, b);
        }
    }
    let last = stops.last().unwrap().1;
    egui::Color32::from_rgb(last[0] as u8, last[1] as u8, last[2] as u8)
}

pub(super) fn read_image(
    product_root: &Path,
    kind: SarKind,
    window: Option<Window>,
    max_edge: usize,
) -> Result<ReadResult, String> {
    if max_edge == 0 || max_edge > 4096 {
        return Err("Invalid SAR texture limit".into());
    }
    match window {
        None => read_overview(product_root, kind),
        Some(win) => read_window(product_root, kind, win, max_edge),
    }
}

fn read_overview(product_root: &Path, kind: SarKind) -> Result<ReadResult, String> {
    let path = product_root.join("overview_4096x2048.bil");
    let expected = (OVERVIEW[0] * OVERVIEW[1]) as u64;
    let bytes = std::fs::read(&path).map_err(|e| {
        format!(
            "SAR data unavailable at {}: {e}. Run scripts/fetch_sar.py first.",
            path.display()
        )
    })?;
    if bytes.len() as u64 != expected {
        return Err(format!("Incomplete SAR overview grid: {}", path.display()));
    }
    let pixels = bytes.into_iter().map(|v| color(kind, v)).collect();
    Ok(ReadResult {
        image: egui::ColorImage {
            size: OVERVIEW,
            pixels,
        },
        tier: TierUsed::Overview,
    })
}

fn read_window(
    product_root: &Path,
    kind: SarKind,
    win: Window,
    max_edge: usize,
) -> Result<ReadResult, String> {
    let lon_span = win.lon_span();
    let lat_span = win.lat_span();
    if lon_span == 0 || lat_span == 0 || lon_span > 360 || lat_span > 180 {
        return Err("Invalid SAR geographic window".into());
    }

    // Load any available native ~90 m (1200x1200) tiles when zoomed in (<= 8 deg).
    let mut native_tiles: HashMap<(i32, i32), Vec<u8>> = HashMap::new();
    let tiles_dir = product_root.join("tiles");
    if lon_span <= 8 && lat_span <= 8 && tiles_dir.is_dir() {
        let expected_tile = TILE_SIZE * TILE_SIZE;
        for lat_s in win.south_deg..win.north_deg {
            for lon_raw in win.west_deg..win.east_deg {
                let lon_w = (lon_raw + 180).rem_euclid(360) - 180;
                let tile_path = tiles_dir.join(canonical_tile_name(lat_s, lon_w));
                if let Ok(buf) = std::fs::read(&tile_path)
                    && buf.len() == expected_tile
                {
                    native_tiles.insert((lat_s, lon_w), buf);
                }
            }
        }
    }

    // Choose target sampling density: 1200 px/deg if native 90 m tiles are present,
    // else 100 px/deg (1 km global). Clamp to max_edge preserving aspect ratio.
    let src_ppd = if !native_tiles.is_empty() {
        TILE_SIZE
    } else {
        PPD as usize
    };
    let raw_w = lon_span * src_ppd;
    let raw_h = lat_span * src_ppd;
    let out_w = raw_w.min(max_edge).max(1);
    let out_h = raw_h.min(max_edge).max(1);

    // Open global 1 km fallback grid for any cell without a 90 m tile.
    let global_path = product_root.join("global_36000x18000.bil");
    let mut global_file = std::fs::File::open(&global_path).map_err(|e| {
        format!(
            "Cannot open global SAR grid {}: {e}",
            global_path.display()
        )
    })?;
    let expected_global = (GLOBAL_WIDTH * GLOBAL_HEIGHT) as u64;
    if global_file.metadata().map_err(|e| e.to_string())?.len() != expected_global {
        return Err(format!("Incomplete global SAR grid: {}", global_path.display()));
    }

    let g_x0 = ((win.west_deg + 180) as f32 * PPD).round() as i32;
    let g_w = (lon_span as f32 * PPD).round() as usize;
    let mut g_row = vec![0u8; g_w];
    let mut cached_g_y: Option<i32> = None;

    let mut pixels = Vec::with_capacity(out_w * out_h);
    let west_f = win.west_deg as f64;
    let north_f = win.north_deg as f64;
    let lon_span_f = lon_span as f64;
    let lat_span_f = lat_span as f64;

    for out_y in 0..out_h {
        let lat = north_f - ((out_y as f64 + 0.5) / out_h as f64) * lat_span_f;
        let lat_s = (lat.floor() as i32).clamp(-90, 89);
        let tile_py = (((lat_s as f64 + 1.0) - lat) * TILE_SIZE as f64)
            .floor()
            .clamp(0.0, (TILE_SIZE - 1) as f64) as usize;

        let g_y = ((90.0 - lat) * PPD as f64).floor() as i32;
        let need_global_row = native_tiles.len() < lon_span * lat_span;
        if need_global_row && cached_g_y != Some(g_y) {
            if (0..GLOBAL_HEIGHT as i32).contains(&g_y) {
                read_global_row(&mut global_file, g_y as usize, g_x0, &mut g_row)?;
            } else {
                g_row.fill(NODATA);
            }
            cached_g_y = Some(g_y);
        }

        for out_x in 0..out_w {
            let lon = west_f + ((out_x as f64 + 0.5) / out_w as f64) * lon_span_f;
            let lon_raw = lon.floor() as i32;
            let lon_w = (lon_raw + 180).rem_euclid(360) - 180;

            let val = if let Some(tile) = native_tiles.get(&(lat_s, lon_w)) {
                let frac_x = (lon - lon_raw as f64).clamp(0.0, 0.999_999);
                let tile_px = (frac_x * TILE_SIZE as f64) as usize;
                tile[tile_py * TILE_SIZE + tile_px]
            } else {
                let gx = (((lon - west_f) * PPD as f64).floor() as usize).min(g_w - 1);
                g_row[gx]
            };
            pixels.push(color(kind, val));
        }
    }

    let tier = if !native_tiles.is_empty() {
        TierUsed::Native90m {
            tiles: native_tiles.len(),
        }
    } else {
        TierUsed::Global1km
    };

    Ok(ReadResult {
        image: egui::ColorImage {
            size: [out_w, out_h],
            pixels,
        },
        tier,
    })
}

fn read_global_row(
    file: &mut (impl Read + Seek),
    y: usize,
    x_start: i32,
    row: &mut [u8],
) -> Result<(), String> {
    let start = x_start.rem_euclid(GLOBAL_WIDTH as i32) as usize;
    let first = row.len().min(GLOBAL_WIDTH - start);
    file.seek(SeekFrom::Start((y * GLOBAL_WIDTH + start) as u64))
        .and_then(|_| file.read_exact(&mut row[..first]))
        .map_err(|e| e.to_string())?;
    if first < row.len() {
        file.seek(SeekFrom::Start((y * GLOBAL_WIDTH) as u64))
            .and_then(|_| file.read_exact(&mut row[first..]))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "grid_tests.rs"]
mod tests;
