use super::*;
use crate::model::{AppModel, EventSeverity, FactalBrief};

fn event(id: &str, lat: f32, lon: f32, minute: u8) -> EventRecord {
    EventRecord {
        id: format!("factal-{id}"),
        title: id.into(),
        summary: "Fixture".into(),
        severity: EventSeverity::Elevated,
        location_name: "Test location".into(),
        location: GeoPoint { lat, lon },
        source: "Factal".into(),
        occurred_at: "test".into(),
        factal_brief: Some(FactalBrief {
            factal_id: id.into(),
            severity_value: Some(2),
            occurred_at_raw: Some(format!("2026-09-28T12:{minute:02}:00Z")),
            point_wkt: None,
            vertical: None,
            subvertical: None,
            topics: vec![],
            content: None,
            raw_json_pretty: "{}".into(),
        }),
    }
}

#[test]
fn local_landing_tracks_the_committed_flight_until_arrival() {
    for local in [false, true] {
        let mut view = GlobeViewState::from_focus(GeoPoint { lat: 0., lon: 0. });
        view.local_mode = local;
        let mut follow = EventFollow::default();
        let mut story = event("a", 31., 35., 1);
        let landing = story.location;
        follow.enable(std::slice::from_ref(&story));
        assert!(follow.local_landing(0.).is_none());
        follow.tick(&mut view, 0.);
        story.location.lon += 1.;
        follow.observe(&[story]);
        let duration = follow.flight.as_ref().unwrap().duration;
        let prewarm = follow
            .local_landing(duration / 2.)
            .expect("unified follow always prewarms landing terrain");
        assert_eq!(prewarm.0, landing);
        assert!(prewarm.1 > 1.5, "expected crisp SRTM landing zoom, got {}", prewarm.1);
        assert!(follow.local_landing(duration).is_none());
        follow.release_camera();
        assert!(follow.local_landing(0.).is_none());
    }
}

#[test]
fn landing_reports_departing_then_approaching_then_none_on_long_hop() {
    let mut view = GlobeViewState::from_focus(GeoPoint { lat: 50.0, lon: 8.0 });
    let mut follow = EventFollow::default();
    let story = event("dest", 31.65, 35.23, 1);
    follow.enable(std::slice::from_ref(&story));
    follow.tick(&mut view, 0.0);

    let duration = follow.flight.as_ref().unwrap().duration;
    let climb = follow
        .landing(duration * 0.15)
        .expect("in-flight landing during climb-out");
    assert!(climb.departing, "early leg of long hop must report departing=true");
    assert_eq!(climb.center, story.location);

    let dive = follow
        .landing(duration * 0.70)
        .expect("in-flight landing during approach dive");
    assert!(!dive.departing, "descent leg must report departing=false");
    assert!(
        (MIN_LANDING_RANGE_M..=MAX_LANDING_RANGE_M).contains(&dive.range_m),
        "landing range {} m out of bounds",
        dive.range_m
    );
    assert!(follow.landing(duration).is_none());
}

