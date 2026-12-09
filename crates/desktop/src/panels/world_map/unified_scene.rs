//! Single continuous planet-to-metre world map scene.
//!
//! Replaces the split `globe_scene` / `local_terrain_scene` modes with one
//! scale-driven renderer backed by [`MapProjection`] (`f64` ECEF → RTC `f32`)
//! and a shared Reversed-Z `Depth32Float` scene target. Every layer activates
//! and refines continuously by ground resolution (`meters_per_pixel` /
//! `visible_half_extent_deg`) in both **Perspective** and **Orthographic** modes.

use crate::arcgis_source;
use crate::model::{
    ActiveBody, AppModel, ArcGisFeature, GeoJsonGeometry, GeoJsonLayer, GeoPoint,
};
use crate::theme;
use glam::DVec3;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tile_archive::contour_grid::{Bounds as GeoRect, clip_line};

use super::contour_asset::{self, ContourPath};
use super::gebco_depth_fill;
use super::globe_scene::{self, GlobeScene, ProjectedPoint};
use super::local_terrain_scene::{self, deflock_layer};
use super::marker_style::{MapMarker, draw_camera_spire};
use super::projection::{MapProjection, geo_to_ecef};
use super::unified_globe_pass::UnifiedGlobeCallback;
use super::unified_line_pass::{RtcLineBatch, RtcSegmentInstance, UnifiedLineCallback};
use super::unified_scene_target::{BeginSceneCallback, CompositeSceneCallback};

/// LRU cache for static `RtcLineBatch` conversions keyed by
/// `(layer_tag, Arc::as_ptr, variant_key)` so static global/tile vector layers
/// are never re-converted per frame and never suffer full-cache clear hitches.
struct RtcBatchCache {
    tick: u64,
    entries: HashMap<(u64, usize, u64), (u64, RtcLineBatch)>,
}

fn rtc_batch_cache() -> &'static Mutex<RtcBatchCache> {
    static CACHE: OnceLock<Mutex<RtcBatchCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(RtcBatchCache {
            tick: 0,
            entries: HashMap::new(),
        })
    })
}

const RECT_EPS: f64 = 1e-5;

#[derive(Clone)]
struct RetainedTile {
    id: super::local_contour_pass::LocalTileId,
    contours: Arc<Vec<ContourPath>>,
    rect: Option<GeoRect>,
    last_used: u64,
    clipped: Option<(Vec<GeoRect>, Arc<Vec<ContourPath>>)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct EarthTierSelection {
    source_zoom: f32,
    target_bucket: i32,
    load_radius: i32,
}

#[derive(Clone)]
struct ClippedGlobalTopoCache {
    topo_ptr: usize,
    g_lod: u8,
    window: GeoRect,
    covered: Vec<GeoRect>,
    contours: Arc<Vec<ContourPath>>,
}

/// Keeps loaded contour tiles across zoom-in and zoom-out until replaced by
/// higher- or lower-resolution tiles covering the same geographic area.
#[derive(Default)]
struct RetainedContourPyramid {
    tick: u64,
    tiles: HashMap<(u8, i32, i32, i32), RetainedTile>,
    last_earth_tier: Option<EarthTierSelection>,
    clipped_global_topo: Option<ClippedGlobalTopoCache>,
}

fn contour_pyramid() -> &'static Mutex<RetainedContourPyramid> {
    static PYRAMID: OnceLock<Mutex<RetainedContourPyramid>> = OnceLock::new();
    PYRAMID.get_or_init(|| Mutex::new(RetainedContourPyramid::default()))
}

pub(crate) fn clear_retained_contours() {
    if let Some(p) = contour_pyramid().lock().ok().as_mut() {
        p.tiles.clear();
        p.last_earth_tier = None;
        p.clipped_global_topo = None;
    }
    if let Ok(mut cache) = rtc_batch_cache().lock() {
        cache.entries.clear();
    }
}

fn rect_from_f32(b: [f32; 4]) -> GeoRect {
    GeoRect {
        min_lon: f64::from(b[0]),
        min_lat: f64::from(b[1]),
        max_lon: f64::from(b[2]),
        max_lat: f64::from(b[3]),
    }
}

fn rect_intersects(a: GeoRect, b: GeoRect) -> bool {
    let shift =
        (((b.min_lon + b.max_lon) * 0.5 - (a.min_lon + a.max_lon) * 0.5) / 360.0).round() * 360.0;
    let aw = a.min_lon + shift;
    let ae = a.max_lon + shift;
    ae > b.min_lon + RECT_EPS
        && aw < b.max_lon - RECT_EPS
        && a.max_lat > b.min_lat + RECT_EPS
        && a.min_lat < b.max_lat - RECT_EPS
}

fn subtract_rect(a: GeoRect, b: GeoRect) -> Vec<GeoRect> {
    let shift =
        (((a.min_lon + a.max_lon) * 0.5 - (b.min_lon + b.max_lon) * 0.5) / 360.0).round() * 360.0;
    let bw = b.min_lon + shift;
    let be = b.max_lon + shift;
    let left = a.min_lon.max(bw);
    let right = a.max_lon.min(be);
    let bottom = a.min_lat.max(b.min_lat);
    let top = a.max_lat.min(b.max_lat);
    if left >= right - RECT_EPS || bottom >= top - RECT_EPS {
        return vec![a];
    }
    [
        GeoRect { max_lon: left, ..a },
        GeoRect {
            min_lon: right,
            ..a
        },
        GeoRect {
            min_lon: left,
            max_lon: right,
            max_lat: bottom,
            ..a
        },
        GeoRect {
            min_lon: left,
            max_lon: right,
            min_lat: top,
            ..a
        },
    ]
    .into_iter()
    .filter(|r| r.max_lon - r.min_lon > RECT_EPS && r.max_lat - r.min_lat > RECT_EPS)
    .collect()
}

/// Merge adjacent/overlapping axis-aligned rectangles horizontally and vertically
/// so a contiguous grid of fine tiles collapses into a minimal set of rects before
/// subtracting them from coarser fallback tiles.
fn coalesce_rects(rects: &mut Vec<GeoRect>) {
    if rects.len() <= 1 {
        return;
    }
    let key = |v: f64| (v * 1e4).round() as i64;
    loop {
        let before = rects.len();
        rects.sort_by(|a, b| {
            key(a.min_lat)
                .cmp(&key(b.min_lat))
                .then_with(|| key(a.max_lat).cmp(&key(b.max_lat)))
                .then_with(|| a.min_lon.total_cmp(&b.min_lon))
        });
        let mut merged: Vec<GeoRect> = Vec::with_capacity(rects.len());
        for r in rects.drain(..) {
            if let Some(last) = merged.last_mut()
                && (last.min_lat - r.min_lat).abs() <= RECT_EPS
                && (last.max_lat - r.max_lat).abs() <= RECT_EPS
                && r.min_lon <= last.max_lon + RECT_EPS
            {
                last.max_lon = last.max_lon.max(r.max_lon);
            } else {
                merged.push(r);
            }
        }
        *rects = merged;

        rects.sort_by(|a, b| {
            key(a.min_lon)
                .cmp(&key(b.min_lon))
                .then_with(|| key(a.max_lon).cmp(&key(b.max_lon)))
                .then_with(|| a.min_lat.total_cmp(&b.min_lat))
        });
        let mut merged: Vec<GeoRect> = Vec::with_capacity(rects.len());
        for r in rects.drain(..) {
            if let Some(last) = merged.last_mut()
                && (last.min_lon - r.min_lon).abs() <= RECT_EPS
                && (last.max_lon - r.max_lon).abs() <= RECT_EPS
                && r.min_lat <= last.max_lat + RECT_EPS
            {
                last.max_lat = last.max_lat.max(r.max_lat);
            } else {
                merged.push(r);
            }
        }
        *rects = merged;

        if rects.len() == before {
            break;
        }
    }
}

fn clip_contours_to_rects(
    contours: &Arc<Vec<ContourPath>>,
    tile_rect: GeoRect,
    regions: &[GeoRect],
) -> Arc<Vec<ContourPath>> {
    if contours.is_empty()
        || (regions.len() == 1
            && (regions[0].min_lon - tile_rect.min_lon).abs() <= RECT_EPS
            && (regions[0].max_lon - tile_rect.max_lon).abs() <= RECT_EPS
            && (regions[0].min_lat - tile_rect.min_lat).abs() <= RECT_EPS
            && (regions[0].max_lat - tile_rect.max_lat).abs() <= RECT_EPS)
    {
        return Arc::clone(contours);
    }
    let mut clipped = Vec::new();
    for contour in contours.iter() {
        let mut min_lon = f64::INFINITY;
        let mut max_lon = f64::NEG_INFINITY;
        let mut min_lat = f64::INFINITY;
        let mut max_lat = f64::NEG_INFINITY;
        let points: Vec<(f64, f64)> = contour
            .points
            .iter()
            .filter(|p| p.lat.is_finite() && p.lon.is_finite())
            .map(|p| {
                let lon = f64::from(p.lon);
                let lat = f64::from(p.lat);
                min_lon = min_lon.min(lon);
                max_lon = max_lon.max(lon);
                min_lat = min_lat.min(lat);
                max_lat = max_lat.max(lat);
                (lon, lat)
            })
            .collect();
        if points.len() < 2 {
            continue;
        }
        for &region in regions {
            if max_lon < region.min_lon
                || min_lon > region.max_lon
                || max_lat < region.min_lat
                || min_lat > region.max_lat
            {
                continue;
            }
            for part in clip_line(&points, region) {
                let mut out: Vec<GeoPoint> = part
                    .into_iter()
                    .map(|(lon, lat)| GeoPoint {
                        lon: lon as f32,
                        lat: lat as f32,
                    })
                    .collect();
                out.dedup_by(|a, b| a.lon == b.lon && a.lat == b.lat);
                if out.len() >= 2 {
                    clipped.push(ContourPath {
                        elevation_m: contour.elevation_m,
                        points: out,
                    });
                }
            }
        }
    }
    Arc::new(clipped)
}

fn tile_core_rect(body: ActiveBody, id: super::local_contour_pass::LocalTileId) -> GeoRect {
    let idx = id.zoom_bucket.clamp(0, 10) as usize;
    let zoom = super::srtm_focus_cache::zoom::ZOOMS[idx];
    let spec = match body {
        ActiveBody::Earth => super::srtm_focus_cache::zoom::spec_for_zoom(zoom),
        ActiveBody::Moon => super::srtm_focus_cache::zoom::lunar_spec_for_zoom(zoom),
        ActiveBody::Mars => super::srtm_focus_cache::zoom::mars_spec_for_zoom(zoom),
    };
    let step = f64::from(spec.half_extent_deg * 0.45);
    GeoRect {
        min_lon: (f64::from(id.lon_bucket) - 0.5) * step,
        max_lon: (f64::from(id.lon_bucket) + 0.5) * step,
        min_lat: (f64::from(id.lat_bucket) - 0.5) * step,
        max_lat: (f64::from(id.lat_bucket) + 0.5) * step,
    }
}

fn contour_bounds(contours: &[ContourPath]) -> Option<GeoRect> {
    let mut w = f64::INFINITY;
    let mut s = f64::INFINITY;
    let mut e = f64::NEG_INFINITY;
    let mut n = f64::NEG_INFINITY;
    for c in contours {
        for p in &c.points {
            if p.lat.is_finite() && p.lon.is_finite() {
                w = w.min(f64::from(p.lon));
                e = e.max(f64::from(p.lon));
                s = s.min(f64::from(p.lat));
                n = n.max(f64::from(p.lat));
            }
        }
    }
    (w.is_finite() && s.is_finite() && e >= w && n >= s).then_some(GeoRect {
        min_lon: w,
        min_lat: s,
        max_lon: e,
        max_lat: n,
    })
}

/// Select the planetary vector contour LOD tier (`0 = planet`, `1 = hemisphere`,
/// `2 = sub-continent`, `3 = regional`) from ground pixel size.
fn global_vector_lod(meters_per_pixel: f64) -> u8 {
    if meters_per_pixel > 9_000.0 {
        0
    } else if meters_per_pixel > 4_500.0 {
        1
    } else if meters_per_pixel > 2_000.0 {
        2
    } else {
        3
    }
}

fn include_global_topo(elev_m: f32, lod: u8) -> bool {
    let e = elev_m.round() as i32;
    match lod {
        0 => e >= 1_000 && (e % 1_000).abs() <= 50,
        1 => e >= 600,
        2 => e >= 400,
        _ => true,
    }
}

fn include_global_bathy(elev_m: f32, lod: u8) -> bool {
    let d = (-elev_m).round() as i32;
    match lod {
        0 => (d - 2_000).abs() <= 50 || (d - 4_000).abs() <= 50,
        1 => d >= 950,
        2 => d >= 450,
        _ => true,
    }
}

/// Intermediate regional contour tier inserted between the coarsest global
/// overview and dense SRTM bucket 0 (200 m). Uses existing bucket-0 tiles on
/// disk, filtered to 400 m intervals with chord simplification and 2000 m major
/// index contours so continental/regional views stay crisp and uncluttered.
const REGIONAL_BUCKET: i32 = -1;

fn earth_bucket_step_deg(bucket: i32) -> f32 {
    let idx = bucket.clamp(0, 10) as usize;
    let zoom = super::srtm_focus_cache::zoom::ZOOMS[idx];
    super::srtm_focus_cache::half_extent_for_zoom(zoom) * 0.45
}

