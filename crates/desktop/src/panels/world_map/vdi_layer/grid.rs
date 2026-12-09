//! Sparse multi-resolution reader for the Fused Void & Deflection Index (VDI).
//! Pixel format: 4 bytes/pixel little-endian [vdi_centi: i16, conc_pct: u8, n_mod: u8].
use crate::model::sar::VdiPolarity;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

pub(super) const OVERVIEW: [usize; 2] = [4096, 2048];
pub(super) const NODATA: i16 = i16::MIN;

#[derive(Deserialize)]
pub(super) struct TileEntry {
    pub size: [usize; 2],
    pub max_mod: u8,
    pub sources: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct Manifest {
    pub schema: u32,
    pub units: String,
    pub scale: f32,
    pub nodata: i16,
    pub bytes_per_pixel: usize,
    pub tiles: HashMap<String, TileEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Filter {
    pub polarity: VdiPolarity,
    /// `min_sigma * 100` quantized so `Filter` implements `Eq + Hash`.
    pub min_centi: i16,
    pub min_concordance: u8,
    pub min_modalities: u8,
}

impl Filter {
    pub fn new(polarity: VdiPolarity, min_sigma: f32, min_concordance: u8, min_modalities: u8) -> Self {
        Self {
            polarity,
            min_centi: (min_sigma.clamp(0.0, 5.0) * 100.0).round() as i16,
            min_concordance: min_concordance.min(100),
            min_modalities: min_modalities.clamp(1, 5),
        }
    }
}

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
    pub max_modalities: u8,
    pub best_spacing_m: Option<u32>,
    pub sources: Vec<String>,
}

pub(super) fn tile_key(lat_south: i32, lon_west: i32) -> String {
    format!("lat{lat_south:+03}_lon{lon_west:+04}")
}

/// Diverging HOTBOD VDI colormap with live threshold, polarity, concordance & modality gating:
/// +VDI (Void / Soft / Subsiding) = warm amber -> hot crimson-magenta
/// -VDI (Rigid / Dense / Uplifting) = cool steel -> electric cyan
pub(super) fn color_pixel(vdi_centi: i16, conc_pct: u8, n_mod: u8, filter: Filter) -> egui::Color32 {
    if vdi_centi == NODATA || n_mod < filter.min_modalities || conc_pct < filter.min_concordance {
        return egui::Color32::TRANSPARENT;
    }
    match filter.polarity {
        VdiPolarity::VoidOnly if vdi_centi < filter.min_centi => return egui::Color32::TRANSPARENT,
        VdiPolarity::RigidOnly if -vdi_centi < filter.min_centi => return egui::Color32::TRANSPARENT,
        VdiPolarity::All if vdi_centi.saturating_abs() < filter.min_centi => {
            return egui::Color32::TRANSPARENT;
        }
        _ => {}
    }
    color_swatch(vdi_centi as f32 * 0.01)
}

pub(super) fn color_swatch(vdi_sigma: f32) -> egui::Color32 {
    let t = (vdi_sigma / 2.0).clamp(-1.0, 1.0);
    let mag = t.abs().powf(0.72);
    let neutral = [30.0, 36.0, 48.0];
    let end = if t >= 0.0 {
        // +VDI = Void / Soft / Subsiding: hot orange-magenta
        if t > 0.65 {
            [252.0, 68.0, 118.0]
        } else {
            [248.0, 112.0, 44.0]
        }
    } else {
        // -VDI = Rigid / Dense / Uplifting: crisp electric cyan
        [46.0, 212.0, 248.0]
    };
    let r = (neutral[0] + (end[0] - neutral[0]) * mag).round() as u8;
    let g = (neutral[1] + (end[1] - neutral[1]) * mag).round() as u8;
    let b = (neutral[2] + (end[2] - neutral[2]) * mag).round() as u8;
    let alpha = (95.0 + 160.0 * mag).round().clamp(95.0, 255.0) as u8;
    egui::Color32::from_rgba_unmultiplied(r, g, b, alpha)
}

fn load_manifest(root: &Path) -> Result<Manifest, String> {
    let path = root.join("manifest.json");
    let raw = std::fs::read(&path).map_err(|e| {
        format!(
            "Fused VDI data unavailable at {}: {e}. Run scripts/build_vdi.py first.",
            path.display()
        )
    })?;
    let meta: Manifest = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    if meta.schema != 1
        || meta.units != "sigma"
        || (meta.scale - 0.01).abs() > 1e-5
        || meta.nodata != NODATA
        || meta.bytes_per_pixel != 4
    {
        return Err("Invalid Fused VDI manifest metadata".into());
    }
    Ok(meta)
}

pub(super) fn read_image(
    root: &Path,
    window: Option<Window>,
    filter: Filter,
    max_edge: usize,
) -> Result<ReadResult, String> {
    if max_edge == 0 || max_edge > 4096 {
        return Err("Invalid VDI texture limit".into());
    }
    let meta = load_manifest(root)?;
    match window {
        None => read_overview(root, &meta, filter),
        Some(win) => read_window(root, &meta, win, filter, max_edge),
    }
}

fn read_overview(root: &Path, meta: &Manifest, filter: Filter) -> Result<ReadResult, String> {
    let path = root.join("overview_4096x2048.bil");
    let expected = (OVERVIEW[0] * OVERVIEW[1] * 4) as u64;
    let bytes = std::fs::read(&path)
        .map_err(|e| format!("Cannot open VDI overview {}: {e}", path.display()))?;
    if bytes.len() as u64 != expected {
        return Err(format!("Incomplete VDI overview: {}", path.display()));
    }
    let mut max_mod = 0u8;
    let pixels = bytes
        .chunks_exact(4)
        .map(|b| {
            let vdi = i16::from_le_bytes([b[0], b[1]]);
            let conc = b[2];
            let nmod = b[3];
            if vdi != NODATA {
                max_mod = max_mod.max(nmod);
            }
            color_pixel(vdi, conc, nmod, filter)
        })
        .collect();
    let sources: BTreeSet<String> = meta
        .tiles
        .values()
        .flat_map(|t| t.sources.iter().cloned())
        .collect();
    Ok(ReadResult {
        image: egui::ColorImage {
            size: OVERVIEW,
            pixels,
        },
        tiles_used: 0,
        total_tiles: meta.tiles.len(),
        max_modalities: max_mod,
        best_spacing_m: None,
        sources: sources.into_iter().collect(),
    })
}

fn read_window(
    root: &Path,
    meta: &Manifest,
    win: Window,
    filter: Filter,
    max_edge: usize,
) -> Result<ReadResult, String> {
    let lon_span = win.lon_span();
    let lat_span = win.lat_span();
    if lon_span == 0 || lat_span == 0 || lon_span > 360 || lat_span > 180 {
        return Err("Invalid VDI window".into());
    }

    let tiles_dir = root.join("tiles");
    let mut loaded: HashMap<(i32, i32), (usize, usize, Vec<u8>)> = HashMap::new();
    let mut max_ppd = 0usize;
    let mut max_mod = 0u8;
    let mut sources = BTreeSet::new();

    for lat_s in win.south_deg..win.north_deg {
        for lon_raw in win.west_deg..win.east_deg {
            let lon_w = (lon_raw + 180).rem_euclid(360) - 180;
            let key = tile_key(lat_s, lon_w);
            let Some(entry) = meta.tiles.get(&key) else {
                continue;
            };
            if entry.max_mod < filter.min_modalities {
                continue;
            }
            let [tw, th] = entry.size;
            if tw == 0 || th == 0 || tw > 4096 || th > 4096 {
                continue;
            }
            let path = tiles_dir.join(format!("{key}.bil"));
            if let Ok(buf) = std::fs::read(&path)
                && buf.len() == tw * th * 4
            {
                max_ppd = max_ppd.max(tw).max(th);
                max_mod = max_mod.max(entry.max_mod);
                for s in &entry.sources {
                    sources.insert(s.clone());
                }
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
            max_modalities: 0,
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
                let off = (py * *tw + px) * 4;
                let vdi = i16::from_le_bytes([buf[off], buf[off + 1]]);
                let conc = buf[off + 2];
                let nmod = buf[off + 3];
                color_pixel(vdi, conc, nmod, filter)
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
        max_modalities: max_mod,
        best_spacing_m,
        sources: sources.into_iter().collect(),
    })
}

#[cfg(test)]
#[path = "grid_tests.rs"]
mod tests;