#[test]
fn regional_cards_fade_only_after_arrival_and_disappear_during_wide_travel() {
    for local in [false, true] {
        let mut view = GlobeViewState::from_focus(GeoPoint { lat: 0.0, lon: 0.0 });
        view.local_mode = local;
        let mut follow = EventFollow::default();
        assert_eq!(follow.event_label_opacity(0.0), 0.0);
        follow.enable(&[event("a", 30.0, 60.0, 2), event("b", -30.0, -60.0, 1)]);
        assert_eq!(follow.event_label_opacity(0.0), 0.0);
        assert_eq!(follow.tick(&mut view, 0.0).as_deref(), Some("factal-a"));
        let arrival = follow.flight.as_ref().unwrap().duration;
        for step in 0..=10 {
            assert_eq!(
                follow.event_label_opacity(arrival * step as f64 / 10.0),
                0.0
            );
        }
        follow.tick(&mut view, arrival);
        assert!(
            (MIN_LANDING_RANGE_M..=MAX_LANDING_RANGE_M).contains(&view.range_m),
            "expected landing inside crisp SRTM range, got {} m",
            view.range_m
        );
        assert!((follow.event_label_opacity(arrival + 0.225) - 0.5).abs() < 0.001);
        assert_eq!(follow.event_label_opacity(arrival + 1.0), 1.0);

        let departure = arrival + f64::from(follow.dwell_seconds());
        assert_eq!(
            follow.tick(&mut view, departure).as_deref(),
            Some("factal-b")
        );
        assert_eq!(follow.event_label_opacity(departure), 1.0);
        assert!((follow.event_label_opacity(departure + 0.125) - 0.5).abs() < 0.001);
        assert_eq!(follow.event_label_opacity(departure + 0.25), 0.0);
        let next_arrival = departure + follow.flight.as_ref().unwrap().duration;
        assert_eq!(follow.event_label_opacity(next_arrival - 0.01), 0.0);
        assert_eq!(follow.event_label_opacity(next_arrival), 0.0);
        assert_eq!(follow.event_label_opacity(next_arrival + 1.0), 1.0);
        follow.stop();
        assert_eq!(follow.event_label_opacity(next_arrival + 1.0), 0.0);
    }
}

#[test]
fn new_headlines_do_not_interrupt_arrival_fades_or_dwell() {
    let mut view = GlobeViewState::from_focus(GeoPoint { lat: 0.0, lon: 0.0 });
    let mut follow = EventFollow::default();
    let a = event("a", 30.0, 60.0, 1);
    follow.enable(std::slice::from_ref(&a));
    follow.tick(&mut view, 0.0);
    let now = follow.flight.as_ref().unwrap().duration + 0.225;
    let opacity = follow.event_label_opacity(now);
    assert!((opacity - 0.5).abs() < 0.001);
    follow.observe(std::slice::from_ref(&a));
    assert_eq!(follow.tick(&mut view, now), None);
    assert_eq!(follow.event_label_opacity(now), opacity);
    follow.observe(&[a, event("b", -30.0, -60.0, 2)]);
    assert_eq!(follow.tick(&mut view, now), None);
    assert_eq!(follow.event_label_opacity(now), opacity);
    let departure = follow.flight.as_ref().unwrap().duration + f64::from(follow.dwell_seconds());
    assert_eq!(
        follow.tick(&mut view, departure).as_deref(),
        Some("factal-b")
    );
    assert_eq!(follow.event_label_opacity(departure), 1.0);
    assert!(follow.event_label_opacity(departure + 0.125) < 1.0);
    assert_eq!(follow.event_label_opacity(departure + 0.25), 0.0);
}

#[test]
fn unchanged_refresh_preserves_the_current_stop_and_newest_breaks_severity_ties() {
    let a = event("a", 10.0, 20.0, 1);
    let b = event("b", 30.0, 40.0, 2);
    let c = event("c", 50.0, 60.0, 3);
    let mut f = EventFollow::default();
    let mut view = GlobeViewState::from_focus(GeoPoint { lat: 0.0, lon: 0.0 });
    f.observe(std::slice::from_ref(&a));
    f.enable(std::slice::from_ref(&a));
    assert_eq!(f.tick(&mut view, 0.0).as_deref(), Some("factal-a"));
    let mut revised = a.clone();
    revised.title = "Revised headline".into();
    f.observe(&[c.clone(), revised.clone(), b]);
    assert_eq!(f.tick(&mut view, 3.0), None);
    assert_eq!(f.target().unwrap().title, "Revised headline");
    f.observe(&[]);
    f.observe(&[revised, c]);
    assert_eq!(f.tick(&mut view, 4.0), None);
    assert_eq!(f.flight.as_ref().unwrap().started, 0.0);
    assert_eq!(finish_stop(&mut f, &mut view), "factal-c");
}

