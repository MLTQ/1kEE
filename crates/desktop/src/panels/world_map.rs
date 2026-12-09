mod admin_layer;
mod admin_source;
mod admin_globe;
mod admin_globe_pass;
mod admin_geometry;
mod admin_render;
mod admin_controls;
pub(crate) use admin_controls::controls as admin_controls;
mod building_layer;
mod camera;
pub(crate) mod projection;
pub(crate) mod unified_globe_pass;
pub(crate) mod unified_line_pass;
mod unified_scene;
pub(crate) mod unified_scene_target;
pub(crate) mod unified_terrain_pass;
pub(crate) mod point_cloud_layer;
pub(crate) mod point_cloud_pass;
pub(crate) mod cell_loader;
mod fire_layer;
mod infra_layer;
mod pipeline_layer;
mod pipeline_capacity;
mod platform_layer;
pub(crate) use platform_layer::controls as platform_controls;
mod pipeline_globe;
mod pipeline_pick;
mod infrastructure_hover;
pub(crate) use pipeline_layer::controls as pipeline_controls;
mod power_layer;
pub(crate) mod contour_asset;
mod contour_labels;
pub(crate) mod contour_pass;
pub(crate) mod poster_export;
pub(crate) mod viewshed;
pub(crate) mod gebco_depth_fill;
pub(crate) mod globe_pass;
mod gpu_color;
pub(crate) mod local_contour_pass;
#[path = "world_map/globe_scene/mod.rs"]
mod globe_scene;
pub(crate) use globe_scene::{live_station_controls, seismic_controls};
#[cfg(test)]
pub(crate) use globe_scene::draw_seismic_and_stations_unified as draw_recap_seismic_test;
pub(crate) mod global_loading;
mod graticule;
mod layer_import;
mod local_terrain_scene;
mod map_detail_panels;
mod map_tooltips;
mod event_labels;
mod marker_style;
mod road_layer;
#[path = "world_map/srtm_focus_cache/mod.rs"]
pub(crate) mod srtm_focus_cache;
mod srtm_stream;
mod stellar_layer;
mod terrain_field;
mod terrain_raster;
pub(crate) mod target_pass;
pub(crate) mod lidar_coverage;
mod target_view;
pub(crate) mod layer_snapshot;
mod swot_layer;
mod raster_mesh;
pub(crate) mod satellite_layer;
pub(crate) mod global_weather;
mod atlas_image;
pub(crate) use atlas_image::elevation_color;
mod atlas_relief;
pub(super) use atlas_relief::clear as invalidate_atlas_regions;
mod atlas_globe_tiles;
mod atlas_viewport;
mod atlas_source;
mod atlas_surface;
mod atlas_forest;
mod gravity_layer;
mod insar_layer;
mod sar_layer;
mod vdi_layer;
pub(crate) use gravity_layer::controls as gravity_controls;
pub(crate) use insar_layer::controls as insar_controls;
pub(crate) use sar_layer::controls as sar_controls;
pub(crate) use swot_layer::controls as swot_controls;
pub(crate) use vdi_layer::controls as vdi_controls;
mod line_upload;
mod tree_layer;
mod tree_geometry;
mod water_layer;
mod waterway_layer;

use crate::arcgis_source;
use crate::flight_tracks;
use crate::model::AppModel;
use crate::moving_tracks;
use crate::osm_ingest;
use crate::theme;

pub(crate) fn invalidate_water_cache_pub() {
    local_terrain_scene::invalidate_water_cache();
}

pub(crate) use camera::remote_navigation;