/// Estimate the ground half-extent (in degrees from target) that a single uniform
/// LOD tier must cover under the current oblique tilt, aspect ratio, and latitude,
/// clamped against extreme horizon rays.
fn oblique_half_extent_deg(
    half_deg: f32,
    tilt_rad: f32,
    aspect: f32,
    target_lat_deg: f32,
    target_lon_deg: f32,
    visible: Option<[f32; 4]>,
) -> f32 {
    let min_half = half_deg * 1.15;
    let max_half = half_deg * 3.6;
    if let Some([w, s, e, n]) = visible {
        let lat_span = (n - target_lat_deg).abs().max((target_lat_deg - s).abs());
        let lon_span = if e - w >= 180.0 {
            180.0
        } else {
            let wrap_dlon =
                |lon: f32| ((lon - target_lon_deg + 180.0).rem_euclid(360.0) - 180.0).abs();
            wrap_dlon(e).max(wrap_dlon(w))
        };
        return lat_span.max(lon_span).clamp(min_half, max_half);
    }
    let cos_lat = target_lat_deg.to_radians().cos().abs().max(0.35);
    let horiz_half = half_deg * aspect.max(1.0) / cos_lat;
    let tilt_boost = 1.0 + 0.55 * tilt_rad.sin().max(0.0);
    (horiz_half * tilt_boost).clamp(min_half, max_half)
}

/// Select `(source_zoom, target_bucket, load_radius)` for Earth vector contours
/// so the chosen tier actually covers `effective_half_deg` within a bounded ring
/// budget, with hysteresis against `previous` to stop bucket thrashing during
/// Follow Events dwell altitude waves.
fn select_earth_contour_tier(
    half_deg: f32,
    local_zoom: f32,
    effective_half_deg: f32,
    previous: Option<EarthTierSelection>,
) -> Option<EarthTierSelection> {
    let global_cutoff = if previous.is_some() { 10.4 } else { 10.0 };
    if half_deg > global_cutoff {
        return None;
    }

    let want_regional = match previous.map(|p| p.target_bucket) {
        Some(REGIONAL_BUCKET) => half_deg > 4.0,
        Some(_) => half_deg > 4.5,
        None => half_deg > 4.2,
    };
    if want_regional {
        let step0 = earth_bucket_step_deg(0);
        let load_radius = (effective_half_deg / step0).ceil().clamp(3.0, 6.0) as i32;
        return Some(EarthTierSelection {
            source_zoom: 0.5,
            target_bucket: REGIONAL_BUCKET,
            load_radius,
        });
    }

    let want_bucket0 = match previous.map(|p| p.target_bucket) {
        Some(0) => half_deg > 2.2,
        Some(b) if b > 0 => half_deg > 2.6,
        _ => half_deg > 2.4,
    };
    if want_bucket0 {
        let step0 = earth_bucket_step_deg(0);
        let load_radius = (effective_half_deg / step0).ceil().clamp(3.0, 6.0) as i32;
        return Some(EarthTierSelection {
            source_zoom: 0.5,
            target_bucket: 0,
            load_radius,
        });
    }

    let rz = local_terrain_scene::local_render_zoom(local_zoom).max(1.0);
    let nominal = super::srtm_focus_cache::zoom_bucket_for_zoom(rz).clamp(0, 10) as usize;
    let radius_for = |bucket: usize| -> i32 {
        (effective_half_deg / earth_bucket_step_deg(bucket as i32))
            .ceil()
            .clamp(2.0, 7.0) as i32
    };
    let desired = (0..=nominal).rev().find(|&i| radius_for(i) <= 4).unwrap_or(0);
    let chosen = if let Some(prev) = previous
        && prev.target_bucket >= 0
    {
        let prev_b = (prev.target_bucket as usize).min(10);
        if prev_b > desired && prev_b <= nominal + 1 && radius_for(prev_b) <= 5 {
            prev_b
        } else if prev_b < desired && desired <= prev_b + 1 && radius_for(desired) > 3 {
            prev_b
        } else {
            desired
        }
    } else {
        desired
    };
    let source_zoom = super::srtm_focus_cache::zoom::ZOOMS[chosen];
    let max_r = if chosen == 0 { 6 } else { 5 };
    let load_radius = radius_for(chosen).clamp(3, max_r);
    Some(EarthTierSelection {
        source_zoom,
        target_bucket: chosen as i32,
        load_radius,
    })
}

/// Choose `(source_zoom, target_bucket)` for Earth vector contours from ground
/// span: Global (`None`) -> Regional 400 m (`-1`) -> SRTM 200 m (`0`) ->
/// SRTM/3DEP 100 m..0.5 m (`1..=10`).
#[cfg(test)]
fn earth_contour_tier(half_deg: f32, local_zoom: f32) -> Option<(f32, i32)> {
    select_earth_contour_tier(half_deg, local_zoom, half_deg * 1.15, None)
        .map(|s| (s.source_zoom, s.target_bucket))
}

fn bucket_include_elev(bucket: i32, elev_m: f32) -> bool {
    if bucket == REGIONAL_BUCKET {
        let e = elev_m.round() as i32;
        e > 0 && e.rem_euclid(400) == 0
    } else {
        true
    }
}

fn bucket_major_step_m(bucket: i32) -> f32 {
    match bucket {
        ..=-1 => 2_000.0,
        0 => 1_000.0,
        1 => 500.0,
        2 => 250.0,
        3 => 100.0,
        4 => 50.0,
        5..=7 => 25.0,
        8 => 10.0,
        9 => 5.0,
        _ => 2.5,
    }
}