#[test]
fn waits_for_real_factal_and_ignores_earthquakes_and_invalid_coordinates() {
    let mut f = EventFollow::default();
    let mut view = GlobeViewState::from_focus(GeoPoint { lat: 0.0, lon: 0.0 });
    f.enable(&[]);
    assert_eq!(f.tick(&mut view, 0.0), None);
    let mut quake = event("quake", 1.0, 1.0, 1);
    quake.factal_brief = None;
    f.observe(&[quake, event("bad", f32::NAN, 2.0, 2)]);
    assert_eq!(f.tick(&mut view, 1.0), None);
    f.observe(&[event("valid", 1.0, 2.0, 3)]);
    assert_eq!(f.tick(&mut view, 2.0).as_deref(), Some("factal-valid"));
}

#[test]
fn travel_time_scales_with_distance_and_never_exceeds_ten_seconds() {
    for local in [false, true] {
        let mut view = GlobeViewState::from_focus(GeoPoint {
            lat: 10.0,
            lon: 20.0,
        });
        view.local_mode = local;
        // Start near landing altitude so this isolates geographic travel time.
        view.range_m = 72_000.0;
        view.sync_legacy_from_unified();
        let destinations = [
            GeoPoint {
                lat: 10.001,
                lon: 20.001,
            },
            GeoPoint {
                lat: 20.0,
                lon: 30.0,
            },
            GeoPoint {
                lat: -40.0,
                lon: -150.0,
            },
        ];
        let flights: Vec<_> = destinations
            .iter()
            .map(|&p| Flight::new(&view, [0.0; 5], p, 100.0))
            .collect();
        assert!(flights[0].duration < 1.2);
        assert!(flights[0].duration < flights[1].duration);
        assert!(flights[1].duration < flights[2].duration);
        assert_eq!(flights[2].duration, MAX_FLIGHT_SECONDS);
        for f in flights {
            let (at, velocity) = f.sample(100.0 + f.duration);
            for i in 0..5 {
                assert!((at[i] - f.end[i]).abs() < 1e-8);
                assert!((velocity[i] - f.final_velocity[i]).abs() < 1e-8);
            }
            for step in 0..1001 {
                let (p, v) = f.sample(100.0 + f.duration * step as f64 / 1000.0);
                assert!(p.iter().chain(&v).all(|x| x.is_finite()));
                apply(&mut view, p);
                assert_eq!(view.local_mode, local);
            }
        }
    }
}

#[test]
fn date_line_uses_short_route_and_polar_orbits_stay_bounded() {
    for local in [false, true] {
        let mut view = GlobeViewState::from_focus(GeoPoint {
            lat: 0.0,
            lon: 179.0,
        });
        view.local_mode = local;
        let f = Flight::new(
            &view,
            [0.0; 5],
            GeoPoint {
                lat: 0.0,
                lon: -179.0,
            },
            0.0,
        );
        assert!((f.end[1] - f.start[1] - 2.0).abs() < 0.0001);
        assert!((f.sample(f.duration * 0.5).0[1].abs() - 180.0).abs() < 0.2);
        for lat in [-90.0_f32, 90.0] {
            let f = Flight::new(&view, [0.0; 5], GeoPoint { lat, lon: -1.0 }, 0.0);
            for t in 0..400 {
                apply(&mut view, f.sample(t as f64).0);
                assert!(view.local_center.lat.abs() <= 89.5);
                if t as f64 >= f.duration {
                    assert!((view.local_center.lat - lat.clamp(-89.5, 89.5)).abs() < 1e-4);
                }
                assert!(view.local_center.lon.abs() <= 180.0);
            }
        }
    }
}