pub fn render_world_map(ui: &mut egui::Ui, model: &mut AppModel) -> egui::Rect {
    let panel_frame = if model.obs_view {
        egui::Frame::new().fill(theme::canvas_background())
    } else {
        egui::Frame::new()
            .fill(theme::section_background())
            .corner_radius(12.0)
            .inner_margin(egui::Margin::same(14))
    };

    panel_frame.show(ui, |ui| {
        if model.event_follow.moving() || model.globe_view.auto_spin || model.globe_view.meander_mode {
            ui.ctx().request_repaint();
        } else if (model.show_coastlines
                && contour_asset::global_coastlines_pending(model.selected_root.as_deref()))
            || ((model.show_major_roads || model.show_minor_roads || model.show_water)
                && osm_ingest::has_active_jobs(model.selected_root.as_deref()))
            || local_terrain_scene::road_cache_building()
            || local_terrain_scene::water_cache_building()
        {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(180));
        }

        poll_map_sources(ui, model);

        if !model.obs_view {
            super::map_rail::render(ui, model);
            ui.add_space(8.0);
        }
        let close_detail = model.globe_view.range_m <= 1_800_000.0;
        layer_import::ensure_visible_road_layers(model, close_detail);
        layer_import::ensure_visible_water_layers(model, close_detail);

        let show_footer = !model.obs_view && (close_detail || model.show_contours || model.map_theme == theme::MapTheme::Atlas);
        let footer_height = if show_footer { 46.0 } else { 0.0 };
        let desired = egui::vec2(
            ui.available_width().max(if model.obs_view { 1.0 } else { 480.0 }),
            (ui.available_height() - footer_height).max(if model.obs_view { 1.0 } else { 360.0 }),
        );
        let (response, painter) = ui.allocate_painter(desired, egui::Sense::click_and_drag());
        let rect = response.rect;

        if camera::manual_input(ui.ctx(), &response, true) {
            model.stop_event_follow();
        }
        if !model.event_follow.enabled() {
            camera::apply_unified_interaction(
                ui.ctx(),
                &response,
                &mut model.globe_view,
                model.active_body,
            );
        }
        infrastructure_hover::begin(
            response
                .hover_pos()
                .filter(|_| !response.dragged() && !model.obs_view && !model.event_follow.enabled()),
        );
        if !(model.map_theme == theme::MapTheme::Atlas
            && model.active_body == crate::model::ActiveBody::Earth
            && model.show_trees)
        {
            atlas_forest::suspend();
        }
        painter.add(atlas_surface::visibility_callback(rect));
        let scene = unified_scene::paint(
            &painter,
            rect,
            model,
            ui.ctx().input(|input| input.time),
        );

        if show_footer {
            ui.add_space(6.0);
            draw_local_footer(ui, model, scene.beam_elevation_m);
        }

        if response.clicked() && response.drag_delta().length_sq() < 4.0 {
            if let Some(pointer) = response.interact_pointer_pos() {
                if let Some((icao24, _)) = scene
                    .flight_markers
                    .iter()
                    .find(|(_, marker)| marker.distance(pointer) <= 11.0)
                {
                    // Toggle selection; trigger metadata fetch on new selection.
                    if model.selected_flight_icao24.as_deref() == Some(icao24.as_str()) {
                        model.selected_flight_icao24 = None;
                    } else {
                        flight_tracks::request_metadata(icao24, ui.ctx().clone());
                        model.selected_flight_icao24 = Some(icao24.clone());
                    }
                } else if let Some((mmsi, _)) = scene
                    .ship_markers
                    .iter()
                    .find(|(_, marker)| marker.distance(pointer) <= 11.0)
                {
                    // Toggle selection: clicking the same ship deselects it.
                    if model.selected_track_mmsi == Some(*mmsi) {
                        model.selected_track_mmsi = None;
                    } else {
                        model.selected_track_mmsi = Some(*mmsi);
                    }
                } else if let Some(marker) = marker_style::pick(&scene.camera_markers, pointer) {
                    model.open_camera_feed(&marker.id);
                } else if let Some(marker) = marker_style::pick(&scene.event_markers, pointer) {
                    model.select_event(&marker.id);
                } else if let Some(marker) = crate::transit::pick(&scene.transit_markers, pointer) {
                    model.transit.select(marker);
                } else if let Some((src_url, obj_id, _)) = scene
                    .arcgis_feature_markers
                    .iter()
                    .find(|(_, _, marker_pos)| marker_pos.distance(pointer) <= 10.0)
                {
                    let key = (src_url.clone(), *obj_id);
                    if model.selected_arcgis_feature.as_ref() == Some(&key) {
                        model.selected_arcgis_feature = None;
                    } else {
                        model.selected_arcgis_feature = Some(key);
                    }
                }
                // Landing points last: their dots sit under cables and are the
                // least specific target, so any other marker wins a tie.
                else if let Some(&(index, _)) = scene
                    .landing_point_markers
                    .iter()
                    .find(|(_, marker)| marker.distance(pointer) <= 9.0)
                {
                    model.selected_landing_point =
                        (model.selected_landing_point != Some(index)).then_some(index);
                } else {
                    crate::buildout::markers::pick(&mut model.buildout, &scene.buildout_markers, pointer);
                }
            }
        }

        draw_event_follow_overlay(&painter, rect, model, &scene.event_markers);
        draw_narrator_caption(&painter, rect, model);
        if model.active_body == crate::model::ActiveBody::Earth {
            model.global_weather.draw_time(&painter, rect);
        }

        // The chyron and selected card remain in Focus. The app shell owns the
        // open Brief/live camera; other event cards never cover the map.
        if model.obs_view {
            return rect;
        }
        super::render_replay_controls(ui, model);
        if response.hover_pos().is_some_and(|pointer| scene.landing_point_markers.iter().any(|(_, p)| p.distance(pointer) <= 9.0)) {
            infrastructure_hover::prefer_landing();
        }
        if !model.event_follow.enabled() && !infrastructure_hover::show(ui.ctx()) {
            map_tooltips::draw_event_hover_tooltip(ui.ctx(), model, &scene, response.hover_pos());
            map_tooltips::draw_camera_hover_tooltip(ui.ctx(), model, &scene, response.hover_pos());
            map_tooltips::draw_ship_hover_tooltip(ui.ctx(), model, &scene, response.hover_pos());
            map_tooltips::draw_flight_hover_tooltip(ui.ctx(), model, &scene, response.hover_pos());
            map_tooltips::draw_landing_hover_tooltip(ui.ctx(), model, &scene, response.hover_pos());
        }
        crate::transit::detail(ui.ctx(), model);
        map_detail_panels::draw_ship_detail_panel(ui.ctx(), model);
        map_detail_panels::draw_flight_detail_panel(ui.ctx(), model);
        map_detail_panels::draw_landing_detail_panel(ui.ctx(), model);
        draw_arcgis_detail_panel(ui.ctx(), model);
        crate::buildout::view::window(ui.ctx(), &mut model.buildout);
        if let Some(hover) = response.hover_pos() {
            let proj = projection::MapProjection::from_view(
                &model.globe_view,
                model.active_body,
                rect,
                ui.ctx().pixels_per_point(),
            );
            if let Some(geo) = proj.screen_to_geo(hover) {
                draw_globe_coord_overlay(ui.ctx(), geo.to_f32(), rect, model.event_follow.enabled());
            }
        }
        rect
    }).inner
}

