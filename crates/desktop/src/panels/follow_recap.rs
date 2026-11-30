//! Broadcast recap identification, elapsed-day clock, and nearest-epicenter
//! seismograph readout when earthquakes occurred in the region, including OBS view.
use crate::model::follow_recap::RegionalRecap;
use crate::station_replay::recap::RecapSeismic;
use crate::theme;
use egui::{Align2, Color32, FontId, Rect, Stroke, pos2, vec2};

pub(super) fn draw(
    painter: &egui::Painter,
    viewport: Rect,
    recap: &RegionalRecap,
    weather_time_visible: bool,
) {
    let has_seismic = recap.seismic.is_some();
    let card_height = if has_seismic { 152.0 } else { 132.0 };
    let rect = Rect::from_min_size(
        viewport.left_top() + vec2(12.0, 12.0),
        vec2((viewport.width() - 24.0).min(440.0), card_height),
    );
    if rect.width() < 200.0 || !viewport.contains_rect(rect) {
        return;
    }
    let card_painter = painter.with_clip_rect(rect);
    card_painter.rect_filled(rect, 8.0, theme::panel_fill(232));
    let text = card_painter.ctx().style().visuals.strong_text_color();
    let label = |y, size, value: &str, color| {
        card_painter.text(
            rect.left_top() + vec2(14.0, y),
            Align2::LEFT_TOP,
            value,
            FontId::proportional(size),
            color,
        );
    };
    label(
        10.0,
        14.0,
        &format!("24hr recap · {}", recap.region.name()),
        text,
    );
    card_painter.text(
        rect.left_top() + vec2(14.0, 31.0),
        Align2::LEFT_TOP,
        recap.clock(),
        FontId::monospace(28.0),
        text,
    );
    let window = format!(
        "{} to {} UTC",
        crate::event_store::unix_to_datetime_str(recap.replay.sim_from),
        crate::event_store::unix_to_datetime_str(recap.replay.sim_to)
    );
    label(66.0, 11.0, &window, theme::text_muted());
    let status = if recap.loading() {
        "Loading stored events…".to_owned()
    } else if recap.framing() {
        "Framing region…".to_owned()
    } else if recap.replay.events.is_empty() {
        "No stored events in this region · Returning to live shortly".to_owned()
    } else {
        format!(
            "{} / {} events · Then back to live",
            recap.replay.revealed_events().len(),
            recap.replay.events.len()
        )
    };
    label(87.0, 12.0, &status, text);

    if let Some(seismic) = &recap.seismic {
        let seismic_line = if seismic.station_count() > 0 {
            let quakes = seismic.quake_count();
            let noun = if quakes == 1 { "quake" } else { "quakes" };
            format!(
                "{} stations · {quakes} {noun} · {} activations · P cyan · S violet",
                seismic.station_count(),
                seismic.total_mapped_arrivals()
            )
        } else if seismic.loading() {
            "Loading seismic stations & earthquake arrivals…".to_owned()
        } else {
            format!(
                "{} {} · Seismic station archive unavailable",
                seismic.quake_count(),
                if seismic.quake_count() == 1 {
                    "quake"
                } else {
                    "quakes"
                }
            )
        };
        label(108.0, 11.0, &seismic_line, Color32::from_rgb(122, 224, 218));
    }

    let track_y = if has_seismic { 134.0 } else { 116.0 };
    let track = Rect::from_min_size(
        rect.left_top() + vec2(14.0, track_y),
        vec2(rect.width() - 28.0, 4.0),
    );
    card_painter.rect_filled(track, 2.0, theme::panel_stroke());
    card_painter.rect_filled(
        Rect::from_min_size(
            track.min,
            vec2(track.width() * recap.replay.progress(), track.height()),
        ),
        2.0,
        theme::topo_color(),
    );

    if let Some(seismic) = &recap.seismic {
        draw_seismograph(
            painter,
            viewport,
            rect,
            seismic,
            recap.replay.wall_elapsed(),
            weather_time_visible,
        );
    }

    painter
        .ctx()
        .request_repaint_after(std::time::Duration::from_millis(33));
}