#[test]
fn queued_retarget_waits_for_dwell_and_preserves_position_and_velocity() {
    for local in [false, true] {
        for retarget_at in [4.0, 25.0] {
            let mut view = GlobeViewState::from_focus(GeoPoint {
                lat: 40.0,
                lon: -70.0,
            });
            view.local_mode = local;
            let mut f = EventFollow::default();
            f.enable(&[event("a", -20.0, 100.0, 1)]);
            f.tick(&mut view, 0.0);
            f.observe(&[event("b", 60.0, -10.0, 2)]);
            let deadline = f.flight.as_ref().unwrap().duration + f64::from(f.dwell_seconds());
            if retarget_at < deadline {
                assert_eq!(f.tick(&mut view, retarget_at), None);
                assert_eq!(f.target().unwrap().id, "factal-a");
            }
            let departure = retarget_at.max(deadline);
            let (old, velocity) = f.flight.as_ref().unwrap().sample(departure);
            assert_eq!(f.tick(&mut view, departure).as_deref(), Some("factal-b"));
            let (new, new_velocity) = f.flight.as_ref().unwrap().sample(departure);
            for i in 0..5 {
                let difference = if i == 1 {
                    wrap(old[i] - new[i])
                } else {
                    old[i] - new[i]
                };
                assert!(difference.abs() < 0.0001, "axis {i}: {old:?} vs {new:?}");
                assert!((velocity[i] - new_velocity[i]).abs() < 1e-8);
            }
        }
    }
}

#[test]
fn zoom_join_and_orbit_arrival_have_continuous_velocity() {
    for local in [false, true] {
        let mut view = GlobeViewState::from_focus(GeoPoint {
            lat: 40.0,
            lon: -70.0,
        });
        view.local_mode = local;
        for location in [
            GeoPoint {
                lat: -20.0,
                lon: 100.0,
            },
            GeoPoint {
                lat: 43.0,
                lon: -65.0,
            },
        ] {
            let f = Flight::new(&view, [0.0; 5], location, 0.0);
            assert!(f.zoom_out);
            for t in [f.duration * 0.32, f.duration] {
                let (a, va) = f.sample(t - 0.00001);
                let (b, vb) = f.sample(t + 0.00001);
                for i in 0..5 {
                    assert!((a[i] - b[i]).abs() < 0.002, "pos jump axis {i}: {a:?} vs {b:?}");
                    assert!((va[i] - vb[i]).abs() < 0.002, "vel jump axis {i}: {va:?} vs {vb:?}");
                }
            }
        }
    }
}

#[test]
fn model_refresh_does_not_snap_camera_or_lose_followed_brief() {
    let mut model = AppModel::new();
    model.globe_view.local_mode = true;
    let origin = model.globe_view.local_center;
    model.toggle_event_follow();
    model.replace_factal_events(vec![event("a", 40.0, 120.0, 1)]);
    assert_eq!(model.globe_view.local_center, origin);
    model.tick_event_follow(0.0);
    assert_eq!(model.globe_view.local_center, origin);
    assert!(model.factal_brief_open);
    model.tick_event_follow(5.0);
    let flying = model.globe_view.local_center;
    model.replace_factal_events(vec![]);
    model.replace_usgs_events(vec![]);
    assert_eq!(model.globe_view.local_center, flying);
    assert_eq!(model.selected_event().unwrap().id, "factal-a");
    model.tick_event_follow(10.0);
    assert_eq!(
        model.globe_view.local_center,
        GeoPoint {
            lat: 40.0,
            lon: 120.0
        }
    );
    model.stop_event_follow();
    let stopped = model.globe_view.local_yaw;
    model.tick_event_follow(60.0);
    assert_eq!(model.globe_view.local_yaw, stopped);
}

#[test]
fn replay_and_manual_selection_release_follow_control() {
    let mut model = AppModel::new();
    model.replace_factal_events(vec![event("a", 10.0, 20.0, 1)]);
    model.toggle_event_follow();
    model.tick_event_follow(0.0);
    model.select_event("factal-a");
    assert!(!model.event_follow.enabled());
    model.toggle_event_follow();
    model.tick_event_follow(1.0);
    model.replay_mode = true;
    model.tick_event_follow(2.0);
    assert!(!model.event_follow.enabled());
}

