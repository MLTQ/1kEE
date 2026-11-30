//! Ranked event touring and continuous 3D orbital camera choreography for Follow Events.
use super::convergence::StopDirective;
use super::{ActiveBody, EventRecord, GeoPoint, GlobeViewState, MIN_CAMERA_RANGE_M};
use crate::settings_store::{
    DEFAULT_EVENT_FOLLOW_DWELL_SECONDS, normalize_event_follow_dwell_seconds,
};
#[path = "event_tour.rs"]
mod event_tour;
use event_tour::EventTour;

const MAX_FLIGHT_SECONDS: f64 = 10.0;
const MIN_FLIGHT_SECONDS: f64 = 0.65;
const LABEL_FADE_IN_SECONDS: f64 = 0.45;
const LABEL_FADE_OUT_SECONDS: f64 = 0.25;
const MIN_LANDING_RANGE_M: f64 = 14_000.0;
const MAX_LANDING_RANGE_M: f64 = 280_000.0;
const MIN_TILT_RAD: f64 = 0.24;
const MAX_TILT_RAD: f64 = 1.06;

/// Continuous 5-axis unified 3D camera pose:
/// `[target_lat_deg, unwrapped_target_lon_deg, ln(range_m), heading_rad, tilt_rad]`.
type Pose = [f64; 5];

pub struct EventFollow {
    enabled: bool,
    tour: EventTour,
    target: Option<EventRecord>,
    flight: Option<Flight>,
    velocity: Pose,
    dwell_seconds: u32,
}

impl Default for EventFollow {
    fn default() -> Self {
        Self::with_dwell_seconds(DEFAULT_EVENT_FOLLOW_DWELL_SECONDS)
    }
}

struct Flight {
    started: f64,
    duration: f64,
    start: Pose,
    end: Pose,
    initial_velocity: Pose,
    final_velocity: Pose,
    cruise_ln_range: f64,
    cruise_tilt: f64,
    zoom_out: bool,
    orbit_center: GeoPoint,
    orbit_rate: f64,
    range_drift_amp: f64,
    range_drift_rate: f64,
    range_wave_amp: f64,
    omega_r: f64,
    tilt_wave_amp: f64,
    omega_t: f64,
    pan_lat_amp: f64,
    pan_lon_amp: f64,
    omega_lat: f64,
    omega_lon: f64,
    departure_label_opacity: f32,
    directive: StopDirective,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FollowLanding {
    pub center: GeoPoint,
    pub range_m: f64,
    pub tilt_rad: f32,
    pub local_zoom: f32,
    /// True during the initial climb-out leg of a long hop (departing the previous stop).
    pub departing: bool,
}

impl EventFollow {
    pub fn with_dwell_seconds(seconds: u32) -> Self {
        Self {
            enabled: false,
            tour: EventTour::default(),
            target: None,
            flight: None,
            velocity: [0.0; 5],
            dwell_seconds: normalize_event_follow_dwell_seconds(seconds),
        }
    }

    pub fn dwell_seconds(&self) -> u32 {
        self.dwell_seconds
    }

    /// Applies to the current stop without restarting its arrival clock or flight.
    pub fn set_dwell_seconds(&mut self, seconds: u32) {
        self.dwell_seconds = normalize_event_follow_dwell_seconds(seconds);
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }
    pub fn target(&self) -> Option<&EventRecord> {
        self.target.as_ref()
    }
    pub fn moving(&self) -> bool {
        self.enabled && self.flight.is_some()
    }

    /// Committed destination `(center, equivalent_local_zoom)` while in transit
    /// so terrain/contour caches can pre-warm the arrival region ahead of landing.
    pub(crate) fn local_landing(&self, now: f64) -> Option<(GeoPoint, f32)> {
        self.landing(now).map(|l| (l.center, l.local_zoom))
    }

    /// Full committed landing pose and transit phase while in flight.
    pub(crate) fn landing(&self, now: f64) -> Option<FollowLanding> {
        let flight = self.flight.as_ref()?;
        (self.enabled && now < flight.started + flight.duration).then(|| {
            let range_m = flight.end[2].exp();
            let elapsed = (now - flight.started).max(0.0);
            FollowLanding {
                center: flight.orbit_center,
                range_m,
                tilt_rad: flight.end[4] as f32,
                local_zoom: local_zoom_for_range(range_m),
                departing: flight.zoom_out && elapsed < flight.duration * 0.32,
            }
        })
    }