fn poll_map_sources(ui: &egui::Ui, model:&mut AppModel) {
    let center = model.globe_view.target_geo().to_f32();
    // Refresh AIS vessel cache across all zoom levels.
    if model.show_ships {
        model.tracks = moving_tracks::poll(
            &model.aisstream_api_key,
            center,
            ui.ctx().clone(),
        );
    }

    // Refresh ADS-B flight cache across all zoom levels.
    if model.show_flights {
        model.flights = flight_tracks::poll(center, ui.ctx().clone());
    }

    if model.active_body == crate::model::ActiveBody::Earth {
        model.transit.poll(ui.ctx());
    }

    // Poll ArcGIS sources (non-blocking)
    {
        let source_refs: Vec<(String, std::collections::HashSet<u32>)> = model
            .arcgis_sources
            .iter()
            .map(|s| (s.url.clone(), s.enabled_layer_ids.clone()))
            .collect();
        model.arcgis_features = arcgis_source::poll(&source_refs, ui.ctx().clone());
    }

    // Trigger background SLDEM preview + contour builds when Moon Mode is active.
    if model.active_body == crate::model::ActiveBody::Moon {
        srtm_focus_cache::ensure_lunar_preview(model.selected_root.as_deref());
        if srtm_focus_cache::is_lunar_preview_building()
            || srtm_focus_cache::is_lunar_contour_building()
        {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(250));
        }
    }
    // Keep repainting while Mars contour tiles are being built.
    if model.active_body == crate::model::ActiveBody::Mars
        && srtm_focus_cache::is_mars_contour_building()
    {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(250));
    }

}

mod vr_map;
pub(crate) use vr_map::paint as paint_vr;
pub(crate) use local_terrain_scene::visual_half_extent_for_zoom as vr_local_extent;

