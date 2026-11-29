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

#[derive(Clone)]
struct RetainedTile {
    id: super::local_contour_pass::LocalTileId,
    contours: Arc<Vec<ContourPath>>,
    bounds: Option<[f32; 4]>,
    last_used: u64,
}

/// Keeps loaded contour tiles across zoom-in and zoom-out until replaced by
/// higher- or lower-resolution tiles covering the same geographic area.
#[derive(Default)]
struct RetainedContourPyramid {
    tick: u64,
    tiles: HashMap<(u8, i32, i32, i32), RetainedTile>,
}

fn contour_pyramid() -> &'static Mutex<RetainedContourPyramid> {
    static PYRAMID: OnceLock<Mutex<RetainedContourPyramid>> = OnceLock::new();
    PYRAMID.get_or_init(|| Mutex::new(RetainedContourPyramid::default()))
}

pub(crate) fn clear_retained_contours() {
    if let Some(p) = contour_pyramid().lock().ok().as_mut() {
        p.tiles.clear();
    }
    if let Ok(mut cache) = rtc_batch_cache().lock() {
        cache.entries.clear();
    }
}

fn bounds_intersect(a: [f32; 4], b: [f32; 4]) -> bool {
    let center_lon = (b[0] + b[2]) * 0.5;
    let shift = ((center_lon - (a[0] + a[2]) * 0.5) / 360.0).round() * 360.0;
    let aw = a[0] + shift;
    let ae = a[2] + shift;
    ae > b[0] && aw < b[2] && a[3] > b[1] && a[1] < b[3]
}

fn bounds_contains(outer: [f32; 4], inner: [f32; 4]) -> bool {
    let center_lon = (outer[0] + outer[2]) * 0.5;
    let shift = ((center_lon - (inner[0] + inner[2]) * 0.5) / 360.0).round() * 360.0;
    let iw = inner[0] + shift;
    let ie = inner[2] + shift;
    iw >= outer[0] && ie <= outer[2] && inner[1] >= outer[1] && inner[3] <= outer[3]
}