fn draw_seismograph(
    painter: &egui::Painter,
    viewport: Rect,
    left_card: Rect,
    seismic: &RecapSeismic,
    wall_elapsed: f64,
    weather_time_visible: bool,
) {
    let Some(quake) = seismic.active_quake() else {
        return;
    };
    let top_offset = if weather_time_visible { 44.0 } else { 12.0 };
    let chyron_top = viewport.bottom() - super::event_chyron::HEIGHT - 10.0;
    let available_right = viewport.right() - 12.0 - (left_card.right() + 12.0);
    let rect = if available_right >= 310.0 {
        let width = available_right.min(440.0);
        let max_h = (chyron_top - (viewport.top() + top_offset)).min(228.0);
        if max_h < 150.0 {
            return;
        }
        Rect::from_min_size(
            pos2(viewport.right() - 12.0 - width, viewport.top() + top_offset),
            vec2(width, max_h),
        )
    } else {
        let width = (viewport.width() - 24.0).min(440.0);
        let top = left_card.bottom() + 10.0;
        let max_h = (chyron_top - top).min(204.0);
        if width < 260.0 || max_h < 150.0 {
            return;
        }
        Rect::from_min_size(pos2(viewport.left() + 12.0, top), vec2(width, max_h))
    };
    if !viewport.contains_rect(rect) {
        return;
    }

    let triggered = seismic.active_quake_triggered(wall_elapsed);
    let playhead_ms = seismic.readout_playhead_ms(wall_elapsed);
    let replaying = triggered
        && seismic
            .seismogram
            .request
            .as_ref()
            .zip(playhead_ms)
            .is_some_and(|(req, ph)| ph < req.range(quake.origin_ms).1);

    let border = if replaying {
        Stroke::new(1.2_f32, Color32::from_rgba_unmultiplied(91, 216, 206, 175))
    } else if triggered {
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 195, 96, 120))
    } else {
        Stroke::new(1.0_f32, theme::panel_stroke())
    };
    let card = painter.with_clip_rect(rect);
    card.rect(
        rect,
        8.0,
        theme::panel_fill(232),
        border,
        egui::StrokeKind::Inside,
    );

    let strong = card.ctx().style().visuals.strong_text_color();
    let muted = theme::text_muted();
    let pad_x = 14.0;

    // Header row: title on left, playback state badge on right.
    card.text(
        rect.left_top() + vec2(pad_x, 9.0),
        Align2::LEFT_TOP,
        "Nearest Seismograph",
        FontId::proportional(13.0),
        strong,
    );
    let (badge, badge_color) = if replaying {
        ("● REPLAYING", Color32::from_rgb(84, 225, 255))
    } else if triggered {
        ("● RECORDED", Color32::from_rgb(255, 195, 96))
    } else {
        ("STANDBY", muted)
    };
    card.text(
        pos2(rect.right() - pad_x, rect.top() + 10.0),
        Align2::RIGHT_TOP,
        badge,
        FontId::monospace(10.5),
        badge_color,
    );

    // Quake title (clipped cleanly to card width).
    let title_clip = Rect::from_min_max(
        rect.left_top() + vec2(pad_x, 27.0),
        pos2(rect.right() - pad_x, rect.top() + 44.0),
    );
    card.with_clip_rect(title_clip).text(
        title_clip.left_top(),
        Align2::LEFT_TOP,
        &quake.title,
        FontId::proportional(12.0),
        strong,
    );

    // Nearest station metadata line.
    let nearest = seismic.active_nearest();
    let station_line = match nearest {
        Some(n) => match &n.pick {
            Some(pick) => format!(
                "{} · {:.1} km from epicenter · {} at {} UTC",
                n.station,
                n.distance_km,
                pick.phase,
                utc_hms(pick.time_ms)
            ),
            None => format!(
                "{} · {:.1} km from epicenter · Origin {} UTC",
                n.station,
                n.distance_km,
                utc_hms(quake.origin_ms)
            ),
        },
        None => "Locating nearest seismic station…".to_owned(),
    };
    let meta_clip = Rect::from_min_max(
        rect.left_top() + vec2(pad_x, 44.0),
        pos2(rect.right() - pad_x, rect.top() + 60.0),
    );
    card.with_clip_rect(meta_clip).text(
        meta_clip.left_top(),
        Align2::LEFT_TOP,
        station_line,
        FontId::proportional(11.0),
        Color32::from_rgb(132, 224, 218),
    );

    // Waveform plot region.
    let plot_rect = Rect::from_min_max(
        pos2(rect.left() + 8.0, rect.top() + 62.0),
        pos2(rect.right() - 10.0, rect.bottom() - 22.0),
    );
    if let (Some(req), Some(trace)) = (
        &seismic.seismogram.request,
        seismic.seismogram.active_trace(),
    ) {
        let (from, to) = req.range(quake.origin_ms);
        let (marker_ms, marker_label) = match nearest.and_then(|n| n.pick.as_ref()) {
            Some(pick) => (Some(pick.time_ms), "Arrival"),
            None => (Some(quake.origin_ms), "Origin"),
        };
        super::seismogram::paint_trace(
            &card,
            plot_rect,
            trace,
            from,
            to,
            marker_ms,
            marker_label,
            playhead_ms,
        );
    } else {
        card.rect(
            plot_rect.shrink2(vec2(6.0, 2.0)),
            4.0,
            Color32::from_rgba_unmultiplied(12, 18, 26, 130),
            Stroke::new(0.8_f32, theme::panel_stroke()),
            egui::StrokeKind::Inside,
        );
        let msg = if !seismic.seismogram.status.is_empty() {
            seismic.seismogram.status.as_str()
        } else if nearest.is_some() {
            "Loading archived vertical waveform…"
        } else {
            "Loading station inventory…"
        };
        card.text(
            plot_rect.center(),
            Align2::CENTER_CENTER,
            msg,
            FontId::proportional(11.0),
            muted,
        );
    }

    // Footer row: channel + amplitude unit on left, source status on right.
    let left_footer = if !seismic.seismogram.channel.is_empty() {
        format!("{} · Vertical counts", seismic.seismogram.channel)
    } else {
        "Vertical amplitude (counts)".to_owned()
    };
    card.text(
        pos2(rect.left() + pad_x, rect.bottom() - 16.0),
        Align2::LEFT_TOP,
        left_footer,
        FontId::monospace(9.5),
        muted,
    );
    if !seismic.seismogram.status.is_empty() {
        card.text(
            pos2(rect.right() - pad_x, rect.bottom() - 16.0),
            Align2::RIGHT_TOP,
            &seismic.seismogram.status,
            FontId::proportional(9.5),
            muted,
        );
    }
}

fn utc_hms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "--:--:--".into())
}