fn draw_event_follow_overlay(
    painter: &egui::Painter,
    rect: egui::Rect,
    model: &AppModel,
    markers: &[marker_style::MapMarker],
) {
    if !model.event_follow.enabled() {
        super::event_chyron::clear(painter.ctx());
        return;
    }
    if let Some(recap) = &model.follow_recaps.active {
        super::event_chyron::clear(painter.ctx());
        super::event_chyron::draw_recap(painter, rect, &recap.replay);
        super::follow_recap::draw(
            painter,
            rect,
            recap,
            model.global_weather.has_active_playback(),
        );
        return;
    }
    let chyron = super::event_chyron::draw(
        painter,
        rect,
        model.map_events(),
        model.selected_event_id.as_deref(),
        markers.iter().filter(|marker| rect.contains(marker.base)).map(|marker| marker.id.as_str()),
    );
    let card_viewport = chyron.map_or(rect, |chyron| egui::Rect::from_min_max(
        rect.min, egui::pos2(rect.right(), chyron.top() - super::event_chyron::COORDINATE_FOOTER_HEIGHT - 8.0),
    ));
    let opacity = model.event_follow.event_label_opacity(painter.ctx().input(|input| input.time));
    let selected = model.selected_event_id.as_deref().filter(|_| model.factal_brief_open);
    event_labels::draw(
        painter,
        card_viewport,
        model.map_events(),
        markers,
        opacity,
        selected,
    );
}

fn draw_narrator_caption(painter: &egui::Painter, rect: egui::Rect, model: &AppModel) {
    let Some((source, text)) = model.active_narrator_caption.as_ref() else {
        return;
    };
    let max_w = (rect.width() - 64.0).clamp(220.0, 680.0);
    let label = format!("{source} · {text}");
    let galley = painter.layout(
        label,
        egui::FontId::proportional(13.0),
        egui::Color32::from_rgb(236, 248, 248),
        max_w,
    );
    let pad = egui::vec2(14.0, 8.0);
    let size = galley.size() + pad * 2.0;
    let min = egui::pos2(rect.center().x - size.x * 0.5, rect.bottom() - size.y - 78.0);
    let pill = egui::Rect::from_min_size(min, size);
    painter.rect(
        pill,
        10.0,
        theme::panel_fill(236),
        egui::Stroke::new(1.2, theme::topo_color().gamma_multiply(0.85)),
        egui::StrokeKind::Inside,
    );
    painter.galley(min + pad, galley, egui::Color32::WHITE);
}

fn draw_local_footer(ui: &mut egui::Ui, model: &mut AppModel, beam_elevation_m: Option<f32>) {
    egui::Frame::new()
        .fill(theme::panel_fill(216))
        .stroke(egui::Stroke::new(1.0, theme::panel_stroke()))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(theme::topo_color(), "LAYER SPREAD");
                ui.add_sized(
                    [220.0, 18.0],
                    egui::Slider::new(&mut model.globe_view.local_layer_spread, 0.15..=100.0)
                        .text("Compress / expand")
                        .show_value(true),
                );

                ui.separator();

                // Beam toggle + elevation readout
                ui.checkbox(&mut model.show_beam, "BEAM");
                if let Some(elev) = beam_elevation_m {
                    let cherry = egui::Color32::from_rgb(210, 18, 50);
                    let elev_ft = elev * 3.280_84;
                    ui.colored_label(cherry, format!("{:.0} m / {:.0} ft", elev, elev_ft));
                }

                ui.separator();
                ui.colored_label(theme::chrome_hot_color(), "MAJOR CONTOURS");
                ui.label("(50m)");

                ui.separator();
                ui.colored_label(theme::topo_color(), "MINOR CONTOURS");
                ui.label("terrain grid");

                if model.show_coastlines {
                    ui.separator();
                    ui.colored_label(theme::contour_color(), "COASTLINE");
                    ui.label("outline");
                }

                ui.separator();
                ui.colored_label(theme::road_major_color(), "━");
                ui.label("MAJOR ROADS");
                ui.label("primary network");

                ui.separator();
                ui.colored_label(theme::road_minor_color(), "─");
                ui.label("MINOR ROADS");
                ui.label("secondary network");

                if model.show_water {
                    ui.separator();
                    ui.colored_label(theme::water_color(), "WATER");
                    ui.label("hydrology");
                }

                if local_terrain_scene::is_active(model) {
                    ui.separator();
                    ui.label(format!("Terrain zoom {:.1}x", model.globe_view.local_zoom));
                }

            });
        });
}