fn bucket_min_chord_deg(bucket: i32) -> f32 {
    match bucket {
        ..=-1 => 0.008,
        0 => 0.0025,
        _ => 0.0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContourSmooth {
    /// No smoothing — preserve exact measured geometry for high-resolution LODs.
    None,
    /// Endpoint-preserving Taubin smoothing (λ/μ shrink-free) for coarse native-grid
    /// SRTM tiers (buckets 1..=2) to soften raster staircases without multiplying vertices.
    Taubin(u8),
    /// Endpoint-preserving Chaikin corner-cutting subdivision for sparse / chord-decimated
    /// low-resolution tiers (global topo, regional 400 m, SRTM 200 m bucket 0).
    Chaikin(u8),
}

fn bucket_contour_smooth(bucket: i32) -> ContourSmooth {
    match bucket {
        ..=0 => ContourSmooth::Chaikin(2),
        1 => ContourSmooth::Taubin(3),
        2 => ContourSmooth::Taubin(2),
        _ => ContourSmooth::None,
    }
}

fn smooth_polyline(points: &[GeoPoint], mode: ContourSmooth) -> Vec<GeoPoint> {
    if points.len() < 3 || mode == ContourSmooth::None {
        return points.to_vec();
    }
    // Never interpolate across an antimeridian jump.
    if points
        .windows(2)
        .any(|w| (w[1].lon - w[0].lon).abs() > 180.0)
    {
        return points.to_vec();
    }
    let closed = points.len() >= 4
        && (points[0].lat - points[points.len() - 1].lat).abs() < 1e-5
        && (points[0].lon - points[points.len() - 1].lon).abs() < 1e-5;

    match mode {
        ContourSmooth::None => points.to_vec(),
        ContourSmooth::Taubin(passes) => {
            let mut cur: Vec<GeoPoint> = if closed {
                points[..points.len() - 1].to_vec()
            } else {
                points.to_vec()
            };
            let n = cur.len();
            if n < 3 {
                return points.to_vec();
            }
            let mut next = cur.clone();
            let taubin_step = |src: &[GeoPoint], dst: &mut [GeoPoint], factor: f32| {
                if closed {
                    for i in 0..n {
                        let prev = src[(i + n - 1) % n];
                        let curr = src[i];
                        let succ = src[(i + 1) % n];
                        let mid_lat = 0.5 * (prev.lat + succ.lat);
                        let mid_lon = 0.5 * (prev.lon + succ.lon);
                        dst[i] = GeoPoint {
                            lat: curr.lat + factor * (mid_lat - curr.lat),
                            lon: curr.lon + factor * (mid_lon - curr.lon),
                        };
                    }
                } else {
                    dst[0] = src[0];
                    dst[n - 1] = src[n - 1];
                    for i in 1..(n - 1) {
                        let prev = src[i - 1];
                        let curr = src[i];
                        let succ = src[i + 1];
                        let mid_lat = 0.5 * (prev.lat + succ.lat);
                        let mid_lon = 0.5 * (prev.lon + succ.lon);
                        dst[i] = GeoPoint {
                            lat: curr.lat + factor * (mid_lat - curr.lat),
                            lon: curr.lon + factor * (mid_lon - curr.lon),
                        };
                    }
                }
            };
            for _ in 0..passes {
                taubin_step(&cur, &mut next, 0.5);
                taubin_step(&next, &mut cur, -0.52);
            }
            if closed {
                cur.push(cur[0]);
            }
            cur
        }
        ContourSmooth::Chaikin(passes) => {
            let mut cur: Vec<GeoPoint> = if closed {
                points[..points.len() - 1].to_vec()
            } else {
                points.to_vec()
            };
            for _ in 0..passes {
                let n = cur.len();
                if n < 3 {
                    break;
                }
                let mut next = Vec::with_capacity(n * 2);
                if closed {
                    for i in 0..n {
                        let a = cur[i];
                        let b = cur[(i + 1) % n];
                        next.push(GeoPoint {
                            lat: 0.75 * a.lat + 0.25 * b.lat,
                            lon: 0.75 * a.lon + 0.25 * b.lon,
                        });
                        next.push(GeoPoint {
                            lat: 0.25 * a.lat + 0.75 * b.lat,
                            lon: 0.25 * a.lon + 0.75 * b.lon,
                        });
                    }
                } else {
                    // Pin open endpoints so contours stay crack-free at tile boundaries.
                    next.push(cur[0]);
                    for i in 0..(n - 1) {
                        let a = cur[i];
                        let b = cur[i + 1];
                        if i > 0 {
                            next.push(GeoPoint {
                                lat: 0.75 * a.lat + 0.25 * b.lat,
                                lon: 0.75 * a.lon + 0.25 * b.lon,
                            });
                        }
                        if i + 1 < n - 1 {
                            next.push(GeoPoint {
                                lat: 0.25 * a.lat + 0.75 * b.lat,
                                lon: 0.25 * a.lon + 0.75 * b.lon,
                            });
                        }
                    }
                    next.push(cur[n - 1]);
                }
                cur = next;
            }
            if closed && !cur.is_empty() {
                cur.push(cur[0]);
            }
            cur
        }
    }
}

fn contour_batch_key_version(
    layer_tag: u64,
    contours: &Arc<Vec<ContourPath>>,
    color_key: u64,
) -> (u64, u64) {
    let ptr = Arc::as_ptr(contours) as usize as u64;
    let key = layer_tag ^ ptr.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ color_key;
    let version = ptr ^ color_key;
    (key, version)
}

fn earth_tile_tag_and_pal(
    id: super::local_contour_pass::LocalTileId,
    pal_key: u64,
) -> (u64, u64) {
    let zb = id.zoom_bucket;
    let tag = 0x5274_0000_0000_u64
        ^ (((zb as u32) as u64) << 40)
        ^ (((id.lat_bucket as u32) as u64) << 20)
        ^ ((id.lon_bucket as u32) as u64);
    let bucket_pal_key = pal_key ^ (((zb as u32) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    (tag, bucket_pal_key)
}

fn is_major_contour(elev_m: f32, major_step_m: f32) -> bool {
    if major_step_m <= 0.0 {
        return false;
    }
    let ratio = elev_m / major_step_m;
    (ratio - ratio.round()).abs() < 0.02
}

#[allow(clippy::too_many_arguments)]
fn cached_contour_batch(
    layer_tag: u64,
    contours: &Arc<Vec<ContourPath>>,
    color_key: u64,
    radius_m: f64,
    use_elevation: bool,
    stroke_minor_px: f32,
    stroke_major_px: f32,
    alpha: f32,
    extra_radial_m: f32,
    depth_bias_ndc: f32,
    min_chord_deg: f32,
    smooth: ContourSmooth,
    include_fn: impl Fn(&ContourPath) -> bool,
    color_fn: impl Fn(&ContourPath) -> (egui::Color32, bool),
) -> Option<RtcLineBatch> {
    if contours.is_empty() {
        return None;
    }
    let ptr = Arc::as_ptr(contours) as usize;
    let cache_key = (layer_tag, ptr, color_key);
    {
        let mut cache = rtc_batch_cache().lock().ok()?;
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        if let Some((last_used, existing)) = cache.entries.get_mut(&cache_key) {
            *last_used = tick;
            let mut b = existing.clone();
            b.stroke_minor_px = stroke_minor_px;
            b.stroke_major_px = stroke_major_px;
            b.alpha = alpha;
            b.extra_radial_m = extra_radial_m;
            b.depth_bias_ndc = depth_bias_ndc;
            return Some(b);
        }
    }

    // Choose the first finite vertex as the tile/layer ECEF anchor.
    let origin = contours
        .iter()
        .filter(|c| include_fn(c))
        .flat_map(|c| c.points.iter())
        .find(|p| p.lat.is_finite() && p.lon.is_finite())
        .map(|p| geo_to_ecef(p.lat as f64, p.lon as f64, 0.0, radius_m))
        .unwrap_or(DVec3::X * radius_m);

    let min_chord_sq = min_chord_deg * min_chord_deg;
    let mut segs = Vec::new();
    let mut reduced: Vec<GeoPoint> = Vec::new();
    for contour in contours.iter() {
        if !include_fn(contour) {
            continue;
        }
        let (col, major) = color_fn(contour);
        let elev = if use_elevation { contour.elevation_m } else { 0.0 };
        if min_chord_sq <= 0.0 && smooth == ContourSmooth::None {
            for pair in contour.points.windows(2) {
                if !pair[0].lat.is_finite()
                    || !pair[0].lon.is_finite()
                    || !pair[1].lat.is_finite()
                    || !pair[1].lon.is_finite()
                {
                    continue;
                }
                segs.push(RtcSegmentInstance::from_geo(
                    pair[0], elev, pair[1], elev, origin, radius_m, col, major,
                ));
            }
        } else {
            // Split on any non-finite vertex, optionally decimate by min_chord_deg,
            // and apply low-LOD smoothing when configured.
            reduced.clear();
            let flush = |pts: &mut Vec<GeoPoint>, segs: &mut Vec<RtcSegmentInstance>| {
                if pts.len() >= 2 {
                    if smooth == ContourSmooth::None {
                        for pair in pts.windows(2) {
                            segs.push(RtcSegmentInstance::from_geo(
                                pair[0], elev, pair[1], elev, origin, radius_m, col, major,
                            ));
                        }
                    } else {
                        let smoothed = smooth_polyline(pts, smooth);
                        for pair in smoothed.windows(2) {
                            segs.push(RtcSegmentInstance::from_geo(
                                pair[0], elev, pair[1], elev, origin, radius_m, col, major,
                            ));
                        }
                    }
                }
                pts.clear();
            };
            let len = contour.points.len();
            for (idx, &pt) in contour.points.iter().enumerate() {
                if !pt.lat.is_finite() || !pt.lon.is_finite() {
                    flush(&mut reduced, &mut segs);
                    continue;
                }
                if min_chord_sq <= 0.0 {
                    reduced.push(pt);
                } else if let Some(&prev) = reduced.last() {
                    let dlat = pt.lat - prev.lat;
                    let dlon = pt.lon - prev.lon;
                    let is_last = idx + 1 == len;
                    if is_last || dlat * dlat + dlon * dlon >= min_chord_sq {
                        reduced.push(pt);
                    }
                } else {
                    reduced.push(pt);
                }
            }
            flush(&mut reduced, &mut segs);
        }
    }
    if segs.is_empty() {
        return None;
    }

    let (key, version) = contour_batch_key_version(layer_tag, contours, color_key);
    let batch = RtcLineBatch {
        key,
        version,
        origin_ecef: origin,
        segments: Arc::new(segs),
        stroke_minor_px,
        stroke_major_px,
        alpha,
        extra_radial_m,
        depth_bias_ndc,
        horizon_cull: true,
        palette_override: None,
    };

    if let Ok(mut cache) = rtc_batch_cache().lock() {
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        while cache.entries.len() >= 1024 {
            let oldest = cache
                .entries
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(k, _)| *k);
            if let Some(old_key) = oldest {
                cache.entries.remove(&old_key);
            } else {
                break;
            }
        }
        cache.entries.insert(cache_key, (tick, batch.clone()));
    }
    Some(batch)
}

#[derive(Default)]
struct PyramidSelection {
    /// Target-bucket tiles already resident on the GPU (0 upload cost).
    ready_target: Vec<RetainedTile>,
    /// Target-bucket tiles decoded on CPU and awaiting GPU vertex upload.
    pending_target: Vec<RetainedTile>,
    /// Disjoint clipped fallback tiles from other buckets filling uncovered areas.
    fallback: Vec<RetainedTile>,
    /// Coalesced ground rectangles already covered by ready target + fallback tiles.
    covered: Vec<GeoRect>,
}

fn quantized_global_window(vis: GeoRect) -> GeoRect {
    let q = 4.0_f64;
    GeoRect {
        min_lon: ((vis.min_lon - 2.0) / q).floor() * q,
        max_lon: ((vis.max_lon + 2.0) / q).ceil() * q,
        min_lat: (((vis.min_lat - 2.0) / q).floor() * q).max(-90.0),
        max_lat: (((vis.max_lat + 2.0) / q).ceil() * q).min(90.0),
    }
}

/// Return cached `global_topo` contours clipped strictly to the uncovered area
/// outside `covered` within a 4°-quantized window around `vis`.
fn clipped_global_topo_for_uncovered(
    topo: &Arc<Vec<ContourPath>>,
    g_lod: u8,
    vis: GeoRect,
    covered: &[GeoRect],
) -> Option<Arc<Vec<ContourPath>>> {
    let mut uncovered_vis = vec![vis];
    for &cov in covered {
        uncovered_vis = uncovered_vis
            .into_iter()
            .flat_map(|r| subtract_rect(r, cov))
            .collect();
        if uncovered_vis.is_empty() {
            return None;
        }
    }

    let window = quantized_global_window(vis);
    let topo_ptr = Arc::as_ptr(topo) as usize;
    if let Ok(pyr) = contour_pyramid().lock()
        && let Some(cached) = &pyr.clipped_global_topo
        && cached.topo_ptr == topo_ptr
        && cached.g_lod == g_lod
        && cached.window == window
        && cached.covered == covered
    {
        return (!cached.contours.is_empty()).then(|| Arc::clone(&cached.contours));
    }

    let mut regions = vec![window];
    for &cov in covered {
        regions = regions
            .into_iter()
            .flat_map(|r| subtract_rect(r, cov))
            .collect();
        if regions.is_empty() {
            return None;
        }
    }

    let mut clipped = Vec::new();
    for contour in topo.iter() {
        if !include_global_topo(contour.elevation_m, g_lod) {
            continue;
        }
        let mut min_lon = f64::INFINITY;
        let mut max_lon = f64::NEG_INFINITY;
        let mut min_lat = f64::INFINITY;
        let mut max_lat = f64::NEG_INFINITY;
        let points: Vec<(f64, f64)> = contour
            .points
            .iter()
            .filter(|p| p.lat.is_finite() && p.lon.is_finite())
            .map(|p| {
                let lon = f64::from(p.lon);
                let lat = f64::from(p.lat);
                min_lon = min_lon.min(lon);
                max_lon = max_lon.max(lon);
                min_lat = min_lat.min(lat);
                max_lat = max_lat.max(lat);
                (lon, lat)
            })
            .collect();
        if points.len() < 2 {
            continue;
        }
        // Quick reject against the entire quantized window (accounting for antimeridian wrap).
        let win_shift = (((window.min_lon + window.max_lon) * 0.5 - (min_lon + max_lon) * 0.5)
            / 360.0)
            .round()
            * 360.0;
        if max_lon + win_shift < window.min_lon
            || min_lon + win_shift > window.max_lon
            || max_lat < window.min_lat
            || min_lat > window.max_lat
        {
            continue;
        }
        let shifted_points: Vec<(f64, f64)> = if win_shift != 0.0 {
            points.iter().map(|&(x, y)| (x + win_shift, y)).collect()
        } else {
            points
        };
        let s_min_lon = min_lon + win_shift;
        let s_max_lon = max_lon + win_shift;
        for &region in &regions {
            if s_max_lon < region.min_lon
                || s_min_lon > region.max_lon
                || max_lat < region.min_lat
                || min_lat > region.max_lat
            {
                continue;
            }
            for part in clip_line(&shifted_points, region) {
                let mut out: Vec<GeoPoint> = part
                    .into_iter()
                    .map(|(lon, lat)| GeoPoint {
                        lon: lon as f32,
                        lat: lat as f32,
                    })
                    .collect();
                out.dedup_by(|a, b| a.lon == b.lon && a.lat == b.lat);
                if out.len() >= 2 {
                    clipped.push(ContourPath {
                        elevation_m: contour.elevation_m,
                        points: out,
                    });
                }
            }
        }
    }

    let result = Arc::new(clipped);
    if let Ok(mut pyr) = contour_pyramid().lock() {
        pyr.clipped_global_topo = Some(ClippedGlobalTopoCache {
            topo_ptr,
            g_lod,
            window,
            covered: covered.to_vec(),
            contours: Arc::clone(&result),
        });
    }
    (!result.is_empty()).then_some(result)
}

/// Record newly loaded tiles into the retained pyramid and return the composite
/// display set: target-bucket tiles plus any retained tiles from coarser/finer
/// buckets clipped to the uncovered visible area (so no two LOD tiers ever
/// double-draw over the same ground).
fn retain_and_select_tiles(
    body: ActiveBody,
    target_bucket: i32,
    visible: Option<[f32; 4]>,
    loaded: impl Iterator<
        Item = (
            super::local_contour_pass::LocalTileId,
            Arc<Vec<ContourPath>>,
            Option<[f32; 4]>,
        ),
    >,
) -> Vec<RetainedTile> {
    let sel = retain_and_select_tiles_with_readiness(
        body,
        target_bucket,
        visible.map(rect_from_f32),
        loaded.map(|(id, contours, bounds)| (id, contours, bounds.map(rect_from_f32))),
        |_| true,
    );
    sel.ready_target
        .into_iter()
        .chain(sel.fallback)
        .chain(sel.pending_target)
        .collect()
}

/// Record newly loaded tiles and split the display set into GPU-ready target
/// tiles, pending-upload target tiles, and disjoint clipped fallbacks.
/// A target tile only claims coverage (clipping/evicting coarser fallbacks
/// underneath it) once `is_ready_to_cover(tile)` returns `true`, preventing
/// black flashes while GPU vertex buffers upload across frames.
fn retain_and_select_tiles_with_readiness(
    body: ActiveBody,
    target_bucket: i32,
    visible: Option<GeoRect>,
    loaded: impl Iterator<
        Item = (
            super::local_contour_pass::LocalTileId,
            Arc<Vec<ContourPath>>,
            Option<GeoRect>,
        ),
    >,
    is_ready_to_cover: impl Fn(&RetainedTile) -> bool,
) -> PyramidSelection {
    let Ok(mut pyr) = contour_pyramid().lock() else {
        return PyramidSelection::default();
    };
    pyr.tick = pyr.tick.wrapping_add(1);
    let tick = pyr.tick;

    let body_key = body as u8;
    for (id, contours, explicit_rect) in loaded {
        let rect = explicit_rect.or_else(|| contour_bounds(&contours));
        if contours.is_empty() && rect.is_none() {
            continue;
        }
        let key = (body_key, id.zoom_bucket, id.lat_bucket, id.lon_bucket);
        if let Some(existing) = pyr.tiles.get_mut(&key)
            && Arc::ptr_eq(&existing.contours, &contours)
            && existing.rect == rect
        {
            existing.last_used = tick;
        } else {
            pyr.tiles.insert(
                key,
                RetainedTile {
                    id,
                    contours,
                    rect,
                    last_used: tick,
                    clipped: None,
                },
            );
        }
    }

    // 1. Collect tiles at target_bucket intersecting the viewport.
    //    Only GPU-ready (or decoded-empty) target tiles claim coverage so
    //    coarser fallbacks remain visible until the fine GPU buffer is resident.
    let mut ready_target: Vec<RetainedTile> = Vec::new();
    let mut pending_target: Vec<RetainedTile> = Vec::new();
    let mut covered: Vec<GeoRect> = Vec::new();
    for (&(b, zb, _, _), tile) in pyr.tiles.iter_mut() {
        if b != body_key || zb != target_bucket {
            continue;
        }
        if let (Some(vis), Some(tr)) = (visible, tile.rect)
            && !rect_intersects(tr, vis)
        {
            continue;
        }
        tile.last_used = tick;
        let ready = is_ready_to_cover(tile);
        if ready && let Some(tr) = tile.rect {
            covered.push(tr);
        }
        if !tile.contours.is_empty() {
            let out = RetainedTile {
                id: tile.id,
                contours: Arc::clone(&tile.contours),
                rect: tile.rect,
                last_used: tick,
                clipped: None,
            };
            if ready {
                ready_target.push(out);
            } else {
                pending_target.push(out);
            }
        }
    }
    coalesce_rects(&mut covered);

    // 2. Retain previously loaded tiles from OTHER zoom buckets in the
    //    uncovered portions of the viewport, ordered closest-LOD-first and
    //    clipped to disjoint regions. Keep visible fallback tiles warm in LRU
    //    even while covered so zooming out or panning never reveals black holes.
    let mut fallback_keys: Vec<(i32, std::cmp::Reverse<i32>, i32, i32, (u8, i32, i32, i32))> =
        Vec::new();
    for (&key @ (b, zb, lat, lon), tile) in pyr.tiles.iter_mut() {
        if b != body_key || zb == target_bucket {
            continue;
        }
        let Some(tr) = tile.rect else {
            continue;
        };
        if let Some(vis) = visible
            && !rect_intersects(tr, vis)
        {
            continue;
        }
        // Keep visible backdrop tiles warm in the pyramid LRU.
        tile.last_used = tick;
        let dist = (zb - target_bucket).abs();
        fallback_keys.push((dist, std::cmp::Reverse(zb), lat, lon, key));
    }
    fallback_keys.sort_unstable();

    let mut fallback: Vec<RetainedTile> = Vec::new();
    for (_, _, _, _, key) in fallback_keys {
        if fallback.len() >= 256 {
            break;
        }
        let Some(tile) = pyr.tiles.get_mut(&key) else {
            continue;
        };
        let Some(tr) = tile.rect else {
            continue;
        };
        if tile.contours.is_empty() {
            continue;
        }
        if tile.id.zoom_bucket == REGIONAL_BUCKET
            && !tile
                .contours
                .iter()
                .any(|c| bucket_include_elev(REGIONAL_BUCKET, c.elevation_m))
        {
            continue;
        }
        let mut regions = vec![tr];
        for &cov in &covered {
            regions = regions
                .into_iter()
                .flat_map(|r| subtract_rect(r, cov))
                .collect();
            if regions.is_empty() {
                break;
            }
        }
        if regions.is_empty() {
            continue;
        }
        if let Some(vis) = visible
            && !regions.iter().any(|&r| rect_intersects(r, vis))
        {
            continue;
        }

        let clipped = if regions.len() == 1 && regions[0] == tr {
            Arc::clone(&tile.contours)
        } else if let Some((cached_regions, cached_arc)) = &tile.clipped
            && *cached_regions == regions
        {
            Arc::clone(cached_arc)
        } else {
            let next = clip_contours_to_rects(&tile.contours, tr, &regions);
            tile.clipped = Some((regions, Arc::clone(&next)));
            next
        };
        if !clipped.is_empty() {
            covered.push(tr);
            coalesce_rects(&mut covered);
            fallback.push(RetainedTile {
                id: tile.id,
                contours: clipped,
                rect: tile.rect,
                last_used: tick,
                clipped: None,
            });
        }
    }

    // Generous LRU cap, protecting coarse backdrop tiers (zb <= 2) from being
    // evicted ahead of fine tiles so low-res coverage stays warm across hops.
    while pyr.tiles.len() > 1024 {
        let oldest = pyr
            .tiles
            .iter()
            .min_by_key(|(_, t)| (t.id.zoom_bucket <= 2, t.last_used))
            .map(|(k, _)| *k);
        if let Some(old_k) = oldest {
            pyr.tiles.remove(&old_k);
        } else {
            break;
        }
    }

    PyramidSelection {
        ready_target,
        pending_target,
        fallback,
        covered,
    }
}

pub fn paint(
    painter: &egui::Painter,
    rect: egui::Rect,
    model: &AppModel,
    time: f64,
) -> GlobeScene {
    let ppp = painter.ctx().pixels_per_point();
    let proj = MapProjection::from_view(&model.globe_view, model.active_body, rect, ppp);
    let half_deg = proj.visible_half_extent_deg();
    let atlas_earth =
        model.map_theme == theme::MapTheme::Atlas && model.active_body == ActiveBody::Earth;
    let selected_root = model.selected_root.as_deref();
    let stroke_px = model.contour_stroke_width_px(ppp);

    // 1. Canvas background fill
    painter.rect_filled(
        rect,
        if model.obs_view { 0.0 } else { 12.0 },
        theme::canvas_background(),
    );

    // 2. Clear shared Reversed-Z (color, depth) scene target + draw RTE planet backdrop
    painter.add(BeginSceneCallback { rect }.into_paint_callback());
    painter.add(
        UnifiedGlobeCallback::from_projection(
            &proj,
            theme::scene_backdrop(),
            theme::topo_color(),
            theme::wireframe_color(),
            theme::grid_color(),
            theme::hot_color(),
        )
        .into_paint_callback(),
    );

    // 3. Earth Atlas 3D displaced relief pyramid (Overview -> 5° GEBCO -> SRTM -> Fine DEM)
    if atlas_earth {
        super::atlas_relief::draw_unified(painter, &proj, model);
    }

    // 4. Collect all GPU RTC vector batches (contours, coastlines, bathymetry, roads)
    let mut line_batches: Vec<RtcLineBatch> = Vec::new();
    let radius_m = proj.radius_m;
    let mpp = proj.meters_per_pixel();
    let g_lod = global_vector_lod(mpp);
    let vis_f32_early = proj
        .visible_bounds()
        .map(|b| [b[0] as f32, b[1] as f32, b[2] as f32, b[3] as f32]);

    if model.active_body == ActiveBody::Earth {
        // Non-Atlas global coastlines & bathymetry isobaths (4 planetary LODs)
        if model.show_bathymetry && !atlas_earth {
            if let Some(bathy) = contour_asset::load_global_bathymetry(
                selected_root,
                model.globe_view.zoom,
                painter.ctx().clone(),
            ) && let Some(batch) = cached_contour_batch(
                0xBA74_0001,
                &bathy,
                1u64 ^ ((g_lod as u64) << 56),
                radius_m,
                false,
                stroke_px * 0.85,
                stroke_px,
                0.92,
                0.0,
                0.0001,
                0.0,
                ContourSmooth::None,
                |c| include_global_bathy(c.elevation_m, g_lod),
                |c| {
                    let depth_norm = (-c.elevation_m / 11_000.0_f32).clamp(0.0, 1.0);
                    let major = ((-c.elevation_m.round() as i32) % 1_000) < 50;
                    let base_a = if major { 0.38_f32 } else { 0.16_f32 };
                    let a = (base_a * (0.5 + depth_norm * 0.5) * 255.0) as u8;
                    let r = (25.0 * (1.0 - depth_norm * 0.8)) as u8;
                    let g = (70.0 * (1.0 - depth_norm * 0.6)) as u8;
                    let b = (175 + (40.0 * depth_norm) as u8).min(255);
                    (egui::Color32::from_rgba_premultiplied(r, g, b, a), major)
                },
            ) {
                line_batches.push(batch);
            }
        }

        if model.show_coastlines && !atlas_earth {
            if let Some(coasts) = contour_asset::load_global_coastlines(
                selected_root,
                model.globe_view.zoom,
                painter.ctx().clone(),
            ) && let Some(batch) = cached_contour_batch(
                0xC0A5_0002,
                &coasts,
                2,
                radius_m,
                false,
                stroke_px,
                stroke_px,
                0.94,
                0.0,
                0.00015,
                0.0,
                ContourSmooth::None,
                |_| true,
                |_| (egui::Color32::from_rgba_premultiplied(210, 220, 255, 110), true),
            ) {
                line_batches.push(batch);
            }
        }

        if model.show_contours && !atlas_earth {
            let major_col = theme::hot_color();
            let minor_col = theme::topo_color();
            let pal_key = (u32::from_le_bytes(major_col.to_array()) as u64)
                | ((u32::from_le_bytes(minor_col.to_array()) as u64) << 32);

            // Multi-tier Earth contour pyramid:
            //   Global (> 10°) -> Regional 400 m (-1, 4.2°..10°) -> SRTM 200 m (0, 2.4°..4.2°)
            //   -> SRTM/3DEP 100 m..0.5 m (1..=10, <= 2.4°).
            // Tier & ring radius follow the actual tilted viewport extent with
            // hysteresis, and retained fallback tiles are clipped to disjoint
            // uncovered regions so no two LODs ever double-draw.
            let follow_flight = model.event_follow.landing(time);
            let landing_tier = follow_flight.and_then(|l| {
                let landing_half_deg = ((l.range_m * 19.0_f64.to_radians().tan()) / radius_m)
                    .min(std::f64::consts::FRAC_PI_2)
                    .to_degrees() as f32;
                let landing_eff_half = oblique_half_extent_deg(
                    landing_half_deg,
                    l.tilt_rad,
                    proj.aspect as f32,
                    l.center.lat,
                    l.center.lon,
                    None,
                );
                select_earth_contour_tier(landing_half_deg, l.local_zoom, landing_eff_half, None)
            });
            let follow_landing = follow_flight.zip(landing_tier).map(|(l, tier)| {
                let step = earth_bucket_step_deg(tier.target_bucket);
                contour_asset::LandingRegion {
                    tile: super::srtm_focus_cache::TileKey {
                        zoom_bucket: tier.target_bucket.max(0),
                        lat_bucket: (l.center.lat / step).round() as i32,
                        lon_bucket: (l.center.lon / step).round() as i32,
                    },
                    radius: tier.load_radius,
                }
            });

            let prev_tier = contour_pyramid()
                .lock()
                .ok()
                .and_then(|p| p.last_earth_tier);
            let vis_rect = vis_f32_early.map(rect_from_f32);
            let tile_ready_to_cover = |tile: &RetainedTile| -> bool {
                let zb = tile.id.zoom_bucket;
                if tile.contours.is_empty() {
                    // Empty decoded target tiles (ocean / flat basin) cover coarser
                    // buckets cleanly; regional (-1) tiles must have 400 m lines.
                    return zb >= 0;
                }
                if zb == REGIONAL_BUCKET
                    && !tile
                        .contours
                        .iter()
                        .any(|c| bucket_include_elev(REGIONAL_BUCKET, c.elevation_m))
                {
                    return false;
                }
                let (tag, bucket_pal_key) = earth_tile_tag_and_pal(tile.id, pal_key);
                let (key, version) =
                    contour_batch_key_version(tag, &tile.contours, bucket_pal_key);
                super::unified_line_pass::is_batch_uploaded(key, version)
            };
            let mut srtm_selection = PyramidSelection::default();

            let selected_tier = if let Some(l) = follow_flight
                && l.departing
            {
                // Climbing away from the previous stop on a long hop: keep
                // rendering already-retained tiles while immediately pre-warming
                // the upcoming destination instead of churning intermediate tiers.
                // Clipped global topo fills the expanding periphery automatically.
                if let (Some(landing), Some(l_tier)) = (follow_landing, landing_tier) {
                    let _ = contour_asset::load_srtm_lod_region(
                        selected_root,
                        Some(landing),
                        l.center,
                        l_tier.source_zoom,
                        l.local_zoom,
                        l_tier.load_radius,
                        painter.ctx().clone(),
                    );
                }
                if half_deg <= 10.4 {
                    let display_bucket = prev_tier.map_or(0, |t| t.target_bucket);
                    srtm_selection = retain_and_select_tiles_with_readiness(
                        ActiveBody::Earth,
                        display_bucket,
                        vis_rect,
                        std::iter::empty(),
                        tile_ready_to_cover,
                    );
                    prev_tier.or(Some(EarthTierSelection {
                        source_zoom: 0.5,
                        target_bucket: REGIONAL_BUCKET,
                        load_radius: 4,
                    }))
                } else {
                    None
                }
            } else {
                let eff_half = oblique_half_extent_deg(
                    half_deg,
                    proj.tilt,
                    proj.aspect as f32,
                    proj.target_geo.lat as f32,
                    proj.target_geo.lon as f32,
                    vis_f32_early,
                );
                // During the final local approach of a Follow Events flight,
                // lock directly to the arrival tier once the viewport is close
                // to the landing footprint; above that, stay on regional / bucket-0
                // so the wide descent stays fully covered without intermediate churn.
                let (tier, view_zoom) = if let (Some(l), Some(l_tier)) =
                    (follow_flight, landing_tier)
                {
                    let landing_coverage =
                        l_tier.load_radius as f32 * earth_bucket_step_deg(l_tier.target_bucket);
                    if eff_half <= landing_coverage * 1.4 {
                        (Some(l_tier), l.local_zoom)
                    } else if half_deg > 10.0 {
                        (None, model.globe_view.local_zoom)
                    } else if half_deg > 4.2 {
                        let r = (eff_half / earth_bucket_step_deg(0))
                            .ceil()
                            .clamp(3.0, 6.0) as i32;
                        (
                            Some(EarthTierSelection {
                                source_zoom: 0.5,
                                target_bucket: REGIONAL_BUCKET,
                                load_radius: r,
                            }),
                            model.globe_view.local_zoom,
                        )
                    } else {
                        let r = (eff_half / earth_bucket_step_deg(0))
                            .ceil()
                            .clamp(3.0, 6.0) as i32;
                        (
                            Some(EarthTierSelection {
                                source_zoom: 0.5,
                                target_bucket: 0,
                                load_radius: r,
                            }),
                            model.globe_view.local_zoom,
                        )
                    }
                } else {
                    (
                        select_earth_contour_tier(
                            half_deg,
                            model.globe_view.local_zoom,
                            eff_half,
                            prev_tier,
                        ),
                        model.globe_view.local_zoom,
                    )
                };
                if let Ok(mut p) = contour_pyramid().lock() {
                    p.last_earth_tier = tier;
                }
                if let Some(tier) = tier {
                    let center = proj.target_geo.to_f32();
                    let load = contour_asset::load_srtm_lod_region(
                        selected_root,
                        follow_landing,
                        center,
                        tier.source_zoom,
                        view_zoom,
                        tier.load_radius,
                        painter.ctx().clone(),
                    );
                    let effective_target_bucket = if tier.target_bucket == REGIONAL_BUCKET {
                        REGIONAL_BUCKET
                    } else if load.detail.as_ref().is_some_and(|d| !d.tiles.is_empty()) {
                        tier.target_bucket
                    } else {
                        super::srtm_focus_cache::zoom_bucket_for_zoom(load.source_zoom)
                    };
                    let base_iter = load
                        .tiles
                        .iter()
                        .filter(|t| {
                            !t.contours.is_empty()
                                || load
                                    .ready_buckets
                                    .contains(&(t.id.lat_bucket, t.id.lon_bucket))
                        })
                        .map(|t| {
                            let mut id = t.id;
                            if tier.target_bucket == REGIONAL_BUCKET && id.zoom_bucket == 0 {
                                id.zoom_bucket = REGIONAL_BUCKET;
                            }
                            (
                                id,
                                Arc::clone(&t.contours),
                                Some(tile_core_rect(ActiveBody::Earth, id)),
                            )
                        });
                    let detail_iter = load
                        .detail
                        .iter()
                        .flat_map(|d| d.tiles.iter())
                        .filter(|t| !t.contours.is_empty())
                        .map(|t| {
                            (
                                t.id,
                                Arc::clone(&t.contours),
                                Some(tile_core_rect(ActiveBody::Earth, t.id)),
                            )
                        });
                    srtm_selection = retain_and_select_tiles_with_readiness(
                        ActiveBody::Earth,
                        effective_target_bucket,
                        vis_rect,
                        base_iter.chain(detail_iter),
                        tile_ready_to_cover,
                    );
                } else if let (Some(landing), Some((l, l_tier))) =
                    (follow_landing, follow_flight.zip(landing_tier))
                {
                    // Even while cruising at planetary altitude between distant events,
                    // keep the destination SRTM region warming at its exact arrival tier.
                    let _ = contour_asset::load_srtm_lod_region(
                        selected_root,
                        Some(landing),
                        l.center,
                        l_tier.source_zoom,
                        l.local_zoom,
                        l_tier.load_radius,
                        painter.ctx().clone(),
                    );
                }
                tier
            };

            // Draw full global topo at planetary scale or before any SRTM tile is
            // GPU-resident; when SRTM tiles only partially cover the viewport (cold
            // dives, Follow Events departure climb), fill strictly the uncovered
            // regions with cached clipped global topo so areas never go black.
            let has_resident_srtm =
                !srtm_selection.ready_target.is_empty() || !srtm_selection.fallback.is_empty();
            let full_global_topo = selected_tier.is_none() || !has_resident_srtm;
            if let Some(topo) = contour_asset::load_global_topo(
                selected_root,
                model.globe_view.zoom,
                painter.ctx().clone(),
            ) {
                let major_step = if g_lod <= 1 { 2_000 } else if g_lod == 2 { 1_000 } else { 500 };
                let lod_pal_key = pal_key ^ ((g_lod as u64).wrapping_mul(0x517c_c1b7_2722_0a95));
                if full_global_topo {
                    if let Some(batch) = cached_contour_batch(
                        0x7090_0003,
                        &topo,
                        lod_pal_key,
                        radius_m,
                        false,
                        stroke_px * 0.85,
                        stroke_px * 1.15,
                        0.92,
                        0.0,
                        0.00012,
                        0.0,
                        ContourSmooth::Chaikin(2),
                        |c| include_global_topo(c.elevation_m, g_lod),
                        |c| {
                            let major = (c.elevation_m.round() as i32).rem_euclid(major_step) == 0;
                            (if major { major_col } else { minor_col }, major)
                        },
                    ) {
                        line_batches.push(batch);
                    }
                } else if let Some(vis) = vis_rect
                    && let Some(gap_topo) = clipped_global_topo_for_uncovered(
                        &topo,
                        g_lod,
                        vis,
                        &srtm_selection.covered,
                    )
                    && let Some(batch) = cached_contour_batch(
                        0x7090_0004,
                        &gap_topo,
                        lod_pal_key,
                        radius_m,
                        false,
                        stroke_px * 0.85,
                        stroke_px * 1.15,
                        0.84,
                        0.0,
                        0.00012,
                        0.0,
                        ContourSmooth::Chaikin(2),
                        |_| true,
                        |c| {
                            let major = (c.elevation_m.round() as i32).rem_euclid(major_step) == 0;
                            (if major { major_col } else { minor_col }, major)
                        },
                    )
                {
                    line_batches.push(batch);
                }
            }

            // Submit GPU-resident target tiles first (0 upload bytes), then small
            // fallback tiles (prioritized in the upload budget so clipped coarse
            // backdrops never blink black), then pending fine target tiles.
            let ordered_srtm = srtm_selection
                .ready_target
                .iter()
                .chain(srtm_selection.fallback.iter())
                .chain(srtm_selection.pending_target.iter());
            for tile in ordered_srtm {
                let zb = tile.id.zoom_bucket;
                let (tag, bucket_pal_key) = earth_tile_tag_and_pal(tile.id, pal_key);
                let major_step = bucket_major_step_m(zb);
                let min_chord = bucket_min_chord_deg(zb);
                let smooth = bucket_contour_smooth(zb);
                let tile_alpha = if zb == REGIONAL_BUCKET { 0.78 } else { 0.92 };
                if let Some(batch) = cached_contour_batch(
                    tag,
                    &tile.contours,
                    bucket_pal_key,
                    radius_m,
                    zb >= 0,
                    stroke_px * 0.75,
                    stroke_px * 1.25,
                    tile_alpha,
                    0.0,
                    0.0002,
                    min_chord,
                    smooth,
                    |c| bucket_include_elev(zb, c.elevation_m),
                    |c| {
                        let major = is_major_contour(c.elevation_m, major_step);
                        (if major { major_col } else { minor_col }, major)
                    },
                ) {
                    line_batches.push(batch);
                }
            }
        }

        // OSM Roads (GPU RTC lines when zoomed in below 5°)
        super::road_layer::collect_unified_batches(
            painter.ctx(),
            &proj,
            selected_root,
            model.show_major_roads,
            model.show_minor_roads,
            &mut line_batches,
        );
    } else if model.show_contours {
        // Moon / Mars contours (continuous zoom from global into SLDEM / CTX)
        let major_col = theme::hot_color();
        let minor_col = theme::topo_color();
        let pal_key = (u32::from_le_bytes(major_col.to_array()) as u64)
            | ((u32::from_le_bytes(minor_col.to_array()) as u64) << 32);
        let center = proj.target_geo.to_f32();
        let render_zoom = local_terrain_scene::local_render_zoom(model.globe_view.local_zoom);
        let target_bucket =
            super::srtm_focus_cache::zoom::lunar_spec_for_zoom(render_zoom).zoom_bucket;
        let load = match model.active_body {
            ActiveBody::Moon => contour_asset::load_lunar_region_for_view(
                selected_root,
                center,
                center,
                render_zoom,
                3,
                3,
                painter.ctx().clone(),
            ),
            ActiveBody::Mars => contour_asset::load_mars_region_for_view(
                selected_root,
                center,
                center,
                render_zoom,
                3,
                3,
                painter.ctx().clone(),
            ),
            ActiveBody::Earth => unreachable!(),
        };
        let retained = retain_and_select_tiles(
            model.active_body,
            target_bucket,
            vis_f32_early,
            load.tiles.iter().map(|t| {
                (
                    t.id,
                    Arc::clone(&t.contours),
                    t.bounds.map(|b| [b.min[0], b.min[1], b.max[0], b.max[1]]),
                )
            }),
        );
        for tile in &retained {
            let tag = 0x91A4_0000_0000_u64
                ^ ((tile.id.zoom_bucket as u64) << 40)
                ^ (((tile.id.lat_bucket as u32) as u64) << 20)
                ^ ((tile.id.lon_bucket as u32) as u64);
            let smooth = if tile.id.zoom_bucket <= 1 {
                ContourSmooth::Chaikin(1)
            } else {
                ContourSmooth::None
            };
            if let Some(batch) = cached_contour_batch(
                tag,
                &tile.contours,
                pal_key,
                radius_m,
                half_deg <= 12.0,
                stroke_px * 0.85,
                stroke_px * 1.25,
                0.92,
                0.0,
                0.0002,
                0.0,
                smooth,
                |_| true,
                |c| {
                    let major = (c.elevation_m.round() as i32).rem_euclid(1_000) == 0;
                    (if major { major_col } else { minor_col }, major)
                },
            ) {
                line_batches.push(batch);
            }
        }
    }

    if !line_batches.is_empty() {
        painter.add(
            UnifiedLineCallback {
                ctx: painter.ctx().clone(),
                proj,
                batches: line_batches,
            }
            .into_paint_callback(),
        );
    }

    // 5. Fused Highest-Density LiDAR Point Cloud Layer (M4 hook — draws into shared Depth32Float!)
    super::point_cloud_layer::draw_unified(painter, &proj, model);

    // 6. Composite the depth-tested 3D scene (terrain + RTC vectors + LiDAR points) onto egui
    painter.add(CompositeSceneCallback { rect }.into_paint_callback());

    // 7. Georeferenced Raster Overlays via unified curved-Earth mesh
    if model.active_body == ActiveBody::Earth {
        if model.show_bathymetry
            && !atlas_earth
            && let Some(tex_id) = gebco_depth_fill::ensure_texture(painter.ctx(), selected_root)
        {
            let mesh = super::raster_mesh::unified(&proj, tex_id, [-180.0, -90.0, 180.0, 90.0]);
            if !mesh.vertices.is_empty() {
                painter.add(egui::Shape::mesh(Arc::new(mesh)));
            }
        }
        if model.show_swot_gravity {
            super::swot_layer::draw_unified(painter, &proj, selected_root);
        }
        if model.gravity.enabled {
            super::gravity_layer::draw_unified(painter, &proj, selected_root, &model.gravity.map().id);
        }
        if model.sar.enabled {
            super::sar_layer::draw_unified(
                painter,
                &proj,
                selected_root,
                model.sar.kind,
                model.sar.opacity,
            );
        }
        if model.insar.enabled {
            super::insar_layer::draw_unified(
                painter,
                &proj,
                selected_root,
                model.insar.scale,
                model.insar.opacity,
            );
        }
        if model.vdi.enabled {
            super::vdi_layer::draw_unified(painter, &proj, selected_root, &model.vdi);
        }
        let vis_f32 = proj
            .visible_bounds()
            .map(|b| [b[0] as f32, b[1] as f32, b[2] as f32, b[3] as f32]);
        model.global_weather.draw(
            painter.ctx(),
            rect.width().max(rect.height()) * ppp,
            || vis_f32,
            |image| image.draw_unified(painter, &proj),
        );
        if model.lidar.enabled {
            let lidar_view = if half_deg <= 4.0 {
                crate::lidar_tiles::View::Fused
            } else {
                crate::lidar_tiles::View::Coverage
            };
            model.lidar.tiles.draw(vis_f32, lidar_view, |image| {
                image.draw_unified(painter, &proj)
            });
        }
        for image in &model.satellite_layers {
            image.draw_unified(painter, &proj);
        }
    }

    // 8. Admin boundaries & close-scale OSM layers (projected cleanly via MapProjection!)
    let center_f32 = proj.target_geo.to_f32();
    let local_layout = local_terrain_scene::layout(rect);
    let render_zoom = local_terrain_scene::local_render_zoom(model.globe_view.local_zoom);

    local_terrain_scene::projection::with_unified_projection(proj, || {
        super::admin_render::draw(painter, &local_layout, model, center_f32);

        if model.active_body == ActiveBody::Earth && half_deg <= 5.0 {
            if model.viewshed.enabled {
                super::viewshed::draw_local(
                    painter,
                    selected_root,
                    &model.viewshed,
                    center_f32,
                    |geo, elev| {
                        proj.project_geo(geo.lat as f64, geo.lon as f64, elev as f64)
                            .filter(|p| p.front_facing)
                            .map(|p| p.pos)
                    },
                );
            }
            super::water_layer::draw_water(
                painter,
                &local_layout,
                &model.globe_view,
                selected_root,
                center_f32,
                render_zoom,
                model.show_water,
            );
            super::waterway_layer::draw_waterways(
                painter,
                &local_layout,
                &model.globe_view,
                selected_root,
                center_f32,
                render_zoom,
                model.show_water,
            );
            super::tree_layer::draw_trees(
                painter,
                &local_layout,
                &model.globe_view,
                selected_root,
                center_f32,
                render_zoom,
                model.show_trees && !atlas_earth,
            );
            super::building_layer::draw_buildings(
                painter,
                &local_layout,
                &model.globe_view,
                selected_root,
                center_f32,
                render_zoom,
                model.show_buildings,
            );
            super::power_layer::draw_power(
                painter,
                &local_layout,
                &model.globe_view,
                selected_root,
                center_f32,
                render_zoom,
                model.show_power,
            );
            super::infra_layer::draw_rail(
                painter,
                &local_layout,
                &model.globe_view,
                selected_root,
                center_f32,
                render_zoom,
                model.show_rail,
            );
            super::infra_layer::draw_pipelines(
                painter,
                &local_layout,
                &model.globe_view,
                selected_root,
                center_f32,
                render_zoom,
                model.show_pipeline && model.pipeline_osm,
                model.pipeline_capacity,
            );
            super::infra_layer::draw_aeroways(
                painter,
                &local_layout,
                &model.globe_view,
                selected_root,
                center_f32,
                render_zoom,
                model.show_aeroway,
            );
            super::infra_layer::draw_military(
                painter,
                &local_layout,
                &model.globe_view,
                selected_root,
                center_f32,
                render_zoom,
                model.show_military,
            );
            super::infra_layer::draw_comm(
                painter,
                &local_layout,
                &model.globe_view,
                selected_root,
                center_f32,
                render_zoom,
                model.show_comm,
            );
            super::infra_layer::draw_industrial(
                painter,
                &local_layout,
                &model.globe_view,
                selected_root,
                center_f32,
                render_zoom,
                model.show_industrial,
            );
            super::infra_layer::draw_port(
                painter,
                &local_layout,
                &model.globe_view,
                selected_root,
                center_f32,
                render_zoom,
                model.show_port,
            );
            super::infra_layer::draw_government(
                painter,
                &local_layout,
                &model.globe_view,
                selected_root,
                center_f32,
                render_zoom,
                model.show_government,
            );
            super::infra_layer::draw_surveillance(
                painter,
                &local_layout,
                &model.globe_view,
                selected_root,
                center_f32,
                render_zoom,
                model.show_surveillance,
            );
        }
    });

    // 9. Pipelines, Platforms, Submarine Cables, GhostMaps & GeoJSON overlays
    if model.active_body == ActiveBody::Earth
        && (model.show_pipeline || model.show_platforms)
        && let Some(root) = selected_root
    {
        let vis_bounds = proj
            .visible_bounds()
            .map(|b| [b[1] as f32, b[3] as f32, b[0] as f32, b[2] as f32]);
        let key = [
            proj.target_geo.lat as f32,
            proj.target_geo.lon as f32,
            proj.range_m as f32,
            proj.heading,
            proj.tilt,
            proj.projection.is_ortho() as u8 as f32,
            rect.width(),
            rect.height(),
        ]
        .map(f32::to_bits)
        .to_vec();
        if model.show_pipeline {
            super::pipeline_layer::draw(
                painter,
                root,
                vis_bounds,
                key.clone(),
                model.pipeline_filters,
                model.pipeline_capacity,
                move |point| {
                    proj.project_surface(point)
                        .filter(|p| p.front_facing)
                        .map(|p| p.pos)
                },
            );
        }
        if model.show_platforms {
            super::platform_layer::draw(
                painter,
                root,
                half_deg <= 5.0,
                key,
                model.platform_filters,
                |point| {
                    proj.project_surface(point)
                        .filter(|p| p.front_facing)
                        .map(|p| p.pos)
                },
            );
        }
    }

    let mut landing_point_markers = Vec::new();
    if model.show_submarine_cables
        && model.active_body == ActiveBody::Earth
        && !model.submarine_cable_layers.is_empty()
    {
        draw_geojson_unified(
            painter,
            &proj,
            &model.submarine_cable_layers,
            crate::submarine_cables::catalog(),
        );
        if crate::submarine_cables::landing_points_visible(model)
            && let Some(catalog) = crate::submarine_cables::catalog()
        {
            landing_point_markers = catalog
                .landings
                .iter()
                .enumerate()
                .filter_map(|(index, landing)| {
                    proj.project_surface(landing.location)
                        .filter(|p| p.front_facing)
                        .map(|p| (index, p.pos))
                })
                .collect();
            super::map_detail_panels::ring_selected_landing(painter, &landing_point_markers, model);
        }
    }
    if model.active_body == ActiveBody::Earth {
        for layers in model.ghostmaps.layers() {
            draw_geojson_unified(painter, &proj, layers, None);
        }
    }
    if !model.geojson_layers.is_empty() {
        draw_geojson_unified(painter, &proj, &model.geojson_layers, None);
    }

    // 10. Graticule, Stellar & Seismic / Live Station overlays
    if model.show_graticule {
        super::graticule::draw_unified(painter, &proj);
    }
    globe_scene::with_unified_projection(proj, || {
        if model.show_stellar_correspondence && half_deg > 10.0 {
            globe_scene::draw_stellar_unified(painter, rect, model);
        }
        globe_scene::draw_seismic_and_stations_unified(painter, rect, model);
    });

    // 11. Live Event Spires, Replay Flares, Webcams, Ships, Flights, Transit, Buildout, Fires, ALPRs
    // Scale radial spire height smoothly with viewport ground span so beams read cleanly at every scale!
    let spire_scale_m = (proj.half_h_m * 0.14).clamp(15.0, 950_000.0) * (model.marker_scale() as f64);
    let selected_event_id = model.selected_event_id.as_deref();
    let selected_camera_id = model.selected_camera_id.as_deref();

    if model.active_body == ActiveBody::Earth
        && let Some(state) = model.active_replay()
    {
        let wall_elapsed = state.wall_elapsed();
        for flare in &state.active_flares {
            let Some(base) = proj.project_surface(flare.event.location).filter(|p| p.front_facing) else {
                continue;
            };
            let tip = proj
                .project_elevated_radial(
                    flare.event.location.lat as f64,
                    flare.event.location.lon as f64,
                    0.0,
                    spire_scale_m,
                )
                .map(|p| p.pos)
                .unwrap_or(base.pos);
            globe_scene::draw_replay_flare_pub(
                painter,
                ProjectedPoint {
                    pos: base.pos,
                    depth: base.depth_ndc,
                    front_facing: true,
                },
                tip,
                flare,
                wall_elapsed,
                model.marker_scale(),
            );
        }
    }

    let beam_elev = if model.show_beam {
        let srtm_elev = if model.active_body == ActiveBody::Earth {
            super::srtm_stream::peek_elevation_m(selected_root, center_f32).or_else(|| {
                super::srtm_stream::request_elevation_preload(selected_root, center_f32);
                None
            })
        } else {
            None
        };
        srtm_elev
            .or_else(|| {
                contour_elevation_near_target(
                    model.active_body,
                    center_f32,
                    (half_deg * 0.08).clamp(0.004, 0.25),
                )
            })
            .or(Some(0.0))
    } else {
        None
    };

    let event_markers: Vec<MapMarker> = if !model.show_event_markers
        || model.replay_mode
        || model.follow_recaps.active.is_some()
        || model.active_body != ActiveBody::Earth
    {
        Vec::new()
    } else {
        model
            .map_events()
            .filter_map(|event| {
                let is_selected = selected_event_id == Some(event.id.as_str());
                // Align event marker base with 3D terrain elevation (matching the BEAM
                // strike when centered on an event so oblique views never show a vertical offset).
                let base_elev = super::srtm_stream::peek_elevation_m(selected_root, event.location)
                    .or_else(|| {
                        (is_selected
                            && (event.location.lat - center_f32.lat).abs() < 0.005
                            && (event.location.lon - center_f32.lon).abs() < 0.005)
                            .then_some(beam_elev.unwrap_or(0.0))
                    })
                    .unwrap_or(0.0) as f64;
                let base = proj
                    .project_geo(event.location.lat as f64, event.location.lon as f64, base_elev)
                    .filter(|p| p.front_facing)?;
                let tip = proj
                    .project_elevated_radial(
                        event.location.lat as f64,
                        event.location.lon as f64,
                        base_elev,
                        spire_scale_m,
                    )
                    .map(|p| p.pos)
                    .unwrap_or(base.pos);
                globe_scene::draw_event_marker_pub(
                    painter,
                    ProjectedPoint {
                        pos: base.pos,
                        depth: base.depth_ndc,
                        front_facing: true,
                    },
                    tip,
                    event,
                    is_selected,
                    time,
                    model.marker_scale(),
                );
                Some(MapMarker::new(&event.id, base.pos, tip, model.marker_scale()))
            })
            .collect()
    };

    let camera_markers: Vec<MapMarker> = if model.active_body != ActiveBody::Earth
        || !model.show_camera_markers
    {
        Vec::new()
    } else {
        model
            .cameras
            .iter()
            .filter_map(|camera| {
                let base = proj.project_surface(camera.location).filter(|p| p.front_facing)?;
                let tip = proj
                    .project_elevated_radial(
                        camera.location.lat as f64,
                        camera.location.lon as f64,
                        0.0,
                        spire_scale_m * 0.7,
                    )
                    .map(|p| p.pos)
                    .unwrap_or(base.pos);
                draw_camera_spire(
                    painter,
                    base.pos,
                    tip,
                    selected_camera_id == Some(camera.id.as_str()),
                    model.marker_scale(),
                );
                Some(MapMarker::new(&camera.id, base.pos, tip, model.marker_scale()))
            })
            .collect()
    };

    let buildout_markers =
        crate::buildout::markers::draw(painter, &model.buildout, model.active_body, |point| {
            proj.project_surface(point)
                .filter(|p| p.front_facing)
                .map(|p| p.pos)
        });

    if model.show_active_fires
        && model.active_body == ActiveBody::Earth
        && !model.active_fires.is_empty()
    {
        let projected: Vec<_> = model
            .active_fires
            .iter()
            .filter_map(|d| {
                proj.project_surface(d.location)
                    .filter(|p| p.front_facing && rect.expand(16.0).contains(p.pos))
                    .map(|p| super::fire_layer::ProjectedFire::new(p.pos, d))
            })
            .collect();
        if !projected.is_empty() {
            super::fire_layer::draw_mesh(painter, super::fire_layer::build_mesh(&projected));
        }
    }

    if model.active_body == ActiveBody::Earth && (model.show_deflock_alprs || model.flock.show) {
        let step_deg = (half_deg * 0.05).clamp(0.0005, 0.05);
        let projected: Vec<_> = model
            .public_camera_positions()
            .filter_map(|(loc, dir)| {
                let p = proj
                    .project_surface(loc)
                    .filter(|p| p.front_facing && rect.expand(16.0).contains(p.pos))?;
                let screen_dir = deflock_layer::bearing_target(loc, dir, step_deg)
                    .and_then(|t| proj.project_surface(t).filter(|q| q.front_facing))
                    .and_then(|q| {
                        let d = q.pos - p.pos;
                        (d.length_sq() > f32::EPSILON).then(|| d.y.atan2(d.x))
                    });
                Some(deflock_layer::ProjectedAlprMarker::new(p.pos, screen_dir))
            })
            .collect();
        if !projected.is_empty() {
            deflock_layer::draw_mesh(painter, deflock_layer::build_mesh(&projected));
        }
    }

    let transit_markers = crate::transit::draw(painter, rect, model, |geo| {
        proj.project_surface(geo)
            .filter(|p| p.front_facing)
            .map(|p| p.pos)
    });

    // Ships & Flights now stay visible at ALL zoom levels!
    let projected_ships: Vec<(usize, ProjectedPoint)> = if model.show_ships
        && model.active_body == ActiveBody::Earth
    {
        model
            .tracks
            .iter()
            .enumerate()
            .filter_map(|(i, track)| {
                proj.project_surface(track.location)
                    .filter(|p| p.front_facing)
                    .map(|p| {
                        (
                            i,
                            ProjectedPoint {
                                pos: p.pos,
                                depth: p.depth_ndc,
                                front_facing: true,
                            },
                        )
                    })
            })
            .collect()
    } else {
        Vec::new()
    };
    if !projected_ships.is_empty() {
        globe_scene::draw_ships_pub(painter, &model.tracks, &projected_ships, model.selected_track_mmsi);
    }
    let ship_markers: Vec<(u64, egui::Pos2)> = projected_ships
        .iter()
        .map(|(i, p)| (model.tracks[*i].mmsi, p.pos))
        .collect();

    let projected_flights: Vec<(usize, ProjectedPoint)> = if model.show_flights
        && model.active_body == ActiveBody::Earth
    {
        model
            .flights
            .iter()
            .enumerate()
            .filter_map(|(i, flight)| {
                proj.project_surface(flight.location)
                    .filter(|p| p.front_facing)
                    .map(|p| {
                        (
                            i,
                            ProjectedPoint {
                                pos: p.pos,
                                depth: p.depth_ndc,
                                front_facing: true,
                            },
                        )
                    })
            })
            .collect()
    } else {
        Vec::new()
    };
    if !projected_flights.is_empty() {
        globe_scene::draw_flights_pub(
            painter,
            &model.flights,
            &projected_flights,
            model.selected_flight_icao24.as_deref(),
        );
    }
    let flight_markers: Vec<(String, egui::Pos2)> = projected_flights
        .iter()
        .map(|(i, p)| (model.flights[*i].icao24.clone(), p.pos))
        .collect();

    let arcgis_feature_markers = if !model.arcgis_features.is_empty() {
        draw_arcgis_unified(
            painter,
            &proj,
            &model.arcgis_features,
            model.selected_arcgis_feature.as_ref(),
        )
    } else {
        Vec::new()
    };

    // Agent annotations
    for ann in &model.agent_annotations {
        if let Some(pt) = proj.project_surface(ann.location).filter(|p| p.front_facing) {
            let col = theme::topo_color();
            painter.circle_stroke(pt.pos, 8.0, egui::Stroke::new(1.5, col));
            painter.circle_filled(pt.pos, 3.0, egui::Color32::WHITE);
            painter.text(
                pt.pos + egui::vec2(10.0, -4.0),
                egui::Align2::LEFT_CENTER,
                &ann.label,
                egui::FontId::proportional(11.0),
                col,
            );
        }
    }

    // Targeting BEAM — projects at actual terrain elevation so the ground-strike
    // rises and falls over ridges and valleys and aligns with centered event spires.
    if let Some(elev) = beam_elev {
        draw_unified_beam(painter, rect, &proj, elev);
    }

    // HUD frame & continuous scale legend
    if !model.obs_view {
        painter.rect_stroke(
            rect.shrink(6.0),
            12.0,
            egui::Stroke::new(0.7, theme::topo_color().gamma_multiply(0.45)),
            egui::StrokeKind::Outside,
        );
        draw_unified_legend(painter, rect, &proj, model);
    }

    GlobeScene {
        event_markers,
        camera_markers,
        ship_markers,
        flight_markers,
        transit_markers,
        arcgis_feature_markers,
        landing_point_markers,
        buildout_markers,
        beam_elevation_m: beam_elev,
    }
}

fn draw_geojson_unified(
    painter: &egui::Painter,
    proj: &MapProjection,
    layers: &[GeoJsonLayer],
    cables: Option<&crate::submarine_cables::CableCatalog>,
) {
    let pointer = super::infrastructure_hover::pointer();
    for layer in layers {
        if !layer.visible {
            continue;
        }
        let col = egui::Color32::from_rgba_unmultiplied(
            layer.color[0],
            layer.color[1],
            layer.color[2],
            layer.color[3],
        );
        let stroke = egui::Stroke::new(1.2, col);
        for (feat_idx, feat) in layer.features.iter().enumerate() {
            match &feat.geometry {
                GeoJsonGeometry::Point(pt) => {
                    if let Some(p) = proj.project_surface(*pt).filter(|p| p.front_facing) {
                        painter.circle_filled(p.pos, 3.0, col);
                    }
                }
                GeoJsonGeometry::LineString(pts) => {
                    draw_geo_polyline_unified(painter, proj, pts, stroke, pointer, cables, feat_idx);
                }
                GeoJsonGeometry::MultiLineString(lines) => {
                    for pts in lines {
                        draw_geo_polyline_unified(painter, proj, pts, stroke, pointer, cables, feat_idx);
                    }
                }
                GeoJsonGeometry::Polygon(rings) => {
                    for ring in rings {
                        draw_geo_polyline_unified(painter, proj, ring, stroke, pointer, None, 0);
                    }
                }
                GeoJsonGeometry::MultiPolygon(polys) => {
                    for rings in polys {
                        for ring in rings {
                            draw_geo_polyline_unified(painter, proj, ring, stroke, pointer, None, 0);
                        }
                    }
                }
            }
        }
    }
}

fn draw_geo_polyline_unified(
    painter: &egui::Painter,
    proj: &MapProjection,
    pts: &[GeoPoint],
    stroke: egui::Stroke,
    pointer: Option<egui::Pos2>,
    cables: Option<&crate::submarine_cables::CableCatalog>,
    feat_idx: usize,
) {
    let mut seg = Vec::new();
    let mut best_dist = f32::INFINITY;
    for pt in pts {
        if let Some(p) = proj.project_surface(*pt).filter(|p| p.front_facing) {
            if let (Some(ptr), Some(&prev)) = (pointer, seg.last()) {
                best_dist = best_dist.min(super::infrastructure_hover::line_distance(ptr, prev, p.pos));
            }
            seg.push(p.pos);
        } else {
            if seg.len() >= 2 {
                painter.add(egui::Shape::line(std::mem::take(&mut seg), stroke));
            } else {
                seg.clear();
            }
        }
    }
    if seg.len() >= 2 {
        painter.add(egui::Shape::line(seg, stroke));
    }
    if best_dist <= 8.0
        && let Some(catalog) = cables
        && let Some(info) = catalog.cables.get(feat_idx)
    {
        super::infrastructure_hover::cable(info, best_dist);
    }
}

fn draw_arcgis_unified(
    painter: &egui::Painter,
    proj: &MapProjection,
    features: &[ArcGisFeature],
    selected: Option<&(String, i64)>,
) -> Vec<(String, i64, egui::Pos2)> {
    let mut out = Vec::new();
    for feat in features {
        let Some(p) = proj.project_surface(feat.location).filter(|p| p.front_facing) else {
            continue;
        };
        let col = arcgis_source::feature_color(feat);
        let has_cas = feat.has_casualties();
        let is_selected = selected
            .map(|(u, id)| u == &feat.source_url && *id == feat.object_id)
            .unwrap_or(false);
        if is_selected {
            painter.circle_stroke(
                p.pos,
                if has_cas { 13.0 } else { 11.0 },
                egui::Stroke::new(1.5, egui::Color32::WHITE),
            );
        }
        painter.circle_stroke(
            p.pos,
            if has_cas { 9.0 } else { 6.5 },
            egui::Stroke::new(2.5, col.gamma_multiply(0.14)),
        );
        painter.circle_filled(p.pos, if has_cas { 3.5 } else { 2.5 }, col);
        out.push((feat.source_url.clone(), feat.object_id, p.pos));
    }
    out
}

fn contour_elevation_near_target(
    body: ActiveBody,
    target: GeoPoint,
    margin_deg: f32,
) -> Option<f32> {
    let pyr = contour_pyramid().lock().ok()?;
    let body_key = body as u8;
    let query = [
        target.lon - margin_deg,
        target.lat - margin_deg,
        target.lon + margin_deg,
        target.lat + margin_deg,
    ];
    let query_rect = rect_from_f32(query);
    let mut best_bucket = i32::MIN;
    let mut max_elev: Option<f32> = None;
    for (&(b, zb, _, _), tile) in &pyr.tiles {
        if b != body_key || zb < best_bucket {
            continue;
        }
        if let Some(tr) = tile.rect
            && !rect_intersects(tr, query_rect)
        {
            continue;
        }
        let mut tile_max: Option<f32> = None;
        for c in tile.contours.iter() {
            if tile_max.is_some_and(|m| c.elevation_m <= m) {
                continue;
            }
            if c.points.iter().any(|p| {
                p.lat >= query[1] && p.lat <= query[3] && p.lon >= query[0] && p.lon <= query[2]
            }) {
                tile_max = Some(c.elevation_m);
            }
        }
        if let Some(elev) = tile_max {
            if zb > best_bucket {
                best_bucket = zb;
                max_elev = Some(elev);
            } else {
                max_elev = Some(max_elev.map_or(elev, |m| m.max(elev)));
            }
        }
    }
    max_elev
}

fn beam_ground_pos(proj: &MapProjection, rect: egui::Rect, elevation_m: f32) -> egui::Pos2 {
    proj.project_geo(proj.target_geo.lat, proj.target_geo.lon, elevation_m as f64)
        .filter(|p| p.front_facing)
        .map(|p| p.pos)
        .unwrap_or_else(|| rect.center())
}

fn draw_unified_beam(
    painter: &egui::Painter,
    rect: egui::Rect,
    proj: &MapProjection,
    elevation_m: f32,
) {
    let cherry = egui::Color32::from_rgb(210, 18, 50);
    let ground = beam_ground_pos(proj, rect, elevation_m);
    let sky_top = egui::pos2(ground.x, rect.top() + 14.0);
    let mid = egui::pos2(ground.x, egui::lerp(sky_top.y..=ground.y, 0.45));
    let lower = egui::pos2(ground.x, egui::lerp(sky_top.y..=ground.y, 0.28));

    // Wide outer atmospheric glow
    painter.line_segment(
        [sky_top, ground],
        egui::Stroke::new(8.0_f32, cherry.gamma_multiply(0.05)),
    );
    // Mid glow — brighter toward ground
    painter.line_segment(
        [mid, ground],
        egui::Stroke::new(4.5_f32, cherry.gamma_multiply(0.14)),
    );
    // Crisp layered beam core
    painter.line_segment(
        [sky_top, ground],
        egui::Stroke::new(1.1_f32, cherry.gamma_multiply(0.32)),
    );
    painter.line_segment(
        [lower, ground],
        egui::Stroke::new(1.1_f32, cherry.gamma_multiply(0.68)),
    );
    // Horizontal ground-strike tick
    let tick = 9.0_f32;
    painter.line_segment(
        [
            egui::pos2(ground.x - tick, ground.y),
            egui::pos2(ground.x + tick, ground.y),
        ],
        egui::Stroke::new(1.3_f32, cherry.gamma_multiply(0.90)),
    );
    // Contact glow halo, ring, and hot core
    painter.circle_stroke(
        ground,
        6.5_f32,
        egui::Stroke::new(4.0_f32, cherry.gamma_multiply(0.10)),
    );
    painter.circle_stroke(
        ground,
        5.0_f32,
        egui::Stroke::new(1.2_f32, cherry.gamma_multiply(0.78)),
    );
    painter.circle_filled(ground, 1.8_f32, cherry);
}

fn draw_unified_legend(
    painter: &egui::Painter,
    rect: egui::Rect,
    proj: &MapProjection,
    model: &AppModel,
) {
    let body_name = match model.active_body {
        ActiveBody::Earth => "EARTH",
        ActiveBody::Moon => "MOON",
        ActiveBody::Mars => "MARS",
    };
    let tilt_deg = proj.tilt.to_degrees().round() as i32;
    let hdg_deg = (proj.heading.to_degrees().rem_euclid(360.0)).round() as i32;
    painter.text(
        egui::pos2(rect.left() + 24.0, rect.bottom() - 78.0),
        egui::Align2::LEFT_TOP,
        format!(
            "{body_name} · {}\nSPAN {} · {:.1} m/px\nHDG {hdg_deg:03}° · TILT {tilt_deg}°",
            proj.projection.label(),
            proj.scale_label(),
            proj.meters_per_pixel(),
        ),
        egui::FontId::monospace(11.5),
        theme::text_muted(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panels::world_map::atlas_relief::unified_contour_interval_m;
    use crate::panels::world_map::local_contour_pass::LocalTileId;

    #[test]
    fn contour_lods_coarsen_cleanly_toward_global_view() {
        // Atlas 12-level ladder coarsens all the way up to 2000 m at full planet scale.
        assert_eq!(unified_contour_interval_m(15_000.0), 2_000.0);
        assert_eq!(unified_contour_interval_m(7_500.0), 1_000.0);
        assert_eq!(unified_contour_interval_m(4_000.0), 500.0);
        assert_eq!(unified_contour_interval_m(2_000.0), 250.0);
        assert_eq!(unified_contour_interval_m(900.0), 100.0);
        assert_eq!(unified_contour_interval_m(400.0), 50.0);
        assert_eq!(unified_contour_interval_m(150.0), 25.0);
        assert_eq!(unified_contour_interval_m(60.0), 10.0);
        assert_eq!(unified_contour_interval_m(20.0), 5.0);
        assert_eq!(unified_contour_interval_m(6.0), 2.0);
        assert_eq!(unified_contour_interval_m(2.0), 1.0);
        assert_eq!(unified_contour_interval_m(0.5), 0.5);

        // Non-Atlas global vector LODs filter dense low-elevation contours at planet scale.
        assert_eq!(global_vector_lod(12_000.0), 0);
        assert!(!include_global_topo(200.0, 0));
        assert!(!include_global_topo(400.0, 0));
        assert!(include_global_topo(1_000.0, 0));
        assert!(include_global_topo(2_000.0, 0));
        assert!(!include_global_bathy(-200.0, 0));
        assert!(include_global_bathy(-2_000.0, 0));

        assert_eq!(global_vector_lod(1_200.0), 3);
        assert!(include_global_topo(200.0, 3));
        assert!(include_global_bathy(-200.0, 3));
    }

    fn pyramid_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn contour_pyramid_retains_loaded_tiles_across_zoom_in_and_out_until_replaced() {
        let _guard = pyramid_test_lock();
        clear_retained_contours();
        let make_contour = |lon0: f32, lat0: f32, lon1: f32, lat1: f32| {
            Arc::new(vec![ContourPath {
                elevation_m: 100.0,
                points: vec![
                    GeoPoint { lat: lat0, lon: lon0 },
                    GeoPoint { lat: lat1, lon: lon1 },
                ],
            }])
        };
        let vis = [-122.5, 46.5, -121.0, 47.5];

        // 1. Load coarse bucket 1 tile covering [-123, 46, -120, 48].
        let coarse_id = LocalTileId { zoom_bucket: 1, lat_bucket: 10, lon_bucket: -20 };
        let coarse = make_contour(-123.0, 46.0, -120.0, 48.0);
        let kept = retain_and_select_tiles(
            ActiveBody::Earth,
            1,
            Some(vis),
            std::iter::once((coarse_id, coarse.clone(), Some([-123.0, 46.0, -120.0, 48.0]))),
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id.zoom_bucket, 1);

        // 2. Zoom IN to bucket 3 before any bucket-3 tile finishes loading:
        //    the coarse bucket-1 tile MUST stay visible (never cleared!).
        let still_kept = retain_and_select_tiles(
            ActiveBody::Earth,
            3,
            Some(vis),
            std::iter::empty(),
        );
        assert!(
            still_kept.iter().any(|t| t.id == coarse_id),
            "coarse tile must remain visible while finer tiles are loading"
        );

        // 3. A fine bucket-3 tile arrives covering [-122.5, 46.5, -121.0, 47.5]:
        let fine_id = LocalTileId { zoom_bucket: 3, lat_bucket: 40, lon_bucket: -80 };
        let fine = make_contour(-122.5, 46.5, -121.0, 47.5);
        let with_fine = retain_and_select_tiles(
            ActiveBody::Earth,
            3,
            Some(vis),
            std::iter::once((fine_id, fine, Some([-122.5, 46.5, -121.0, 47.5]))),
        );
        assert!(with_fine.iter().any(|t| t.id == fine_id));

        // 4. Zoom OUT back to bucket 0 before bucket-0 loads:
        //    both loaded finer tiles stay visible until bucket-0 covers them!
        let zoomed_out = retain_and_select_tiles(
            ActiveBody::Earth,
            0,
            Some([-125.0, 45.0, -119.0, 49.0]),
            std::iter::empty(),
        );
        assert!(
            zoomed_out.iter().any(|t| t.id == coarse_id || t.id == fine_id),
            "loaded tiles must remain visible while zooming out until coarser tiles load"
        );
    }

    #[test]
    fn earth_contour_tiers_bridge_global_regional_400m_and_srtm_200m() {
        // Full planet / continental (> 10°): Global overview only
        assert_eq!(earth_contour_tier(15.0, 1.0), None);
        assert_eq!(earth_contour_tier(10.1, 1.0), None);

        // Regional intermediate LOD (4.2°..=10.0°, e.g. SPAN 1186 km -> half_deg ~5.3°):
        // uses bucket 0 tiles on disk remapped to REGIONAL_BUCKET (-1) at 400 m intervals.
        assert_eq!(earth_contour_tier(8.0, 1.0), Some((0.5, REGIONAL_BUCKET)));
        assert_eq!(earth_contour_tier(5.3, 1.0), Some((0.5, REGIONAL_BUCKET)));

        // SRTM 200 m tier (2.4°..=4.2°): bucket 0
        assert_eq!(earth_contour_tier(3.5, 1.0), Some((0.5, 0)));

        // Finer SRTM/3DEP tiers (<= 2.4°): bucket >= 1
        let (rz, bucket) = earth_contour_tier(1.8, 1.5).expect("fine tier");
        assert!(rz >= 1.0);
        assert!(bucket >= 1);

        // Regional bucket filters to 400 m steps and coarsens chord geometry
        assert!(!bucket_include_elev(REGIONAL_BUCKET, 200.0));
        assert!(bucket_include_elev(REGIONAL_BUCKET, 400.0));
        assert!(!bucket_include_elev(REGIONAL_BUCKET, 600.0));
        assert!(bucket_include_elev(REGIONAL_BUCKET, 800.0));
        assert!(bucket_include_elev(0, 200.0));

        // Major contour steps scale per bucket instead of coloring every 100 m/200 m line major
        assert_eq!(bucket_major_step_m(REGIONAL_BUCKET), 2_000.0);
        assert_eq!(bucket_major_step_m(0), 1_000.0);
        assert_eq!(bucket_major_step_m(1), 500.0);
        assert!(!is_major_contour(400.0, bucket_major_step_m(REGIONAL_BUCKET)));
        assert!(is_major_contour(2_000.0, bucket_major_step_m(REGIONAL_BUCKET)));
        assert!(!is_major_contour(200.0, bucket_major_step_m(0)));
        assert!(is_major_contour(1_000.0, bucket_major_step_m(0)));

        // Chord simplification applies to regional and 200 m tiers, disabled for fine tiers
        assert!(bucket_min_chord_deg(REGIONAL_BUCKET) > bucket_min_chord_deg(0));
        assert!(bucket_min_chord_deg(0) > 0.0);
        assert_eq!(bucket_min_chord_deg(1), 0.0);
    }

    #[test]
    fn unified_beam_rises_with_terrain_elevation_at_oblique_tilt() {
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 720.0));
        let mut view = crate::model::GlobeViewState::from_focus(GeoPoint {
            lat: 45.8,
            lon: 6.9,
        });
        view.range_m = 40_000.0;
        view.tilt = 0.85;
        let proj = MapProjection::from_view(&view, ActiveBody::Earth, rect, 1.0);
        let sea = beam_ground_pos(&proj, rect, 0.0);
        let peak = beam_ground_pos(&proj, rect, 4_800.0);
        assert!(
            peak.y < sea.y - 20.0,
            "expected elevated beam strike above sea level: peak={peak:?} sea={sea:?}"
        );
        assert!((peak.x - sea.x).abs() < 1.0);
    }

    #[test]
    fn coarse_tile_is_evicted_when_covered_by_grid_of_finer_tiles() {
        let _guard = pyramid_test_lock();
        clear_retained_contours();
        let make_contour = |lon0: f32, lat0: f32, lon1: f32, lat1: f32| {
            Arc::new(vec![ContourPath {
                elevation_m: 200.0,
                points: vec![
                    GeoPoint { lat: lat0, lon: lon0 },
                    GeoPoint { lat: lat1, lon: lon1 },
                ],
            }])
        };
        let vis = [35.0, 31.0, 36.0, 32.0];

        // Seed one coarse bucket-1 tile covering [35, 31, 36, 32].
        let coarse_id = LocalTileId { zoom_bucket: 1, lat_bucket: 31, lon_bucket: 35 };
        let _ = retain_and_select_tiles(
            ActiveBody::Earth,
            1,
            Some(vis),
            std::iter::once((coarse_id, make_contour(35.1, 31.5, 35.9, 31.5), Some(vis))),
        );

        // Zoom IN to bucket 4 and cover the coarse footprint with a 2x2 mosaic of finer tiles.
        let quadrants = [
            (0, 0, [35.0, 31.0, 35.5, 31.5]),
            (0, 1, [35.5, 31.0, 36.0, 31.5]),
            (1, 0, [35.0, 31.5, 35.5, 32.0]),
            (1, 1, [35.5, 31.5, 36.0, 32.0]),
        ];
        let fine_tiles: Vec<_> = quadrants
            .iter()
            .map(|&(dlat, dlon, b)| {
                let id = LocalTileId {
                    zoom_bucket: 4,
                    lat_bucket: 100 + dlat,
                    lon_bucket: 100 + dlon,
                };
                let mid_lat = (b[1] + b[3]) * 0.5;
                (id, make_contour(b[0] + 0.05, mid_lat, b[2] - 0.05, mid_lat), Some(b))
            })
            .collect();

        let selected = retain_and_select_tiles(ActiveBody::Earth, 4, Some(vis), fine_tiles.into_iter());
        assert_eq!(selected.len(), 4);
        assert!(
            selected.iter().all(|t| t.id.zoom_bucket == 4),
            "coarse tile fully covered by finer mosaic must be completely evicted"
        );
    }

    #[test]
    fn partially_covered_coarse_tile_is_clipped_disjointly_and_cached() {
        let _guard = pyramid_test_lock();
        clear_retained_contours();
        let make_contour = |lon0: f32, lat0: f32, lon1: f32, lat1: f32| {
            Arc::new(vec![ContourPath {
                elevation_m: 300.0,
                points: vec![
                    GeoPoint { lat: lat0, lon: lon0 },
                    GeoPoint { lat: lat1, lon: lon1 },
                ],
            }])
        };
        let vis = [35.0, 31.0, 36.0, 32.0];
        let coarse_id = LocalTileId { zoom_bucket: 1, lat_bucket: 31, lon_bucket: 35 };
        let _ = retain_and_select_tiles(
            ActiveBody::Earth,
            1,
            Some(vis),
            std::iter::once((coarse_id, make_contour(35.1, 31.5, 35.9, 31.5), Some(vis))),
        );

        // Cover only the western half [35.0, 31.0, 35.5, 32.0] with a fine bucket-4 tile.
        let fine_id = LocalTileId { zoom_bucket: 4, lat_bucket: 100, lon_bucket: 100 };
        let west = [35.0, 31.0, 35.5, 32.0];
        let first = retain_and_select_tiles(
            ActiveBody::Earth,
            4,
            Some(vis),
            std::iter::once((fine_id, make_contour(35.1, 31.5, 35.4, 31.5), Some(west))),
        );
        let coarse_clipped = first
            .iter()
            .find(|t| t.id == coarse_id)
            .expect("uncovered eastern half of coarse tile should remain visible");
        assert!(!coarse_clipped.contours.is_empty());
        for c in coarse_clipped.contours.iter() {
            for p in &c.points {
                assert!(
                    p.lon >= 35.5 - 1e-4,
                    "coarse fallback contour must be clipped outside fine tile, got lon={}",
                    p.lon
                );
            }
        }

        // Calling again with unchanged coverage must reuse the cached clipped Arc.
        let second = retain_and_select_tiles(ActiveBody::Earth, 4, Some(vis), std::iter::empty());
        let coarse_again = second
            .iter()
            .find(|t| t.id == coarse_id)
            .expect("cached coarse fallback still visible");
        assert!(
            Arc::ptr_eq(&coarse_clipped.contours, &coarse_again.contours),
            "unchanged clipped fallback must keep identical Arc pointer for RtcBatchCache stability"
        );
    }

    #[test]
    fn empty_ready_target_tile_covers_and_evicts_coarse_fallback() {
        let _guard = pyramid_test_lock();
        clear_retained_contours();
        let vis = [35.0, 31.0, 35.5, 31.5];
        let coarse_id = LocalTileId { zoom_bucket: 1, lat_bucket: 31, lon_bucket: 35 };
        let coarse_line = Arc::new(vec![ContourPath {
            elevation_m: 100.0,
            points: vec![
                GeoPoint { lat: 31.25, lon: 35.1 },
                GeoPoint { lat: 31.25, lon: 35.4 },
            ],
        }]);
        let _ = retain_and_select_tiles(
            ActiveBody::Earth,
            1,
            Some(vis),
            std::iter::once((coarse_id, coarse_line, Some(vis))),
        );

        // An empty decoded target tile (e.g., water/flat basin) replaces the coarse tile.
        let empty_id = LocalTileId { zoom_bucket: 4, lat_bucket: 120, lon_bucket: 140 };
        let selected = retain_and_select_tiles(
            ActiveBody::Earth,
            4,
            Some(vis),
            std::iter::once((empty_id, Arc::new(Vec::new()), Some(vis))),
        );
        assert!(
            selected.is_empty(),
            "empty ready target tile should evict coarse fallback without emitting an empty batch"
        );
    }

    #[test]
    fn oblique_tier_selection_covers_tilted_viewport_and_resists_dwell_wave() {
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 720.0));
        let mut view = crate::model::GlobeViewState::from_focus(GeoPoint {
            lat: 31.65,
            lon: 35.23,
        });
        view.range_m = 72_000.0;
        view.tilt = 0.78;
        view.sync_legacy_from_unified();

        let proj = MapProjection::from_view(&view, ActiveBody::Earth, rect, 1.0);
        let half_deg = proj.visible_half_extent_deg();
        let vis = proj
            .visible_bounds()
            .map(|b| [b[0] as f32, b[1] as f32, b[2] as f32, b[3] as f32]);
        let eff_half = oblique_half_extent_deg(
            half_deg,
            proj.tilt,
            proj.aspect as f32,
            proj.target_geo.lat as f32,
            proj.target_geo.lon as f32,
            vis,
        );
        let arrival = select_earth_contour_tier(half_deg, view.local_zoom, eff_half, None)
            .expect("local SRTM tier");
        let coverage = arrival.load_radius as f32 * earth_bucket_step_deg(arrival.target_bucket);
        assert!(
            coverage + 1e-4 >= eff_half,
            "selected tier {:?} coverage {coverage} must cover oblique extent {eff_half}",
            arrival
        );

        // Simulate Follow Events dwell altitude wave (±30% around landing range) and
        // verify hysteresis keeps target_bucket stable instead of thrashing.
        let mut prev = Some(arrival);
        for &scale in &[0.82_f64, 0.75, 0.95, 1.15, 1.30, 1.10, 0.90] {
            view.range_m = 72_000.0 * scale;
            view.sync_legacy_from_unified();
            let p = MapProjection::from_view(&view, ActiveBody::Earth, rect, 1.0);
            let hd = p.visible_half_extent_deg();
            let vb = p
                .visible_bounds()
                .map(|b| [b[0] as f32, b[1] as f32, b[2] as f32, b[3] as f32]);
            let eh = oblique_half_extent_deg(
                hd,
                p.tilt,
                p.aspect as f32,
                p.target_geo.lat as f32,
                p.target_geo.lon as f32,
                vb,
            );
            let next = select_earth_contour_tier(hd, view.local_zoom, eh, prev)
                .expect("dwell stays in local SRTM tier");
            assert_eq!(
                next.target_bucket, arrival.target_bucket,
                "dwell altitude wave at scale={scale} should not thrash bucket ({:?} -> {:?})",
                arrival, next
            );
            prev = Some(next);
        }
    }

    #[test]
    fn pending_target_tile_does_not_evict_coarse_fallback_until_gpu_uploaded() {
        let _guard = pyramid_test_lock();
        clear_retained_contours();
        let vis = rect_from_f32([35.0, 31.0, 36.0, 32.0]);
        let make_line = |elev: f32| {
            Arc::new(vec![ContourPath {
                elevation_m: elev,
                points: vec![
                    GeoPoint { lat: 31.5, lon: 35.1 },
                    GeoPoint { lat: 31.5, lon: 35.9 },
                ],
            }])
        };

        // 1. Seed a GPU-ready coarse bucket-1 tile.
        let coarse_id = LocalTileId { zoom_bucket: 1, lat_bucket: 31, lon_bucket: 35 };
        let _ = retain_and_select_tiles_with_readiness(
            ActiveBody::Earth,
            1,
            Some(vis),
            std::iter::once((coarse_id, make_line(200.0), Some(vis))),
            |_| true,
        );

        // 2. A fine bucket-4 tile arrives on CPU, NOT yet uploaded to GPU.
        let fine_id = LocalTileId { zoom_bucket: 4, lat_bucket: 100, lon_bucket: 100 };
        let pending = retain_and_select_tiles_with_readiness(
            ActiveBody::Earth,
            4,
            Some(vis),
            std::iter::once((fine_id, make_line(100.0), Some(vis))),
            |_| false,
        );
        assert_eq!(pending.ready_target.len(), 0);
        assert_eq!(pending.pending_target.len(), 1);
        assert!(
            pending.fallback.iter().any(|t| t.id == coarse_id),
            "coarse tile must stay visible while fine tile awaits GPU upload"
        );

        // 3. On the next frame, once the fine tile is uploaded on GPU, coarse is evicted.
        let uploaded = retain_and_select_tiles_with_readiness(
            ActiveBody::Earth,
            4,
            Some(vis),
            std::iter::empty(),
            |t| t.id == fine_id,
        );
        assert_eq!(uploaded.ready_target.len(), 1);
        assert!(uploaded.pending_target.is_empty());
        assert!(
            uploaded.fallback.is_empty(),
            "coarse tile should be dropped once covering fine tile is GPU-resident"
        );
    }

    #[test]
    fn clipped_global_topo_fills_only_uncovered_regions_and_caches() {
        let _guard = pyramid_test_lock();
        clear_retained_contours();
        let topo = Arc::new(vec![ContourPath {
            elevation_m: 600.0,
            points: vec![
                GeoPoint { lat: 31.5, lon: 34.2 },
                GeoPoint { lat: 31.5, lon: 36.8 },
            ],
        }]);
        let vis = rect_from_f32([34.5, 31.0, 36.5, 32.0]);
        let covered = vec![rect_from_f32([35.0, 31.0, 36.0, 32.0])];

        let first = clipped_global_topo_for_uncovered(&topo, 3, vis, &covered)
            .expect("uncovered margins around SRTM patch must receive clipped global topo");
        let mut saw_west = false;
        let mut saw_east = false;
        for c in first.iter() {
            for p in &c.points {
                assert!(
                    p.lon <= 35.0 + 1e-4 || p.lon >= 36.0 - 1e-4,
                    "clipped global topo must not overlap covered SRTM rect, got lon={}",
                    p.lon
                );
                if p.lon < 34.9 {
                    saw_west = true;
                }
                if p.lon > 36.1 {
                    saw_east = true;
                }
            }
        }
        assert!(saw_west && saw_east, "both uncovered sides should be filled");

        let second = clipped_global_topo_for_uncovered(&topo, 3, vis, &covered)
            .expect("cached clipped global topo");
        assert!(
            Arc::ptr_eq(&first, &second),
            "unchanged window and covered set must reuse cached Arc"
        );

        let full_cover = vec![rect_from_f32([34.0, 30.5, 37.0, 32.5])];
        assert!(
            clipped_global_topo_for_uncovered(&topo, 3, vis, &full_cover).is_none(),
            "fully covered viewport should suppress global topo completely"
        );
    }

    #[test]
    fn low_res_lods_are_smoothed_while_high_res_lods_stay_exact() {
        assert!(matches!(bucket_contour_smooth(REGIONAL_BUCKET), ContourSmooth::Chaikin(_)));
        assert!(matches!(bucket_contour_smooth(0), ContourSmooth::Chaikin(_)));
        assert!(matches!(bucket_contour_smooth(1), ContourSmooth::Taubin(_)));
        assert!(matches!(bucket_contour_smooth(2), ContourSmooth::Taubin(_)));
        for high_bucket in 3..=10 {
            assert_eq!(bucket_contour_smooth(high_bucket), ContourSmooth::None);
        }

        // Open 90-degree corner: Chaikin pins exact endpoints and rounds the corner.
        let bend = vec![
            GeoPoint { lat: 0.0, lon: 0.0 },
            GeoPoint { lat: 0.0, lon: 1.0 },
            GeoPoint { lat: 1.0, lon: 1.0 },
        ];
        assert_eq!(smooth_polyline(&bend, ContourSmooth::None), bend);
        let chaikin = smooth_polyline(&bend, ContourSmooth::Chaikin(2));
        assert_eq!(chaikin.first().copied(), Some(bend[0]));
        assert_eq!(chaikin.last().copied(), Some(bend[2]));
        assert!(chaikin.len() > bend.len());
        assert!(
            chaikin.iter().all(|p| !(p.lat == 0.0 && p.lon == 1.0)),
            "sharp 90-degree interior corner should be rounded"
        );

        // Open jagged staircase: Taubin preserves endpoints, keeps vertex count, and reduces zigzag.
        let zigzag = vec![
            GeoPoint { lat: 0.0, lon: 0.0 },
            GeoPoint { lat: 0.2, lon: 0.25 },
            GeoPoint { lat: 0.0, lon: 0.50 },
            GeoPoint { lat: 0.2, lon: 0.75 },
            GeoPoint { lat: 0.0, lon: 1.0 },
        ];
        let taubin = smooth_polyline(&zigzag, ContourSmooth::Taubin(3));
        assert_eq!(taubin.len(), zigzag.len());
        assert_eq!(taubin[0], zigzag[0]);
        assert_eq!(taubin[4], zigzag[4]);
        let max_dev = taubin[1..4]
            .iter()
            .map(|p| (p.lat - 0.1).abs())
            .fold(0.0_f32, f32::max);
        assert!(max_dev < 0.09, "Taubin should dampen staircase amplitude, got {max_dev}");

        // Closed ring stays closed for both smoothers.
        let ring = vec![
            GeoPoint { lat: 0.0, lon: 0.0 },
            GeoPoint { lat: 0.0, lon: 1.0 },
            GeoPoint { lat: 1.0, lon: 1.0 },
            GeoPoint { lat: 1.0, lon: 0.0 },
            GeoPoint { lat: 0.0, lon: 0.0 },
        ];
        for mode in [ContourSmooth::Chaikin(2), ContourSmooth::Taubin(3)] {
            let s = smooth_polyline(&ring, mode);
            assert_eq!(s.first(), s.last(), "closed ring must remain closed for {mode:?}");
        }
    }
}