#[test]
fn follow_brief_renders_the_followed_record_to_the_right_of_map_center() {
    let mut model = AppModel::new();
    model.replace_factal_events(vec![event("followed-headline", 10.0, 20.0, 1)]);
    model.toggle_event_follow();
    model.tick_event_follow(0.0);
    model.replace_factal_events(vec![]);
    assert!(model.event_follow.enabled());
    let ctx = egui::Context::default();
    let mut title_position = None;
    for frame in 0..3 {
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                time: Some(frame as f64 * 0.1),
                ..Default::default()
            },
            |ctx| crate::panels::render_factal_brief(ctx, &mut model, &mut crate::panels::EventRadio::default()),
        );
        for shape in output.shapes {
            if let egui::Shape::Text(t) = shape.shape {
                if t.galley.text() == "followed-headline" {
                    title_position = Some(t.pos);
                }
            }
        }
    }
    let position = title_position.expect("followed headline rendered after leaving live page");
    assert!(position.x > 600.0 && position.x < 1180.0, "{position:?}");
    assert!(position.y > 60.0 && position.y < 300.0, "{position:?}");
}

fn severity_event(id: &str, severity: i64, minute: u8) -> EventRecord {
    let mut e = event(id, 10.0 + minute as f32 * 0.001, 20.0, minute);
    e.factal_brief.as_mut().unwrap().severity_value = Some(severity);
    e.severity = if severity >= 4 {
        EventSeverity::Critical
    } else if severity >= 2 {
        EventSeverity::Elevated
    } else {
        EventSeverity::Advisory
    };
    e
}

fn finish_stop(f: &mut EventFollow, view: &mut GlobeViewState) -> String {
    let flight = f.flight.as_ref().unwrap();
    let deadline = flight.started + flight.duration + f64::from(f.dwell_seconds());
    assert_eq!(
        f.tick(view, deadline - 0.001),
        None,
        "orbit dwell shortened"
    );
    f.tick(view, deadline).expect("next tour stop")
}

#[test]
fn follow_includes_every_ranked_event_and_preserves_progress_across_polls() {
    let mut fallback = severity_event("fallback", 4, 10);
    fallback.factal_brief.as_mut().unwrap().severity_value = None;
    let mut invalid = severity_event("invalid", 99, 50);
    invalid.location.lat = f32::NAN;
    let mut quake = severity_event("quake", 99, 51);
    quake.factal_brief = None;
    let events = vec![
        severity_event("low", 1, 59),
        severity_event("five-old", 5, 1),
        severity_event("four", 4, 1),
        severity_event("three", 3, 50),
        severity_event("two", 2, 59),
        severity_event("five-new", 5, 2),
        severity_event("five-new", 5, 2),
        fallback,
        invalid,
        quake,
    ];
    let expected = [
        "factal-five-new",
        "factal-five-old",
        "factal-fallback",
        "factal-four",
        "factal-three",
        "factal-two",
        "factal-low",
    ];
    let mut f = EventFollow::default();
    let mut view = GlobeViewState::from_focus(GeoPoint {
        lat: 10.0,
        lon: 20.0,
    });
    f.enable(&events);
    assert_eq!(f.tick(&mut view, 0.0).as_deref(), Some(expected[0]));
    let mut visited = std::collections::HashSet::from([expected[0].to_owned()]);
    for _ in 0..100 {
        let id = finish_stop(&mut f, &mut view);
        let rank = expected
            .iter()
            .position(|expected| *expected == id)
            .unwrap()
            + 1;
        assert_eq!(f.tour_position(), Some((rank, expected.len())));
        visited.insert(id);
        // Reordered identical payloads must not reset the tour to its head.
        let reversed: Vec<_> = events.iter().rev().cloned().collect();
        f.observe(&reversed);
        assert_eq!(
            f.tick(&mut view, f.flight.as_ref().unwrap().started + 0.01),
            None
        );
    }
    assert_eq!(visited.len(), expected.len());
}

