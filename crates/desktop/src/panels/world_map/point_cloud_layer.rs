//! Fused highest-density LiDAR point cloud sidebar layer.
//!
//! Replaces modal Target mode with an always-available sidebar layer that
//! progressively streams coverage-first merged USGS EPT + OpenTopography bulk
//! LAS/LAZ surveys directly onto the unified continuous 3D map (default point
//! size `1` px).

use super::point_cloud_pass::{PointCloudCallback, RtcPointBatch, RtcPointVertex};
use super::projection::{MapProjection, ecef_to_tile_local, geo_to_ecef};
use crate::model::{ActiveBody, AppModel};
use crate::target_mode::{heatmap::HeightRange, project};
use lidar_pipeline::{
    ept::point_cloud::{self, Event},
    region::Area,
};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicU64, Ordering},
    mpsc,
};

/// Default point size requested by operator: crisp 1-pixel points.
pub const DEFAULT_POINT_SIZE_PX: f32 = 1.0;

#[derive(Clone, Debug)]
pub struct PointCloudLayerState {
    pub enabled: bool,
    pub point_size_px: f32,
    /// 0 = Class, 1 = Height, 2 = RGB (default, fallback Class), 3 = Intensity, 4 = Elevation Heatmap
    pub color_mode: u32,
    pub class_mask: u32,
    pub budget_millions: usize,
}

impl Default for PointCloudLayerState {
    fn default() -> Self {
        Self {
            enabled: false,
            point_size_px: DEFAULT_POINT_SIZE_PX,
            color_mode: 2,
            class_mask: !0u32,
            budget_millions: 8,
        }
    }
}

impl PointCloudLayerState {
    pub fn status_summary(&self) -> String {
        if !self.enabled {
            return "Off".into();
        }
        runtime()
            .lock()
            .map(|rt| {
                if rt.status.is_empty() {
                    if rt.point_count > 0 {
                        format!("{:.1}M pts", rt.point_count as f64 / 1e6)
                    } else {
                        "Streaming".into()
                    }
                } else {
                    rt.status.clone()
                }
            })
            .unwrap_or_else(|_| "Ready".into())
    }

    pub fn loaded_point_count(&self) -> usize {
        runtime().lock().map(|rt| rt.point_count).unwrap_or(0)
    }
}

enum WorkerMsg {
    Progress(String),
    Batch(RtcPointBatch, HeightRange),
    Done(Result<String, String>),
}

struct StreamRuntime {
    loaded_bounds: Option<[f64; 4]>,
    loaded_budget: usize,
    loaded_root: Option<PathBuf>,
    batches: Vec<RtcPointBatch>,
    stale_batches: Vec<RtcPointBatch>,
    point_count: usize,
    elev_range: HeightRange,
    stale_elev_range: HeightRange,
    status: String,
    rx: Option<mpsc::Receiver<WorkerMsg>>,
    _cancel: Option<tempfile::NamedTempFile>,
    generation: u64,
}

impl Default for StreamRuntime {
    fn default() -> Self {
        Self {
            loaded_bounds: None,
            loaded_budget: 0,
            loaded_root: None,
            batches: Vec::new(),
            stale_batches: Vec::new(),
            point_count: 0,
            elev_range: HeightRange::EMPTY,
            stale_elev_range: HeightRange::EMPTY,
            status: String::new(),
            rx: None,
            _cancel: None,
            generation: 0,
        }
    }
}

fn runtime() -> &'static Mutex<StreamRuntime> {
    static RT: OnceLock<Mutex<StreamRuntime>> = OnceLock::new();
    RT.get_or_init(|| Mutex::new(StreamRuntime::default()))
}

fn next_batch_id() -> u64 {
    static ID: AtomicU64 = AtomicU64::new(1);
    ID.fetch_add(1, Ordering::Relaxed)
}

pub fn clear() {
    if let Ok(mut rt) = runtime().lock() {
        rt.loaded_bounds = None;
        rt.batches.clear();
        rt.stale_batches.clear();
        rt.point_count = 0;
        rt.elev_range = HeightRange::EMPTY;
        rt.stale_elev_range = HeightRange::EMPTY;
        rt.status.clear();
        rt.rx = None;
        rt._cancel = None;
        rt.generation = rt.generation.wrapping_add(1);
    }
}

