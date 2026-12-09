//! Project Fused Void & Deflection Index (VDI) imagery in Unified, Globe, and Local views.
use super::super::{globe_scene::GlobeLayout, local_terrain_scene::LocalLayout};
use super::{
    LoadedImage, Scene,
    grid::{Filter, Window},
    texture,
};
use crate::model::{GeoPoint, GlobeViewState, sar::VdiState};
use std::path::Path;
use std::sync::Arc;

fn apply_opacity(mesh: &mut egui::Mesh, opacity: f32) {
    let alpha = (opacity.clamp(0.05, 1.0) * 255.0).round() as u8;
    if alpha == 255 {
        return;
    }
    let tint = egui::Color32::from_rgba_unmultiplied(255, 255, 255, alpha);
    for v in &mut mesh.vertices {
        v.color = tint;
    }
}

fn filter_from(state: &VdiState) -> Filter {
    Filter::new(
        state.polarity,
        state.min_sigma,
        state.min_concordance,
        state.min_modalities,
    )
}

pub(in super::super) fn draw_unified(
    painter: &egui::Painter,
    proj: &super::super::projection::MapProjection,
    root: Option<&Path>,
    state: &VdiState,
) {
    let filter = filter_from(state);
    let mut painted_detail = false;
    if let Some(vis) = proj.visible_bounds() {
        let span_lon = (vis[2] - vis[0]).abs() as f32;
        let span_lat = (vis[3] - vis[1]).abs() as f32;
        if span_lon <= 32.0 && span_lat <= 26.0 {
            let pad_lon = (span_lon * 0.12).clamp(0.25, 2.0);
            let pad_lat = (span_lat * 0.12).clamp(0.25, 2.0);
            if let Some(win) = Window::from_bounds(
                vis[0] as f32 - pad_lon,
                vis[1] as f32 - pad_lat,
                vis[2] as f32 + pad_lon,
                vis[3] as f32 + pad_lat,
            ) && let Some(detail) =
                texture(painter.ctx(), root, filter, Some(win), Scene::Detail)
                && let Ok(loaded) = detail.as_ref()
                && let Some(loaded_win) = loaded.window
            {
                if loaded.tiles_used > 0 {
                    let mut mesh = super::super::raster_mesh::unified(
                        proj,
                        loaded.texture.id(),
                        loaded_win.bounds(),
                    );
                    if !mesh.vertices.is_empty() {
                        apply_opacity(&mut mesh, state.opacity);
                        painter.add(egui::Shape::mesh(Arc::new(mesh)));
                    }
                }
                painted_detail = true;
            }
        }
    }

    if !painted_detail
        && let Some(ov) = texture(painter.ctx(), root, filter, None, Scene::Overview)
        && let Ok(loaded) = ov.as_ref()
    {
        let mut mesh = super::super::raster_mesh::unified(
            proj,
            loaded.texture.id(),
            [-180.0, -90.0, 180.0, 90.0],
        );
        if !mesh.vertices.is_empty() {
            apply_opacity(&mut mesh, state.opacity);
            painter.add(egui::Shape::mesh(Arc::new(mesh)));
        }
    }
}

pub(in super::super) fn draw_globe(
    painter: &egui::Painter,
    rect: egui::Rect,
    layout: &GlobeLayout,
    view: &GlobeViewState,
    root: Option<&Path>,
    state: &VdiState,
) {
    let filter = filter_from(state);
    let mut painted_detail = false;
    if let Some(bounds) = super::super::atlas_viewport::globe_bounds(rect, layout, view) {
        let span_lon = (bounds[2] - bounds[0]).abs();
        let span_lat = (bounds[3] - bounds[1]).abs();
        if span_lon <= 32.0
            && span_lat <= 26.0
            && let Some(win) = Window::from_bounds(bounds[0], bounds[1], bounds[2], bounds[3])
            && let Some(detail) = texture(painter.ctx(), root, filter, Some(win), Scene::Detail)
            && let Ok(loaded) = detail.as_ref()
        {
            if loaded.tiles_used > 0 {
                paint_globe(painter, layout, view, loaded, state.opacity);
            }
            painted_detail = true;
        }
    }
    if !painted_detail
        && let Some(ov) = texture(painter.ctx(), root, filter, None, Scene::Overview)
        && let Ok(loaded) = ov.as_ref()
    {
        paint_globe(painter, layout, view, loaded, state.opacity);
    }
}

fn paint_globe(
    painter: &egui::Painter,
    layout: &GlobeLayout,
    view: &GlobeViewState,
    image: &LoadedImage,
    opacity: f32,
) {
    let mut mesh = super::super::raster_mesh::globe(
        layout,
        view,
        image.texture.id(),
        image
            .window
            .map_or([-180.0, -90.0, 180.0, 90.0], |w| w.bounds()),
        image.window.is_some(),
    );
    if !mesh.vertices.is_empty() {
        apply_opacity(&mut mesh, opacity);
        painter.add(egui::Shape::mesh(Arc::new(mesh)));
    }
}

pub(in super::super) fn draw_local(
    painter: &egui::Painter,
    layout: &LocalLayout,
    view: &GlobeViewState,
    root: Option<&Path>,
    state: &VdiState,
    focus: GeoPoint,
    half: f32,
) {
    let Some(win) = Window::around(focus.lat, focus.lon, half) else {
        return;
    };
    let Some(image) = texture(painter.ctx(), root, filter_from(state), Some(win), Scene::Local) else {
        return;
    };
    let Ok(loaded) = image.as_ref() else {
        return;
    };
    if loaded.tiles_used == 0 {
        return;
    }
    let Some(loaded_win) = loaded.window else {
        return;
    };
    let mut mesh = super::super::raster_mesh::local(
        layout,
        view,
        loaded.texture.id(),
        loaded_win.bounds(),
        focus,
        half,
        painter.clip_rect(),
    );
    apply_opacity(&mut mesh, state.opacity);
    painter.add(egui::Shape::mesh(mesh));
}