    /// Regional cards appear only after arrival at the flight's destination.
    /// Capture their current alpha on departure to fade out continuously,
    /// including when a new event interrupts an unfinished fade.
    pub fn event_label_opacity(&self, now: f64) -> f32 {
        let Some(flight) = self.flight.as_ref().filter(|_| self.enabled) else {
            return 0.0;
        };
        let elapsed = (now - flight.started).max(0.0);
        if elapsed >= flight.duration {
            curve(
                0.0,
                1.0,
                0.0,
                0.0,
                elapsed - flight.duration,
                LABEL_FADE_IN_SECONDS,
            )
            .0 as f32
        } else {
            curve(
                flight.departure_label_opacity as f64,
                0.0,
                0.0,
                0.0,
                elapsed,
                LABEL_FADE_OUT_SECONDS,
            )
            .0 as f32
        }
    }

    pub fn tour_position(&self) -> Option<(usize, usize)> {
        self.target
            .as_ref()
            .and_then(|target| self.tour.position(&target.id))
    }

    /// Refresh all eligible stories and their severity/brief metadata while
    /// preserving visit history and the current flight/dwell.
    pub fn observe(&mut self, events: &[EventRecord]) {
        if self.enabled {
            self.tour
                .refresh(events, self.target.as_ref().map(|e| e.id.as_str()));
            if let Some(target) = &mut self.target
                && let Some(updated) = events.iter().find(|e| e.id == target.id)
            {
                *target = updated.clone();
            }
        }
    }

    pub fn enable(&mut self, events: &[EventRecord]) {
        self.enabled = true;
        self.target = None;
        self.tour = EventTour::default();
        self.tour.refresh(events, None);
    }

    /// Release the current flight while retaining weighted tour history and dwell.
    pub fn release_camera(&mut self) {
        self.flight = None;
        self.velocity = [0.0; 5];
    }

    pub fn stop(&mut self) {
        self.enabled = false;
        self.tour = EventTour::default();
        self.flight = None;
        self.velocity = [0.0; 5];
    }

    /// Returns a newly followed event ID so the model can select it without
    /// using the ordinary click-to-focus snap. Uses absolute animation time.
    pub fn tick(&mut self, view: &mut GlobeViewState, now: f64) -> Option<String> {
        self.tick_with_stop(view, now, None)
    }

    pub(super) fn at_station(&self, now: f64) -> bool {
        self.target
            .as_ref()
            .is_some_and(|e| e.id.starts_with("station-arrival-"))
            && self
                .flight
                .as_ref()
                .is_some_and(|f| now < f.started + f.duration + self.effective_dwell_seconds(f))
    }

    /// Seconds elapsed since arriving at the current stop (`None` while in transit or idle).
    pub(super) fn dwell_elapsed(&self, now: f64) -> Option<f64> {
        let flight = self.flight.as_ref()?;
        let elapsed = now - (flight.started + flight.duration);
        (elapsed >= 0.0).then_some(elapsed)
    }

    /// True if there is no active flight or the current stop's dwell period has elapsed.
    pub(super) fn dwell_finished(&self, now: f64) -> bool {
        self.flight.as_ref().is_none_or(|flight| {
            now >= flight.started + flight.duration + self.effective_dwell_seconds(flight)
        })
    }

    fn effective_dwell_seconds(&self, flight: &Flight) -> f64 {
        (f64::from(self.dwell_seconds) * flight.directive.dwell_multiplier).max(5.0)
    }

    pub(super) fn tick_with_stop(
        &mut self,
        view: &mut GlobeViewState,
        now: f64,
        station: Option<EventRecord>,
    ) -> Option<String> {
        self.tick_with_director(view, now, station.map(|e| (e, StopDirective::default())), None)
    }