/// Sidebar layer toggle and compact controls for `layer_drawer.rs`.
pub(crate) fn controls(ui: &mut egui::Ui, model: &mut AppModel) {
    let available = model.active_body == ActiveBody::Earth;
    let resp = ui.add_enabled(
        available,
        egui::Checkbox::new(&mut model.point_cloud.enabled, "LiDAR Point Cloud (Fused)"),
    );
    resp.on_hover_text(
        "Streams fused highest-density USGS EPT & OpenTopography point clouds directly on the 3D map (default 1 px points).",
    );
    if !model.point_cloud.enabled || !available {
        return;
    }

    ui.indent("lidar_point_cloud_controls", |ui| {
        ui.horizontal(|ui| {
            ui.label("Point size");
            ui.add(
                egui::Slider::new(&mut model.point_cloud.point_size_px, 1.0..=6.0)
                    .step_by(0.5)
                    .suffix(" px"),
            );
        });
        ui.horizontal(|ui| {
            ui.label("Color");
            egui::ComboBox::from_id_salt("pc_color_mode")
                .selected_text(match model.point_cloud.color_mode {
                    0 => "Class",
                    1 => "Height",
                    2 => "RGB / Class",
                    3 => "Intensity",
                    _ => "Heatmap",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut model.point_cloud.color_mode, 2, "RGB / Class");
                    ui.selectable_value(&mut model.point_cloud.color_mode, 4, "Heatmap");
                    ui.selectable_value(&mut model.point_cloud.color_mode, 0, "Class");
                    ui.selectable_value(&mut model.point_cloud.color_mode, 1, "Height");
                    ui.selectable_value(&mut model.point_cloud.color_mode, 3, "Intensity");
                });
        });
        ui.horizontal(|ui| {
            ui.label("Budget");
            ui.add(
                egui::Slider::new(&mut model.point_cloud.budget_millions, 1..=16)
                    .suffix("M pts"),
            );
        });
        ui.horizontal_wrapped(|ui| {
            for (bit, label) in [(2u32, "Ground"), (3, "Veg"), (6, "Bldg"), (9, "Water")] {
                let mask = if bit == 3 {
                    (1 << 3) | (1 << 4) | (1 << 5)
                } else {
                    1 << bit
                };
                let mut on = (model.point_cloud.class_mask & mask) != 0;
                if ui.checkbox(&mut on, label).changed() {
                    if on {
                        model.point_cloud.class_mask |= mask;
                    } else {
                        model.point_cloud.class_mask &= !mask;
                    }
                }
            }
        });
        if let Ok(rt) = runtime().try_lock() {
            if !rt.status.is_empty() {
                ui.small(&rt.status);
            }
            if rt.point_count > 0 && ui.small_button("Reload area").clicked() {
                drop(rt);
                clear();
            }
        }
    });
}

/// Target chunk size when coalescing small EPT octree nodes into GPU batches.
/// Even at max budget (16M points), this yields ~122 batches — well below
/// `MAX_BATCHES_PER_FRAME` with minimal draw calls and zero dropped patches.
const TARGET_BATCH_POINTS: usize = 131_072;

/// Camera-angle-independent ground footprint around `proj.target_geo`.
///
/// Using `hypot(half_w_m, half_h_m)` around `target_geo` instead of raycasting
/// `visible_bounds()` makes the query bounds completely invariant to camera
/// heading (Ctrl+drag orbit) and tilt (pitch):
/// - Rotating or tilting the camera NEVER triggers reloads or unloads patches.
/// - `area.center()` always stays directly under the camera (`target_geo`) so
///   surveys beneath the camera are always ranked and loaded first rather than
///   drifting out to the horizon on oblique views.
/// - Still spans the full rectangular viewport at every heading angle with no
///   circular clip and no artificial radius cap.
fn target_ground_bounds(proj: &MapProjection) -> [f64; 4] {
    let diag_m = proj.half_w_m.hypot(proj.half_h_m);
    let half_lat_deg = (diag_m / 111_320.0).clamp(1e-4, 85.0);
    let cos_lat = proj.target_geo.lat.to_radians().cos().abs().max(0.05);
    let half_lon_deg = (half_lat_deg / cos_lat).clamp(1e-4, 179.0);
    [
        (proj.target_geo.lon - half_lon_deg).clamp(-180.0, 180.0),
        (proj.target_geo.lat - half_lat_deg).clamp(-88.5, 88.5),
        (proj.target_geo.lon + half_lon_deg).clamp(-180.0, 180.0),
        (proj.target_geo.lat + half_lat_deg).clamp(-88.5, 88.5),
    ]
}