fn contour_bounds(contours: &[ContourPath]) -> Option<[f32; 4]> {
    let mut w = f32::INFINITY;
    let mut s = f32::INFINITY;
    let mut e = f32::NEG_INFINITY;
    let mut n = f32::NEG_INFINITY;
    for c in contours {
        for p in &c.points {
            if p.lat.is_finite() && p.lon.is_finite() {
                w = w.min(p.lon);
                e = e.max(p.lon);
                s = s.min(p.lat);
                n = n.max(p.lat);
            }
        }
    }
    (w.is_finite() && s.is_finite() && e >= w && n >= s).then_some([w, s, e, n])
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

/// Choose `(source_zoom, target_bucket)` for Earth vector contours from ground
/// span: Global (`None`) -> Regional 400 m (`-1`) -> SRTM 200 m (`0`) ->
/// SRTM/3DEP 100 m..0.5 m (`1..=10`).
fn earth_contour_tier(half_deg: f32, local_zoom: f32) -> Option<(f32, i32)> {
    if half_deg > 10.0 {
        None
    } else if half_deg > 4.2 {
        Some((0.5, REGIONAL_BUCKET))
    } else if half_deg > 2.4 {
        Some((0.5, 0))
    } else {
        let rz = local_terrain_scene::local_render_zoom(local_zoom).max(1.0);
        Some((rz, super::srtm_focus_cache::zoom_bucket_for_zoom(rz)))
    }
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
    for contour in contours.iter() {
        if !include_fn(contour) {
            continue;
        }
        let (col, major) = color_fn(contour);
        let elev = if use_elevation { contour.elevation_m } else { 0.0 };
        if min_chord_sq <= 0.0 {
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
            let mut last: Option<GeoPoint> = None;
            let len = contour.points.len();
            for (idx, &pt) in contour.points.iter().enumerate() {
                if !pt.lat.is_finite() || !pt.lon.is_finite() {
                    last = None;
                    continue;
                }
                if let Some(prev) = last {
                    let dlat = pt.lat - prev.lat;
                    let dlon = pt.lon - prev.lon;
                    let is_last = idx + 1 == len;
                    if is_last || dlat * dlat + dlon * dlon >= min_chord_sq {
                        segs.push(RtcSegmentInstance::from_geo(
                            prev, elev, pt, elev, origin, radius_m, col, major,
                        ));
                        last = Some(pt);
                    }
                } else {
                    last = Some(pt);
                }
            }
        }
    }
    if segs.is_empty() {
        return None;
    }

    let key = layer_tag ^ (ptr as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ color_key;
    let batch = RtcLineBatch {
        key,
        version: (ptr as u64) ^ color_key,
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
        while cache.entries.len() >= 512 {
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

/// Record newly loaded tiles into the retained pyramid and return the composite
/// display set: target-bucket tiles plus any retained tiles from coarser/finer
/// buckets that intersect `visible` and aren't covered by target-bucket tiles.
fn retain_and_select_tiles(
    body: ActiveBody,
    target_bucket: i32,
    visible: Option<[f32; 4]>,
    loaded: impl Iterator<Item = (super::local_contour_pass::LocalTileId, Arc<Vec<ContourPath>>, Option<[f32; 4]>)>,
) -> Vec<RetainedTile> {
    let Ok(mut pyr) = contour_pyramid().lock() else {
        return Vec::new();
    };
    pyr.tick = pyr.tick.wrapping_add(1);
    let tick = pyr.tick;

    let body_key = body as u8;
    let mut target_bounds: Vec<[f32; 4]> = Vec::new();
    for (id, contours, explicit_bounds) in loaded {
        if contours.is_empty() {
            continue;
        }
        let bounds = explicit_bounds.or_else(|| contour_bounds(&contours));
        let key = (body_key, id.zoom_bucket, id.lat_bucket, id.lon_bucket);
        pyr.tiles.insert(
            key,
            RetainedTile {
                id,
                contours,
                bounds,
                last_used: tick,
            },
        );
    }

    // Collect ready tiles at target_bucket intersecting the viewport.
    let mut selected: Vec<RetainedTile> = Vec::new();
    for (&(b, zb, _, _), tile) in pyr.tiles.iter_mut() {
        if b != body_key || zb != target_bucket {
            continue;
        }
        if let (Some(vis), Some(tb)) = (visible, tile.bounds)
            && !bounds_intersect(tb, vis)
        {
            continue;
        }
        tile.last_used = tick;
        if let Some(tb) = tile.bounds {
            target_bounds.push(tb);
        }
        selected.push(tile.clone());
    }

    // Retain previously loaded tiles from OTHER zoom buckets (both coarser when
    // zooming in and finer when zooming out) wherever target_bucket tiles have
    // not yet replaced them.
    let mut fallback: Vec<(i32, RetainedTile)> = Vec::new();
    for (&(b, zb, _, _), tile) in pyr.tiles.iter_mut() {
        if b != body_key || zb == target_bucket {
            continue;
        }
        let Some(tb) = tile.bounds else {
            continue;
        };
        if let Some(vis) = visible
            && !bounds_intersect(tb, vis)
        {
            continue;
        }
        // Drop old tile once a ready target-bucket tile already covers its bounds.
        let covered_by_target = target_bounds.iter().any(|&new_b| bounds_contains(new_b, tb));
        if covered_by_target {
            continue;
        }
        tile.last_used = tick;
        let dist = (zb - target_bucket).abs();
        fallback.push((dist, tile.clone()));
    }
    fallback.sort_by_key(|(dist, _)| *dist);
    for (_, tile) in fallback.into_iter().take(48) {
        selected.push(tile);
    }

    // LRU cap so memory stays bounded while keeping active regions warm.
    while pyr.tiles.len() > 256 {
        let oldest = pyr
            .tiles
            .iter()
            .min_by_key(|(_, t)| t.last_used)
            .map(|(k, _)| *k);
        if let Some(old_k) = oldest {
            pyr.tiles.remove(&old_k);
        } else {
            break;
        }
    }

    selected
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
            // Previously loaded coarser/finer buckets stay visible until replaced!
            // Pre-warm the Follow Events landing region during transit so crisp
            // high-resolution SRTM tiles are already resident on arrival.
            let follow_landing = model.event_follow.local_landing(time).map(|(dest, zoom)| {
                let arrival_zoom = local_terrain_scene::local_render_zoom(zoom).max(1.0);
                let step = super::srtm_focus_cache::half_extent_for_zoom(arrival_zoom) * 0.45;
                contour_asset::LandingRegion {
                    tile: super::srtm_focus_cache::TileKey {
                        zoom_bucket: super::srtm_focus_cache::zoom_bucket_for_zoom(arrival_zoom),
                        lat_bucket: (dest.lat / step).round() as i32,
                        lon_bucket: (dest.lon / step).round() as i32,
                    },
                    radius: 3,
                }
            });
            let mut local_srtm_tiles: Vec<RetainedTile> = Vec::new();
            if let Some((source_zoom, target_bucket)) =
                earth_contour_tier(half_deg, model.globe_view.local_zoom)
            {
                let center = proj.target_geo.to_f32();
                let load_radius = if target_bucket == REGIONAL_BUCKET { 4 } else { 3 };
                let load = contour_asset::load_srtm_lod_region(
                    selected_root,
                    follow_landing,
                    center,
                    source_zoom,
                    source_zoom,
                    load_radius,
                    painter.ctx().clone(),
                );
                let iter = load
                    .tiles
                    .iter()
                    .chain(load.detail.iter().flat_map(|d| d.tiles.iter()))
                    .map(|t| {
                        let mut id = t.id;
                        if target_bucket == REGIONAL_BUCKET && id.zoom_bucket == 0 {
                            id.zoom_bucket = REGIONAL_BUCKET;
                        }
                        (
                            id,
                            Arc::clone(&t.contours),
                            t.bounds.map(|b| [b.min[0], b.min[1], b.max[0], b.max[1]]),
                        )
                    });
                local_srtm_tiles =
                    retain_and_select_tiles(ActiveBody::Earth, target_bucket, vis_f32_early, iter);
            } else if let Some(landing) = follow_landing {
                // Even while cruising at planetary altitude between distant events,
                // keep the destination SRTM region warming in the background.
                let (dest, zoom) = model.event_follow.local_landing(time).unwrap();
                let arrival_zoom = local_terrain_scene::local_render_zoom(zoom).max(1.0);
                let _ = contour_asset::load_srtm_lod_region(
                    selected_root,
                    Some(landing),
                    dest,
                    arrival_zoom,
                    arrival_zoom,
                    2,
                    painter.ctx().clone(),
                );
            }

            // Draw global topo only at planetary scale (> 10°) or as a temporary
            // fallback before regional/local SRTM tiles arrive — never overlap
            // coarse low-res global polygons on top of loaded SRTM contours.
            let need_global_topo = half_deg > 10.0 || local_srtm_tiles.is_empty();
            if need_global_topo
                && let Some(topo) = contour_asset::load_global_topo(
                    selected_root,
                    model.globe_view.zoom,
                    painter.ctx().clone(),
                )
            {
                let major_step = if g_lod <= 1 { 2_000 } else if g_lod == 2 { 1_000 } else { 500 };
                let lod_pal_key = pal_key ^ ((g_lod as u64).wrapping_mul(0x517c_c1b7_2722_0a95));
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
                    |c| include_global_topo(c.elevation_m, g_lod),
                    |c| {
                        let major = (c.elevation_m.round() as i32).rem_euclid(major_step) == 0;
                        (if major { major_col } else { minor_col }, major)
                    },
                ) {
                    line_batches.push(batch);
                }
            }

            for tile in &local_srtm_tiles {
                let zb = tile.id.zoom_bucket;
                let tag = 0x5274_0000_0000_u64
                    ^ (((zb as u32) as u64) << 40)
                    ^ (((tile.id.lat_bucket as u32) as u64) << 20)
                    ^ ((tile.id.lon_bucket as u32) as u64);
                let major_step = bucket_major_step_m(zb);
                let min_chord = bucket_min_chord_deg(zb);
                let tile_alpha = if zb == REGIONAL_BUCKET { 0.78 } else { 0.92 };
                let bucket_pal_key =
                    pal_key ^ (((zb as u32) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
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
        let target_bucket = super::srtm_focus_cache::zoom_bucket_for_zoom(render_zoom);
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
    let mut best_bucket = i32::MIN;
    let mut max_elev: Option<f32> = None;
    for (&(b, zb, _, _), tile) in &pyr.tiles {
        if b != body_key || zb < best_bucket {
            continue;
        }
        if let Some(tb) = tile.bounds
            && !bounds_intersect(tb, query)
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

    #[test]
    fn contour_pyramid_retains_loaded_tiles_across_zoom_in_and_out_until_replaced() {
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
}