fn draw_globe_coord_overlay(ctx: &egui::Context, geo: crate::model::GeoPoint, rect: egui::Rect, following: bool) {
    let ns = if geo.lat >= 0.0 { 'N' } else { 'S' };
    let ew = if geo.lon >= 0.0 { 'E' } else { 'W' };
    let text = format!("{:.4}°{}  {:.4}°{}", geo.lat.abs(), ns, geo.lon.abs(), ew);
    let bottom_offset = if following { super::event_chyron::HEIGHT + 4.0 } else { 4.0 };
    egui::Area::new("globe_coord_overlay".into())
        .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -bottom_offset))
        .constrain_to(rect)
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(theme::panel_fill(200))
                .corner_radius(5.0)
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.add(egui::Label::new(
                        egui::RichText::new(text).monospace().small().color(theme::contour_color()),
                    ).wrap_mode(egui::TextWrapMode::Extend));
                });
        });
}

fn draw_arcgis_detail_panel(ctx: &egui::Context, model: &mut AppModel) {
    let Some((ref src_url, obj_id)) = model.selected_arcgis_feature.clone() else {
        return;
    };
    let Some(feat) = model
        .arcgis_features
        .iter()
        .find(|f| f.source_url == *src_url && f.object_id == obj_id)
        .cloned()
    else {
        return;
    };

    let col = arcgis_source::feature_color(&feat);

    // Get source/layer name for the title
    let snap = arcgis_source::source_snapshot(&feat.source_url);
    let source_name = snap
        .as_ref()
        .map(|s| s.display_name.as_str())
        .unwrap_or("ArcGIS Feature");
    let layer_name = snap
        .as_ref()
        .and_then(|s| s.layers.as_ref())
        .and_then(|ls| ls.iter().find(|l| l.id == feat.layer_id))
        .map(|l| l.name.as_str())
        .unwrap_or("")
        .to_owned();

    let mut open = true;
    egui::Window::new("Feature Detail")
        .id("arcgis_detail_panel".into())
        .open(&mut open)
        .resizable(true)
        .min_width(280.0)
        .frame(egui::Frame::window(&ctx.style()).stroke(egui::Stroke::new(1.5, col)))
        .show(ctx, |ui| {
            ui.colored_label(col, source_name);
            if !layer_name.is_empty() {
                ui.small(&layer_name);
            }
            ui.separator();

            if let Some(ms) = feat.date_ms {
                ui.horizontal(|ui| {
                    ui.strong("Date:");
                    ui.label(arcgis_source::format_date(ms));
                });
            }

            let ns = if feat.location.lat >= 0.0 { 'N' } else { 'S' };
            let ew = if feat.location.lon >= 0.0 { 'E' } else { 'W' };
            ui.horizontal(|ui| {
                ui.strong("Location:");
                ui.label(
                    egui::RichText::new(format!(
                        "{:.4}°{}  {:.4}°{}",
                        feat.location.lat.abs(),
                        ns,
                        feat.location.lon.abs(),
                        ew,
                    ))
                    .monospace()
                    .small(),
                );
            });

            ui.add_space(4.0);

            // All attributes as key-value pairs
            egui::ScrollArea::vertical()
                .max_height(320.0)
                .show(ui, |ui| {
                    egui::Grid::new("arcgis_attr_grid")
                        .num_columns(2)
                        .striped(true)
                        .show(ui, |ui| {
                            for (key, val) in &feat.attributes {
                                // Skip date fields already shown above
                                if key.eq_ignore_ascii_case("Date")
                                    || key.eq_ignore_ascii_case("date")
                                {
                                    continue;
                                }
                                ui.strong(key);
                                ui.label(val);
                                ui.end_row();
                            }
                        });
                });
        });
    if !open {
        model.selected_arcgis_feature = None;
    }
}

#[cfg(test)]
#[path = "world_map/event_overlay_tests.rs"]
mod event_overlay_tests;