fn pad_viewport_bounds(vis: [f64; 4]) -> [f64; 4] {
    let span_lon = (vis[2] - vis[0]).max(1e-5);
    let span_lat = (vis[3] - vis[1]).max(1e-5);
    let pad_lon = span_lon * 0.18;
    let pad_lat = span_lat * 0.18;
    [
        (vis[0] - pad_lon).clamp(-180.0, 180.0),
        (vis[1] - pad_lat).clamp(-88.5, 88.5),
        (vis[2] + pad_lon).clamp(-180.0, 180.0),
        (vis[3] + pad_lat).clamp(-88.5, 88.5),
    ]
}

fn bounds_cover_view(loaded: [f64; 4], vis: [f64; 4]) -> bool {
    let l_span_lon = (loaded[2] - loaded[0]).max(1e-6);
    let l_span_lat = (loaded[3] - loaded[1]).max(1e-6);
    let v_span_lon = (vis[2] - vis[0]).max(1e-6);
    let v_span_lat = (vis[3] - vis[1]).max(1e-6);
    // Keep loaded points while the viewport stays inside the loaded box and
    // hasn't zoomed >2.5x closer (at which point denser EPT levels refine).
    vis[0] >= loaded[0]
        && vis[2] <= loaded[2]
        && vis[1] >= loaded[1]
        && vis[3] <= loaded[3]
        && l_span_lon <= v_span_lon * 2.5
        && l_span_lat <= v_span_lat * 2.5
}

fn point_to_rtc(p: &point_cloud::Point, origin_ecef: glam::DVec3, radius_m: f64) -> RtcPointVertex {
    let sea_ecef = geo_to_ecef(p.lon_lat[1], p.lon_lat[0], 0.0, radius_m);
    let local = ecef_to_tile_local(sea_ecef, origin_ecef);
    let mut color = match p.classification {
        2 => [180, 154, 114, 255],
        3..=5 => [76, 181, 133, 255],
        6 => [220, 168, 105, 255],
        9 => [75, 163, 219, 255],
        _ => [111, 198, 213, 255],
    };
    if let Some(rgb) = p.rgb {
        color = [
            (rgb[0] >> 8) as u8,
            (rgb[1] >> 8) as u8,
            (rgb[2] >> 8) as u8,
            255,
        ];
    }
    let packed = u32::from(p.classification)
        | (u32::from(p.intensity) << 8)
        | (u32::from(p.return_number.min(15)) << 24)
        | if p.rgb.is_some() { 1 << 31 } else { 0 };
    RtcPointVertex {
        local_elev: [local.x, local.y, local.z, p.source_xyz[2] as f32],
        color,
        packed,
    }
}