#[test]
fn payload_severity_revision_reprioritizes_existing_ids_and_replaces_stale_stops() {
    let a = severity_event("a", 4, 1);
    let b = severity_event("b", 2, 2);
    let c = severity_event("c", 2, 3);
    let mut f = EventFollow::default();
    let mut view = GlobeViewState::from_focus(GeoPoint {
        lat: 10.0,
        lon: 20.0,
    });
    f.enable(&[a.clone(), b, c.clone()]);
    assert_eq!(f.tick(&mut view, 0.0).as_deref(), Some("factal-a"));
    f.observe(&[a, severity_event("b", 5, 2)]);
    assert_eq!(f.tick(&mut view, 1.0), None);
    assert_eq!(finish_stop(&mut f, &mut view), "factal-b");
    assert_eq!(f.tour_position(), Some((1, 2)));
    assert_eq!(finish_stop(&mut f, &mut view), "factal-a");
    assert_eq!(finish_stop(&mut f, &mut view), "factal-b");
}

#[test]
fn single_or_empty_payload_keeps_orbiting_without_restarting_a_flight() {
    let a = event("a", 10.0, 20.0, 1);
    let mut f = EventFollow::default();
    let mut view = GlobeViewState::from_focus(GeoPoint {
        lat: 10.0,
        lon: 20.0,
    });
    f.enable(std::slice::from_ref(&a));
    f.tick(&mut view, 0.0);
    for now in [25.0, 60.0, 200.0] {
        f.observe(std::slice::from_ref(&a));
        assert_eq!(f.tick(&mut view, now), None);
        assert_eq!(f.flight.as_ref().unwrap().started, 0.0);
    }
    f.observe(&[]);
    assert_eq!(f.tick(&mut view, 250.0), None);
    assert_eq!(f.tour_position(), None);
    assert_eq!(f.target().unwrap().id, "factal-a");
}

#[test]
fn automatic_next_stop_reopens_brief_without_snapping_or_changing_view_mode() {
    let mut model = AppModel::new();
    model.globe_view.local_mode = true;
    model.replace_factal_events(vec![severity_event("a", 4, 1), severity_event("b", 2, 2)]);
    model.toggle_event_follow();
    model.tick_event_follow(0.0);
    let flight = model.event_follow.flight.as_ref().unwrap();
    let deadline = flight.duration + f64::from(model.event_follow.dwell_seconds());
    let expected = flight.sample(deadline).0;
    model.factal_brief_open = false;
    model.tick_event_follow(deadline);
    assert_eq!(model.selected_event_id.as_deref(), Some("factal-b"));
    assert!(model.factal_brief_open);
    assert!(model.globe_view.local_mode);
    assert!((model.globe_view.local_center.lat as f64 - expected[0]).abs() < 1e-5);
    assert!((model.globe_view.local_yaw as f64 - expected[3]).abs() < 1e-5);
}

#[test]
fn configurable_dwell_begins_after_arrival_in_globe_and_local_views() {
    for local in [false, true] {
        for seconds in [5, 30, 90, 300] {
            let mut follow = EventFollow::with_dwell_seconds(seconds);
            let mut view = GlobeViewState::from_focus(GeoPoint { lat: 0.0, lon: 0.0 });
            view.local_mode = local;
            follow.enable(&[severity_event("a", 4, 1), severity_event("b", 2, 2)]);
            assert_eq!(follow.tick(&mut view, 100.0).as_deref(), Some("factal-a"));
            let flight = follow.flight.as_ref().unwrap();
            let arrival = flight.started + flight.duration;
            let deadline = arrival + f64::from(seconds);
            assert_eq!(follow.tick(&mut view, arrival), None);
            assert_eq!(follow.tick(&mut view, deadline - 0.001), None);
            assert_eq!(follow.target().unwrap().id, "factal-a");
            assert_eq!(
                follow.tick(&mut view, deadline).as_deref(),
                Some("factal-b")
            );
        }
    }
}