    /// Advance the Follow Events camera with an optional preempting stop (e.g. quake arrival
    /// or breaking convergence) and an optional director callback invoked when the current
    /// dwell completes. Falls back to the baseline `EventTour` when the director returns `None`.
    pub(super) fn tick_with_director(
        &mut self,
        view: &mut GlobeViewState,
        now: f64,
        preempt: Option<(EventRecord, StopDirective)>,
        director_next: Option<(EventRecord, StopDirective)>,
    ) -> Option<String> {
        if !self.enabled {
            return None;
        }
        // Evaluate the old trajectory first so retargets have position AND
        // velocity continuity even when the feed arrives between frames.
        if let Some(flight) = &self.flight {
            let (pose, velocity) = flight.sample(now);
            apply(view, pose);
            self.velocity = velocity;
        }
        let next = preempt.or_else(|| {
            if self.at_station(now) {
                return None;
            }
            if self.dwell_finished(now) {
                if let Some(dir) = director_next {
                    self.tour.clear_pending();
                    return Some(dir);
                }
                if let Some(pending) = self.tour.take_pending() {
                    return Some((pending, StopDirective::default()));
                }
                self.tour
                    .next(self.target.as_ref().map(|e| e.id.as_str()))
                    .map(|e| (e, StopDirective::default()))
            } else if let Some(pending) = self.tour.take_pending() {
                Some((pending, StopDirective::default()))
            } else {
                None
            }
        });
        let selected = next.map(|(event, directive)| {
            if self.flight.is_none() {
                self.velocity = view_velocity(view);
            }
            let mut flight = Flight::new_with_directive(
                view,
                self.velocity,
                &event.id,
                event.location,
                now,
                directive,
            );
            flight.departure_label_opacity = self.event_label_opacity(now);
            self.flight = Some(flight);
            let id = event.id.clone();
            self.target = Some(event);
            id
        });
        if self.flight.is_some() {
            view.stop_motion();
        }
        selected
    }
}

fn pose(view: &GlobeViewState) -> Pose {
    let max_range = GlobeViewState::max_range_for_body(ActiveBody::Earth.radius_m());
    [
        view.target_lat.clamp(-89.5, 89.5),
        view.target_lon,
        view.range_m.clamp(MIN_CAMERA_RANGE_M, max_range).ln(),
        view.heading as f64,
        view.tilt as f64,
    ]
}

fn view_velocity(view: &GlobeViewState) -> Pose {
    let (sh, ch) = (view.heading as f64).sin_cos();
    let north_m = view.vel_pan_up_m * ch - view.vel_pan_right_m * sh;
    let east_m = view.vel_pan_up_m * sh + view.vel_pan_right_m * ch;
    let cos_lat = view.target_lat.to_radians().cos().abs().max(0.15);
    [
        north_m / 111_320.0,
        east_m / (111_320.0 * cos_lat),
        0.0,
        view.vel_heading as f64,
        view.vel_tilt as f64,
    ]
}

fn apply(view: &mut GlobeViewState, p: Pose) {
    let radius_m = ActiveBody::Earth.radius_m();
    let max_range = GlobeViewState::max_range_for_body(radius_m);
    let lat = p[0].clamp(-89.5, 89.5);
    let lon = wrap(p[1]);
    let range_m = p[2].exp().clamp(MIN_CAMERA_RANGE_M, max_range);
    let max_tilt = GlobeViewState::max_tilt_for_range(range_m, radius_m) as f64;
    let tilt = p[4].clamp(0.0, max_tilt);

    view.target_lat = lat;
    view.target_lon = lon;
    view.range_m = range_m;
    view.heading = p[3] as f32;
    view.tilt = tilt as f32;
    view.sync_legacy_from_unified();
}

fn local_zoom_for_range(range_m: f64) -> f32 {
    let half_m = range_m * 19.0_f64.to_radians().tan();
    let half_deg = (half_m / 111_320.0) as f32;
    if half_deg >= 4.5 {
        1.0
    } else if half_deg <= 0.005 {
        60.0
    } else {
        let t = ((4.5_f32.ln() - half_deg.ln()) / (4.5_f32.ln() - 0.005_f32.ln())).clamp(0.0, 1.0);
        (1.0_f32.ln() + t * (60.0_f32.ln() - 1.0_f32.ln())).exp()
    }
}

fn wrap(lon: f64) -> f64 {
    (lon + 180.0).rem_euclid(360.0) - 180.0
}

fn stop_hash(seed_id: &str, loc: GeoPoint) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in seed_id.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    for bits in [loc.lat.to_bits(), loc.lon.to_bits()] {
        h ^= u64::from(bits);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn hash_unit(h: u64, shift: u32) -> f64 {
    (((h >> shift) & 0xffff) as f64) / 65_536.0
}

impl Flight {
    #[cfg(test)]
    fn new(view: &GlobeViewState, velocity: Pose, location: GeoPoint, now: f64) -> Self {
        Self::new_with_directive(
            view,
            velocity,
            "test-stop",
            location,
            now,
            StopDirective::default(),
        )
    }

    fn new_with_directive(
        view: &GlobeViewState,
        velocity: Pose,
        seed_id: &str,
        location: GeoPoint,
        now: f64,
        mut directive: StopDirective,
    ) -> Self {
        directive.landing_range_m = directive
            .landing_range_m
            .clamp(MIN_LANDING_RANGE_M, MAX_LANDING_RANGE_M);
        directive.local_pitch = directive.local_pitch.clamp(0.35, 1.02);
        directive.dwell_multiplier = directive.dwell_multiplier.clamp(0.5, 2.0);

        let start = pose(view);
        let center = GeoPoint {
            lat: location.lat.clamp(-89.5, 89.5),
            lon: location.lon,
        };
        let lat = center.lat as f64;
        let lon = start[1] + wrap(center.lon as f64 - start[1]);

        // Deterministic per-stop cinematic variety: altitude profile, orbit
        // direction, viewing angle, and gentle regional pan drift.
        let h = stop_hash(seed_id, center);
        let u0 = hash_unit(h, 0);
        let u1 = hash_unit(h, 16);
        let u2 = hash_unit(h, 32);
        let u3 = hash_unit(h, 48);

        let base_range = directive.landing_range_m;
        let (landing_range_m, range_drift_amp, range_drift_rate, range_wave_amp, omega_r) =
            match h % 3 {
                // Profile 0 — Establishing Dive: arrive with regional context, then
                // smoothly dive down into crisp tactical terrain detail.
                0 => {
                    let r = (base_range * (1.15 + 0.35 * u0))
                        .clamp(28_000.0, MAX_LANDING_RANGE_M);
                    let drift_amp = -(0.52 + 0.36 * u1);
                    let drift_rate = -(0.042 + 0.020 * u2);
                    let wave_amp = -(0.14 + 0.08 * u3);
                    (r, drift_amp, drift_rate, wave_amp, 0.13)
                }
                // Profile 1 — Close-In Pull-Back Reveal: arrive tight over the event
                // and smoothly climb out to reveal the surrounding valley & coastline.
                1 => {
                    let r = (base_range * (0.42 + 0.24 * u0))
                        .clamp(MIN_LANDING_RANGE_M, 105_000.0);
                    let drift_amp = 0.62 + 0.34 * u1;
                    let drift_rate = 0.042 + 0.020 * u2;
                    let wave_amp = 0.12 + 0.07 * u3;
                    (r, drift_amp, drift_rate, wave_amp, 0.12)
                }
                // Profile 2 — Multi-Height Orbital Wave: arrive mid-altitude and
                // gracefully swoop across low and high heights as the camera orbits.
                _ => {
                    let r = (base_range * (0.75 + 0.35 * u0))
                        .clamp(20_000.0, 210_000.0);
                    let drift_amp = (u1 - 0.5) * 0.40;
                    let drift_rate = drift_amp * 0.05;
                    let wave_sign = if u2 < 0.5 { -1.0 } else { 1.0 };
                    let wave_amp = wave_sign * (0.34 + 0.16 * u3);
                    (r, drift_amp, drift_rate, wave_amp, 0.15)
                }
            };

        // Orbit heading rate & fresh arrival azimuth (alternating CW/CCW across stops).
        let orbit_dir = if (h >> 7) & 1 == 0 { 1.0 } else { -1.0 };
        let orbit_rate = orbit_dir * (0.055 + 0.032 * u1);
        let approach_swing = orbit_dir * (0.45 + 1.05 * u2);

        // Varied oblique viewing angle, coupled inversely with the height wave so
        // diving low tilts into dramatic 3D terrain relief while climbing tilts steeper.
        let landing_tilt = (directive.local_pitch + (u3 - 0.5) * 0.26).clamp(0.42, 0.96);
        let tilt_margin = (landing_tilt - MIN_TILT_RAD)
            .min(MAX_TILT_RAD - landing_tilt)
            .max(0.06);
        let tilt_sign = if range_wave_amp < 0.0 { 1.0 } else { -1.0 };
        let tilt_wave_amp = tilt_sign * (0.14 + 0.10 * u0).min(tilt_margin);
        let omega_t = 0.14;

        // Keep the orbital pivot locked dead-center on the event so the targeting
        // BEAM strikes the event directly while the camera orbits 360°, changes
        // altitude, and sweeps viewing angle around the surrounding region.
        let pan_lat_amp = 0.0;
        let pan_lon_amp = 0.0;
        let omega_lat = 0.0;
        let omega_lon = 0.0;

        let mut end = [
            lat,
            lon,
            landing_range_m.ln(),
            start[3] + approach_swing,
            landing_tilt,
        ];
        let duration = flight_duration(start, end);
        // Add subtle pre-roll into the dwell heading so arrival sweeps effortlessly into orbit.
        end[3] += orbit_rate * duration * 0.5;

        let final_velocity = [
            pan_lat_amp * omega_lat,
            pan_lon_amp * omega_lon,
            range_drift_rate + range_wave_amp * omega_r,
            orbit_rate,
            tilt_wave_amp * omega_t,
        ];

        // High-altitude cruise arc proportional to great-circle hop distance:
        // short hops stay close to the terrain; continental/transoceanic hops pull
        // smoothly out to orbital overview and flatten tilt before diving in.
        let km = great_circle_km(start[0], start[1], end[0], end[1]);
        let max_range = GlobeViewState::max_range_for_body(ActiveBody::Earth.radius_m());
        let start_range = start[2].exp();
        let high_endpoint = start_range.max(landing_range_m);
        let zoom_out = km > 40.0;
        let cruise_range = if zoom_out {
            (km * 1_650.0)
                .max(high_endpoint * 1.45)
                .clamp(high_endpoint, max_range * 0.65)
        } else {
            high_endpoint
        };
        let cruise_tilt = if zoom_out {
            let max_apex_tilt =
                GlobeViewState::max_tilt_for_range(cruise_range, ActiveBody::Earth.radius_m())
                    as f64;
            (start[4].min(end[4]) * 0.35).clamp(0.0, max_apex_tilt.min(0.22))
        } else {
            end[4]
        };

        Self {
            started: now,
            duration,
            start,
            end,
            initial_velocity: velocity,
            final_velocity,
            cruise_ln_range: cruise_range.ln(),
            cruise_tilt,
            zoom_out,
            orbit_center: center,
            orbit_rate,
            range_drift_amp,
            range_drift_rate,
            range_wave_amp,
            omega_r,
            tilt_wave_amp,
            omega_t,
            pan_lat_amp,
            pan_lon_amp,
            omega_lat,
            omega_lon,
            departure_label_opacity: 0.0,
            directive,
        }
    }

    fn sample(&self, now: f64) -> (Pose, Pose) {
        let elapsed = (now - self.started).max(0.0);
        if elapsed >= self.duration {
            let t = elapsed - self.duration;
            let mut p = self.end;
            let mut v = [0.0; 5];

            // Gentle regional Lissajous pan around the event.
            let ph_lat = self.omega_lat * t;
            let ph_lon = self.omega_lon * t;
            p[0] = self.end[0] + self.pan_lat_amp * ph_lat.sin();
            v[0] = self.pan_lat_amp * self.omega_lat * ph_lat.cos();
            p[1] = self.end[1] + self.pan_lon_amp * ph_lon.sin();
            v[1] = self.pan_lon_amp * self.omega_lon * ph_lon.cos();

            // Multi-height exploration: bounded smooth drift + height wave (exact C¹ at t=0).
            let mut ln_r = self.end[2];
            let mut v_ln_r = 0.0;
            if self.range_drift_amp.abs() > 1e-6 && self.range_drift_rate.abs() > 1e-9 {
                let u = self.range_drift_rate * t / self.range_drift_amp;
                let th = u.tanh();
                ln_r += self.range_drift_amp * th;
                v_ln_r += self.range_drift_rate * (1.0 - th * th);
            }
            if self.range_wave_amp.abs() > 1e-6 {
                let ph_r = self.omega_r * t;
                ln_r += self.range_wave_amp * ph_r.sin();
                v_ln_r += self.range_wave_amp * self.omega_r * ph_r.cos();
            }
            p[2] = ln_r;
            v[2] = v_ln_r;

            // Continuous 360° heading orbit around the region.
            p[3] = self.end[3] + self.orbit_rate * t;
            v[3] = self.orbit_rate;

            // Dynamic viewing-angle sweep coupled with height changes.
            let ph_t = self.omega_t * t;
            p[4] = self.end[4] + self.tilt_wave_amp * ph_t.sin();
            v[4] = self.tilt_wave_amp * self.omega_t * ph_t.cos();

            return (p, v);
        }

        let mut p = [0.0; 5];
        let mut v = [0.0; 5];
        for i in 0..5 {
            (p[i], v[i]) = curve(
                self.start[i],
                self.end[i],
                self.initial_velocity[i],
                self.final_velocity[i],
                elapsed,
                self.duration,
            );
        }
        if self.zoom_out {
            let widen_seconds = self.duration * 0.32;
            let (r_val, r_vel) = if elapsed < widen_seconds {
                curve(
                    self.start[2],
                    self.cruise_ln_range,
                    self.initial_velocity[2],
                    0.0,
                    elapsed,
                    widen_seconds,
                )
            } else {
                curve(
                    self.cruise_ln_range,
                    self.end[2],
                    0.0,
                    self.final_velocity[2],
                    elapsed - widen_seconds,
                    self.duration - widen_seconds,
                )
            };
            p[2] = r_val;
            v[2] = r_vel;

            let (t_val, t_vel) = if elapsed < widen_seconds {
                curve(
                    self.start[4],
                    self.cruise_tilt,
                    self.initial_velocity[4],
                    0.0,
                    elapsed,
                    widen_seconds,
                )
            } else {
                curve(
                    self.cruise_tilt,
                    self.end[4],
                    0.0,
                    self.final_velocity[4],
                    elapsed - widen_seconds,
                    self.duration - widen_seconds,
                )
            };
            p[4] = t_val;
            v[4] = t_vel;
        }
        (p, v)
    }
}

fn great_circle_km(lat0_deg: f64, lon0_deg: f64, lat1_deg: f64, lon1_deg: f64) -> f64 {
    let lat0 = lat0_deg.to_radians();
    let lat1 = lat1_deg.to_radians();
    let dlat = lat1 - lat0;
    let dlon = wrap(lon1_deg - lon0_deg).to_radians();
    let h = ((dlat * 0.5).sin().powi(2) + lat0.cos() * lat1.cos() * (dlon * 0.5).sin().powi(2))
        .clamp(0.0, 1.0);
    2.0 * 6371.0 * h.sqrt().asin()
}

/// Great-circle distance makes nearby/date-line/polar hops quick. A modest
/// allowance for large altitude changes keeps an initial close-by dive smooth.
fn flight_duration(start: Pose, end: Pose) -> f64 {
    let km = great_circle_km(start[0], start[1], end[0], end[1]);
    let travel =
        MIN_FLIGHT_SECONDS + (MAX_FLIGHT_SECONDS - MIN_FLIGHT_SECONDS) * (km / 6000.0).sqrt();
    let altitude = (end[2] - start[2]).abs() * 0.55;
    travel
        .max(altitude)
        .clamp(MIN_FLIGHT_SECONDS, MAX_FLIGHT_SECONDS)
}

/// Quintic Hermite: prescribed endpoint velocities and zero endpoint acceleration.
fn curve(a: f64, b: f64, va: f64, vb: f64, elapsed: f64, duration: f64) -> (f64, f64) {
    let t = (elapsed / duration).clamp(0.0, 1.0);
    let t2 = t * t;
    let t3 = t2 * t;
    let t4 = t3 * t;
    let t5 = t4 * t;
    let s = 10.0 * t3 - 15.0 * t4 + 6.0 * t5;
    let h0 = t - 6.0 * t3 + 8.0 * t4 - 3.0 * t5;
    let h1 = -4.0 * t3 + 7.0 * t4 - 3.0 * t5;
    let ds = 30.0 * t2 - 60.0 * t3 + 30.0 * t4;
    let dh0 = 1.0 - 18.0 * t2 + 32.0 * t3 - 15.0 * t4;
    let dh1 = -12.0 * t2 + 28.0 * t3 - 15.0 * t4;
    (
        a + (b - a) * s + duration * (va * h0 + vb * h1),
        (b - a) * ds / duration + va * dh0 + vb * dh1,
    )
}

#[cfg(test)]
#[path = "event_follow_tests.rs"]
mod tests;