/// Poll active fused LiDAR point-cloud worker, trigger viewport-driven loads when
/// zoomed in, and submit `PointCloudCallback` into `UnifiedSceneTarget`.
pub(super) fn draw_unified(
    painter: &egui::Painter,
    proj: &MapProjection,
    model: &AppModel,
) {
    if !model.point_cloud.enabled || model.active_body != ActiveBody::Earth {
        return;
    }

    let Ok(mut rt) = runtime().lock() else {
        return;
    };

    // 1. Drain incoming batches from background worker
    for _ in 0..8 {
        let msg = rt.rx.as_ref().map(|rx| rx.try_recv());
        match msg {
            Some(Ok(WorkerMsg::Progress(text))) => rt.status = text,
            Some(Ok(WorkerMsg::Batch(batch, range))) => {
                rt.point_count += batch.points.len();
                rt.elev_range = rt.elev_range.union(range);
                rt.batches.push(batch);
                rt.status = format!("Streaming · {} points", rt.point_count);
            }
            Some(Ok(WorkerMsg::Done(res))) => {
                if !rt.batches.is_empty() {
                    rt.stale_batches.clear();
                    rt.stale_elev_range = HeightRange::EMPTY;
                }
                rt.status = match res {
                    Ok(summary) => summary,
                    Err(err) => err,
                };
                rt.rx = None;
                rt._cancel = None;
                break;
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                if !rt.batches.is_empty() {
                    rt.stale_batches.clear();
                    rt.stale_elev_range = HeightRange::EMPTY;
                }
                rt.rx = None;
                rt._cancel = None;
                break;
            }
            _ => break,
        }
    }

    // 2. Stream full camera-angle-independent ground footprint around `target_geo`
    //    (no circular radius cap, invariant to Ctrl+drag heading and tilt).
    let root = model.selected_root.clone();
    let vis = target_ground_bounds(proj);
    let budget_pts = model.point_cloud.budget_millions.clamp(1, 16) * 1_000_000;
    let needs_load = rt.loaded_root != root
        || rt.loaded_budget != budget_pts
        || rt
            .loaded_bounds
            .is_none_or(|b| !bounds_cover_view(b, vis));

    if needs_load {
        let padded = pad_viewport_bounds(vis);
        let area = Area::Bounds(padded);
        let catalog = crate::lidar_catalog::db_path(
            crate::settings_store::configured_data_root()
                .as_ref()
                .and_then(|p| p.to_str()),
            root.as_deref(),
        );
        // Preserve already-loaded points on screen until the new stream finishes
        // so panning/zooming never blanks out the area under the camera.
        if !rt.batches.is_empty() {
            rt.stale_batches = std::mem::take(&mut rt.batches);
            rt.stale_elev_range = rt.elev_range;
        }
        rt.point_count = 0;
        rt.elev_range = HeightRange::EMPTY;
        rt.loaded_bounds = Some(padded);
        rt.loaded_budget = budget_pts;
        rt.loaded_root = root;
        rt.status = "Discovering highest-density LiDAR surveys…".into();
        rt.rx = None;
        rt._cancel = None;

        if let Ok(cancel) = tempfile::NamedTempFile::new() {
            let marker = cancel.path().to_owned();
            let ctx = painter.ctx().clone();
            let (tx, rx) = mpsc::sync_channel(8);
            let radius_m = ActiveBody::Earth.radius_m();
            let (center_lon, center_lat) = area.center();
            let origin_ecef = geo_to_ecef(center_lat, center_lon, 0.0, radius_m);

            if std::thread::Builder::new()
                .name("lidar-point-cloud-layer".into())
                .spawn(move || {
                    let mut pending_verts: Vec<RtcPointVertex> = Vec::new();
                    let mut pending_range = HeightRange::EMPTY;
                    let mut emitted_any = false;
                    let mut last_flush = std::time::Instant::now();

                    let flush = |verts: &mut Vec<RtcPointVertex>,
                                 range: &mut HeightRange,
                                 emitted: &mut bool,
                                 last: &mut std::time::Instant|
                     -> Result<(), String> {
                        if verts.is_empty() {
                            return Ok(());
                        }
                        let batch = RtcPointBatch {
                            id: next_batch_id(),
                            origin_ecef,
                            points: Arc::new(std::mem::take(verts)),
                        };
                        let r = std::mem::replace(range, HeightRange::EMPTY);
                        tx.send(WorkerMsg::Batch(batch, r))
                            .map_err(|_| "Layer closed".to_string())?;
                        *emitted = true;
                        *last = std::time::Instant::now();
                        ctx.request_repaint();
                        Ok(())
                    };

                    let result = point_cloud::merge::load(
                        &catalog,
                        area,
                        None, // None = coverage-first multi-survey merge (highest density prioritized)
                        Some(&marker),
                        budget_pts,
                        |crs, pts| project::xy(crs, pts, &marker),
                        |event| {
                            use point_cloud::merge::MergeEvent;
                            match event {
                                MergeEvent::Sources(sources) => {
                                    let _ = tx.send(WorkerMsg::Progress(format!(
                                        "Found {} LiDAR survey(s)…",
                                        sources.len()
                                    )));
                                    ctx.request_repaint();
                                }
                                MergeEvent::Reading { source, refining } => {
                                    let _ = tx.send(WorkerMsg::Progress(format!(
                                        "{} · {}",
                                        if refining { "Refining" } else { "Loading" },
                                        source.name
                                    )));
                                    ctx.request_repaint();
                                }
                                MergeEvent::Data(Event::Header(_)) => {}
                                MergeEvent::Data(Event::Batch { points, .. }) => {
                                    pending_verts.reserve(points.len());
                                    for p in &points {
                                        pending_range.include(p.source_xyz[2] as f32);
                                        pending_verts.push(point_to_rtc(p, origin_ecef, radius_m));
                                    }
                                    let should_flush = pending_verts.len() >= TARGET_BATCH_POINTS
                                        || (!emitted_any && pending_verts.len() >= 4_096)
                                        || (pending_verts.len() >= 16_384
                                            && last_flush.elapsed()
                                                >= std::time::Duration::from_millis(200));
                                    if should_flush {
                                        flush(
                                            &mut pending_verts,
                                            &mut pending_range,
                                            &mut emitted_any,
                                            &mut last_flush,
                                        )?;
                                    }
                                }
                            }
                            Ok(())
                        },
                    );
                    let _ = flush(
                        &mut pending_verts,
                        &mut pending_range,
                        &mut emitted_any,
                        &mut last_flush,
                    );
                    let done = match result {
                        Ok(report) => Ok(format!("{} pts fused", report.total.points)),
                        Err(err) => Err(err),
                    };
                    let _ = tx.send(WorkerMsg::Done(done));
                    ctx.request_repaint();
                })
                .is_ok()
            {
                rt._cancel = Some(cancel);
                rt.rx = Some(rx);
            }
        }
    }

    if rt.rx.is_some() {
        painter
            .ctx()
            .request_repaint_after(std::time::Duration::from_millis(80));
    }

    // 3. Submit resident + retained stale batches into shared Reversed-Z scene target
    if !rt.batches.is_empty() || !rt.stale_batches.is_empty() {
        let mut combined_batches =
            Vec::with_capacity(rt.stale_batches.len() + rt.batches.len());
        combined_batches.extend(rt.stale_batches.iter().cloned());
        combined_batches.extend(rt.batches.iter().cloned());
        let combined_range = rt.stale_elev_range.union(rt.elev_range);
        let elev_range = if combined_range.low <= combined_range.high {
            [combined_range.low, combined_range.high]
        } else {
            [0.0, 100.0]
        };
        painter.add(
            PointCloudCallback {
                proj: *proj,
                batches: combined_batches,
                point_size_px: model.point_cloud.point_size_px,
                class_mask: model.point_cloud.class_mask,
                color_mode: model.point_cloud.color_mode,
                elev_range,
            }
            .into_paint_callback(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_point_cloud_layer_uses_one_pixel_points_and_sidebar_toggle() {
        let state = PointCloudLayerState::default();
        assert!(!state.enabled);
        assert_eq!(state.point_size_px, 1.0);
        assert_eq!(state.color_mode, 2);
        assert_eq!(state.class_mask, !0u32);
        assert_eq!(state.status_summary(), "Off");
    }

    #[test]
    fn viewport_bounds_stream_full_rectangle_with_no_radius_cap() {
        // Wide ~220 km x 110 km rectangular viewport
        let vis = [-123.0, 46.5, -121.0, 47.5];
        let padded = pad_viewport_bounds(vis);
        assert!(padded[0] < vis[0]);
        assert!(padded[1] < vis[1]);
        assert!(padded[2] > vis[2]);
        assert!(padded[3] > vis[3]);
        assert!(bounds_cover_view(padded, vis));

        // Panning past the padded edge triggers reload.
        assert!(!bounds_cover_view(padded, [-122.0, 46.5, -120.0, 47.5]));

        // Zooming in >2.5x triggers higher-density EPT refinement.
        assert!(!bounds_cover_view(padded, [-122.2, 46.9, -121.8, 47.1]));
    }

    #[test]
    fn target_ground_bounds_are_invariant_to_camera_heading_and_tilt() {
        use crate::model::{GeoPoint, GlobeViewState, ProjectionMode};

        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
        let mut base_view = GlobeViewState::from_focus(GeoPoint {
            lat: 35.5,
            lon: -78.8,
        });
        base_view.range_m = 45_000.0;

        for mode in [ProjectionMode::Perspective, ProjectionMode::Orthographic] {
            base_view.projection = mode;
            base_view.heading = 0.0;
            base_view.tilt = 0.0;
            let base_proj = MapProjection::from_view(&base_view, ActiveBody::Earth, rect, 1.0);
            let base_bounds = target_ground_bounds(&base_proj);
            let padded = pad_viewport_bounds(base_bounds);
            let (cx, cy) = Area::Bounds(padded).center();
            assert!((cx - base_view.target_lon).abs() < 1e-6);
            assert!((cy - base_view.target_lat).abs() < 1e-6);

            // Rotating heading 0..360° and tilting 0..75° MUST NOT alter bounds or trigger reload.
            for heading_deg in [0.0_f32, 37.0, 90.0, 145.0, 213.0, 315.0] {
                for tilt_deg in [0.0_f32, 20.0, 45.0, 65.0, 75.0] {
                    let mut view = base_view.clone();
                    view.heading = heading_deg.to_radians();
                    view.tilt = tilt_deg.to_radians();
                    let proj = MapProjection::from_view(&view, ActiveBody::Earth, rect, 1.0);
                    let bounds = target_ground_bounds(&proj);
                    assert_eq!(
                        bounds, base_bounds,
                        "bounds changed on mode={mode:?} heading={heading_deg} tilt={tilt_deg}"
                    );
                    assert!(bounds_cover_view(padded, bounds));
                }
            }
        }
    }
}