#[test]
fn changing_dwell_updates_the_active_stop_without_restarting_it() {
    let mut follow = EventFollow::default();
    assert_eq!(follow.dwell_seconds(), 30);
    let mut view = GlobeViewState::from_focus(GeoPoint { lat: 0.0, lon: 0.0 });
    let events = [severity_event("a", 4, 1), severity_event("b", 2, 2)];
    follow.enable(&events);
    follow.tick(&mut view, 0.0);
    let arrival = follow.flight.as_ref().unwrap().duration;
    follow.tick(&mut view, arrival + 20.0);
    let before = pose(&view);
    follow.set_dwell_seconds(90);
    assert_eq!(
        pose(&view),
        before,
        "editing a setting cannot snap the camera"
    );
    assert_eq!(follow.flight.as_ref().unwrap().started, 0.0);
    assert_eq!(
        follow.tick(&mut view, arrival + 30.0),
        None,
        "lengthening a dwell must postpone departure from the same arrival time"
    );
    follow.set_dwell_seconds(15);
    assert_eq!(
        follow.tick(&mut view, arrival + 30.0).as_deref(),
        Some("factal-b"),
        "shortening below elapsed dwell should advance on the next tick"
    );
    follow.stop();
    follow.enable(&events);
    assert_eq!(
        follow.dwell_seconds(),
        15,
        "toggling Follow Events preserves the setting"
    );
    follow.set_dwell_seconds(0);
    assert_eq!(follow.dwell_seconds(), 5);
    follow.set_dwell_seconds(u32::MAX);
    assert_eq!(follow.dwell_seconds(), 300);
}

#[test]
fn follow_cinematography_varies_height_orbits_heading_and_sweeps_viewing_angle() {
    let mut view = GlobeViewState::from_focus(GeoPoint {
        lat: 41.3,
        lon: 19.8,
    });
    let events = [
        severity_event("albania", 4, 1),
        severity_event("athens", 3, 2),
        severity_event("naples", 2, 3),
    ];
    let mut follow = EventFollow::default();
    follow.enable(&events);
    follow.tick(&mut view, 0.0);

    let arrival = follow.flight.as_ref().unwrap().duration;
    let mut min_range = f64::INFINITY;
    let mut max_range = 0.0_f64;
    let mut min_tilt = f32::INFINITY;
    let mut max_tilt = 0.0_f32;
    let mut min_hdg = f32::INFINITY;
    let mut max_hdg = f32::NEG_INFINITY;
    let mut min_lat = f64::INFINITY;
    let mut max_lat = f64::NEG_INFINITY;

    for step in 0..=30 {
        follow.tick(&mut view, arrival + step as f64);
        min_range = min_range.min(view.range_m);
        max_range = max_range.max(view.range_m);
        min_tilt = min_tilt.min(view.tilt);
        max_tilt = max_tilt.max(view.tilt);
        min_hdg = min_hdg.min(view.heading);
        max_hdg = max_hdg.max(view.heading);
        min_lat = min_lat.min(view.target_lat);
        max_lat = max_lat.max(view.target_lat);
    }

    // Never stuck at the old ~1,300 km / SPAN 959 km boundary!
    assert!(
        max_range < 450_000.0 && min_range < 180_000.0,
        "expected crisp regional/tactical height, got [{min_range}, {max_range}]"
    );
    // Zooms dynamically across different heights during the dwell.
    assert!(
        max_range / min_range > 1.35,
        "expected visible height variation during dwell, got ratio {}",
        max_range / min_range
    );
    // Orbits heading substantially (>60° over 30 s).
    assert!(
        (max_hdg - min_hdg) > 1.0,
        "expected orbital heading sweep, got {} rad",
        max_hdg - min_hdg
    );
    // Changes viewing angle cleanly within oblique bounds.
    assert!(
        (max_tilt - min_tilt) > 0.15 && min_tilt >= 0.20 && max_tilt <= 1.10,
        "expected dynamic viewing-angle sweep, got [{min_tilt}, {max_tilt}]"
    );
    // Orbital pivot stays locked dead-center on the event (zero northward drift).
    let expected_lat = events[0].location.lat as f64;
    assert!(
        (min_lat - expected_lat).abs() < 1e-4 && (max_lat - expected_lat).abs() < 1e-4,
        "expected orbital pivot locked on event lat {expected_lat}, got [{min_lat}, {max_lat}]"
    );
}
