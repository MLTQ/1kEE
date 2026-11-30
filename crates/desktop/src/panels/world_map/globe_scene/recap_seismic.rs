//! Globe overlay for seismic stations and earthquake activation playback
//! during continental 24-hour recaps.

use super::{
    GlobeLayout,
    projection::project_visible_unit_vector,
    seismic::unit_vector,
    station_replay::{caption, phase_color},
};
use crate::model::{ActiveBody, AppModel};
use crate::station_replay::recap::{ACTIVATION_FLASH_WALL_S, ACTIVATION_LINGER_WALL_S};
use egui::{Color32, Painter, Rect, Stroke, Vec2};

const STATION_COLOR: Color32 = Color32::from_rgb(112, 134, 152);
const EPICENTER_COLOR: Color32 = Color32::from_rgb(255, 185, 91);
const NEAREST_RING_COLOR: Color32 = Color32::from_rgb(91, 232, 224);

pub(super) fn draw(
    painter: &Painter,
    rect: Rect,
    layout: &GlobeLayout,
    model: &AppModel,
    stereo: bool,
) {
    if model.active_body != ActiveBody::Earth {
        return;
    }
    let Some(recap) = &model.follow_recaps.active else {
        return;
    };
    let Some(seismic) = &recap.seismic else {
        return;
    };

    let wall_elapsed = recap.replay.wall_elapsed();
    let sim_ms = (recap.replay.unix_at_elapsed(wall_elapsed) * 1000.0) as i64;
    let painter = painter.with_clip_rect(rect);
    let pointer = (!stereo && !model.obs_view)
        .then(|| painter.ctx().pointer_hover_pos())
        .flatten()
        .filter(|p| rect.contains(*p));

    // 1. Draw all available seismic stations visible on the front hemisphere.
    let mut hovered = None;
    let mut inventory = egui::Mesh::default();
    for (id, station) in &seismic.stations {
        let Some(point) = station
            .location(sim_ms)
            .or_else(|| station.any_location())
        else {
            continue;
        };
        let Some(pos) = project_visible_unit_vector(layout, &model.globe_view, unit_vector(point))
            .filter(|p| rect.contains(*p))
        else {
            continue;
        };
        inventory.add_colored_rect(Rect::from_center_size(pos, Vec2::splat(2.6)), STATION_COLOR);
        if let Some(d) = pointer.map(|p| p.distance_sq(pos)).filter(|d| *d <= 49.0)
            && hovered.as_ref().is_none_or(|(best, _)| d < *best)
        {
            hovered = Some((d, id));
        }
    }
    painter.add(inventory);

    // 2. Replay earthquake epicenters and station phase activations.
    let mut active_animation = false;
    let mut flashes = Vec::new();
    for quake in &seismic.quakes {
        let origin_wall = seismic.origin_wall(quake);
        if wall_elapsed < origin_wall {
            continue;
        }
        let cascade = seismic.cascade_wall(quake);
        let quake_age = wall_elapsed - origin_wall;

        if quake_age <= cascade + ACTIVATION_LINGER_WALL_S {
            active_animation = true;
            for arrival in &quake.arrivals {
                let trigger_wall = seismic.arrival_trigger_wall(quake, arrival);
                if wall_elapsed < trigger_wall {
                    continue;
                }
                let age = wall_elapsed - trigger_wall;
                if age > ACTIVATION_LINGER_WALL_S {
                    continue;
                }
                let Some(pos) = project_visible_unit_vector(
                    layout,
                    &model.globe_view,
                    unit_vector(arrival.point),
                )
                .filter(|p| rect.expand(12.0).contains(*p)) else {
                    continue;
                };
                let color = phase_color(arrival.pick.family());
                if age <= ACTIVATION_FLASH_WALL_S {
                    let flash = (1.0 - age / ACTIVATION_FLASH_WALL_S).clamp(0.0, 1.0) as f32;
                    flashes.push(egui::Shape::circle_filled(
                        pos,
                        2.6 + 2.4 * flash,
                        color.gamma_multiply(0.55 + 0.45 * flash),
                    ));
                    flashes.push(egui::Shape::circle_stroke(
                        pos,
                        4.5 + (1.0 - flash) * 9.0,
                        Stroke::new(1.3_f32, color.gamma_multiply(flash * 0.9)),
                    ));
                } else {
                    let linger_span = (ACTIVATION_LINGER_WALL_S - ACTIVATION_FLASH_WALL_S).max(0.1);
                    let linger =
                        (1.0 - (age - ACTIVATION_FLASH_WALL_S) / linger_span).clamp(0.0, 1.0)
                            as f32;
                    flashes.push(egui::Shape::circle_filled(
                        pos,
                        2.2,
                        color.gamma_multiply(0.45 * linger),
                    ));
                }
            }
        }

        let epicenter_window = cascade + 3.0;
        if quake_age <= epicenter_window
            && let Some(ep_pos) =
                project_visible_unit_vector(layout, &model.globe_view, unit_vector(quake.epicenter))
                    .filter(|p| rect.expand(18.0).contains(*p))
        {
            active_animation = true;
            let fade = (1.0 - quake_age / epicenter_window).clamp(0.0, 1.0) as f32;
            flashes.push(egui::Shape::circle_stroke(
                ep_pos,
                6.5,
                Stroke::new(1.6_f32, EPICENTER_COLOR.gamma_multiply(0.45 + 0.55 * fade)),
            ));
            flashes.push(egui::Shape::circle_filled(
                ep_pos,
                2.4,
                EPICENTER_COLOR.gamma_multiply(0.6 + 0.4 * fade),
            ));
            if quake_age <= 2.4 {
                let ring_t = (quake_age / 2.4).clamp(0.0, 1.0) as f32;
                flashes.push(egui::Shape::circle_stroke(
                    ep_pos,
                    7.0 + ring_t * 28.0,
                    Stroke::new(1.2_f32, EPICENTER_COLOR.gamma_multiply(1.0 - ring_t)),
                ));
            }
        }
    }
    painter.extend(flashes);

    // 3. Highlight the active nearest station to the epicenter (tied to the seismograph HUD).
    if let (Some(quake), Some(nearest)) = (seismic.active_quake(), seismic.active_nearest()) {
        let triggered = seismic.active_quake_triggered(wall_elapsed);
        let station_pos =
            project_visible_unit_vector(layout, &model.globe_view, unit_vector(nearest.point))
                .filter(|p| rect.expand(12.0).contains(*p));
        let ep_pos =
            project_visible_unit_vector(layout, &model.globe_view, unit_vector(quake.epicenter))
                .filter(|p| rect.expand(12.0).contains(*p));
        if let (Some(ep), Some(sp)) = (ep_pos, station_pos) {
            let line_alpha = if triggered { 180 } else { 85 };
            painter.line_segment(
                [ep, sp],
                Stroke::new(
                    1.2_f32,
                    Color32::from_rgba_unmultiplied(255, 205, 108, line_alpha),
                ),
            );
        }
        if let Some(sp) = station_pos {
            let ring_alpha = if triggered { 1.0 } else { 0.55 };
            painter.circle_stroke(
                sp,
                6.5,
                Stroke::new(1.6_f32, NEAREST_RING_COLOR.gamma_multiply(ring_alpha)),
            );
            painter.circle_filled(sp, 2.6, NEAREST_RING_COLOR.gamma_multiply(ring_alpha));
            if !stereo {
                let badge = format!("{} · {:.0} km", nearest.station, nearest.distance_km);
                let anchor = egui::pos2(
                    (sp.x + 10.0).min(rect.right() - 135.0),
                    (sp.y - 18.0).max(rect.top() + 8.0),
                );
                caption(&painter, anchor, badge);
            }
        }
    }

    if active_animation || seismic.loading() {
        painter
            .ctx()
            .request_repaint_after(std::time::Duration::from_millis(33));
    }

    // 4. Optional hover tooltip on any station in desktop view.
    if let (Some(pos), Some((_, id))) = (pointer, hovered) {
        let text = match seismic.latest_station_arrival(id, wall_elapsed) {
            Some((quake, arrival)) => {
                crate::panels::seismogram::station_click(
                    &painter,
                    pos,
                    id,
                    Some((&arrival.pick, &quake.title)),
                );
                let time = chrono::DateTime::from_timestamp_millis(arrival.pick.time_ms)
                    .map(|dt| dt.format("%H:%M:%S%.3f").to_string())
                    .unwrap_or_default();
                format!(
                    "{id} · {:.0} km · {} at {time} UTC\n{} · Right-click for seismogram",
                    arrival.distance_km, arrival.pick.phase, quake.title
                )
            }
            None => format!("{id} · No mapped arrival by this time"),
        };
        caption(
            &painter,
            egui::pos2(
                (pos.x + 12.0).min(rect.right() - 250.0),
                (pos.y + 12.0).min(rect.bottom() - 40.0),
            ),
            text,
        );
    }
}
