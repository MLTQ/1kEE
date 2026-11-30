//! Seismic station inventory, phase-activation replay, and nearest-station
//! seismograph readout for continental 24-hour recaps.

use super::day::{self, DAY, Epoch, Inventory};
use super::source::{self, MAX_PICK_MS, MIN_PICK_MS, Picks};
use super::waveform::{Request, Seismogram};
use super::{Pick, StationId, locate};
use crate::model::convergence::parse_quake_magnitude;
use crate::model::{EventRecord, GeoPoint};
use chrono::{DateTime, SecondsFormat, Utc};
use crossbeam_channel::{Receiver, TryRecvError, unbounded};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const MAX_UNCACHED_DOWNLOADS: usize = 24;
const MAX_NEAREST_PICKED: usize = 8;
const MAX_NEAREST_INVENTORY_FALLBACK: usize = 6;
const MAX_WAVEFORM_CANDIDATES: usize = 6;
const MIN_CASCADE_WALL_S: f64 = 2.2;
const MAX_CASCADE_WALL_S: f64 = 4.5;
const MIN_READOUT_HOLD_WALL_S: f64 = 3.5;
const PREFETCH_LOOKAHEAD_WALL_S: f64 = 10.0;

pub(crate) const ACTIVATION_FLASH_WALL_S: f64 = 2.4;
pub(crate) const ACTIVATION_LINGER_WALL_S: f64 = 6.5;

#[derive(Clone, Debug)]
pub(crate) struct RecapQuakeSeed {
    pub event_id: String,
    pub usgs_id: Option<String>,
    pub title: String,
    pub epicenter: GeoPoint,
    pub origin_ms: i64,
    pub magnitude: Option<f32>,
}

#[derive(Clone, Debug)]
pub(crate) struct RecapArrival {
    pub station: StationId,
    pub point: GeoPoint,
    pub pick: Pick,
    pub distance_km: f64,
}

#[derive(Clone, Debug)]
pub(crate) struct NearestStation {
    pub station: StationId,
    pub point: GeoPoint,
    pub distance_km: f64,
    /// Published USGS phase pick if this station recorded an arrival; `None` for
    /// nearest-inventory fallback when phase picks are unavailable.
    pub pick: Option<Pick>,
    /// Center reference timestamp for the 120 s seismogram window (`pick.time_ms`
    /// when a pick exists, or estimated P arrival from catalog origin otherwise).
    pub reference_ms: i64,
}

pub(crate) struct RecapQuake {
    pub event_id: String,
    pub usgs_id: Option<String>,
    pub title: String,
    pub epicenter: GeoPoint,
    pub origin_ms: i64,
    pub magnitude: Option<f32>,
    raw_picks: Picks,
    /// Mapped arrivals sorted chronologically by `pick.time_ms`.
    pub arrivals: Vec<RecapArrival>,
    /// Distinct candidate stations nearest to the epicenter (picked stations first,
    /// then nearest inventory stations), sorted by great-circle distance.
    pub nearest_stations: Vec<NearestStation>,
    pub picks_loaded: bool,
}

impl RecapQuake {
    fn from_seed(seed: RecapQuakeSeed) -> Self {
        Self {
            event_id: seed.event_id,
            usgs_id: seed.usgs_id,
            title: seed.title,
            epicenter: seed.epicenter,
            origin_ms: seed.origin_ms,
            magnitude: seed.magnitude,
            raw_picks: Picks::new(),
            arrivals: Vec::new(),
            nearest_stations: Vec::new(),
            picks_loaded: false,
        }
    }

    pub fn max_pick_offset_ms(&self) -> i64 {
        self.arrivals
            .iter()
            .map(|a| (a.pick.time_ms - self.origin_ms).max(0))
            .max()
            .unwrap_or(0)
    }
}

enum Update {
    Inventory(Inventory),
    Picks {
        event_id: String,
        usgs_id: String,
        origin_ms: i64,
        epicenter: Option<GeoPoint>,
        picks: Picks,
        extra_stations: HashMap<StationId, GeoPoint>,
    },
    PickUnavailable {
        event_id: String,
    },
    Done,
}

/// Manages seismic stations, phase-arrival activations, and nearest-epicenter
/// seismograph playback during a continental daily recap that contains earthquakes.
pub(crate) struct RecapSeismic {
    pub sim_from: i64,
    pub sim_to: i64,
    pub wall_duration: f64,
    pub stations: Inventory,
    pub quakes: Vec<RecapQuake>,
    pub active_quake_idx: Option<usize>,
    pub active_candidate_idx: usize,
    active_switched_wall: Option<f64>,
    pub seismogram: Seismogram,
    prefetch_quake_idx: Option<usize>,
    prefetch_candidate_idx: usize,
    prefetch: Seismogram,
    inventory_ready: bool,
    updates: Option<Receiver<Update>>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for RecapSeismic {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl RecapSeismic {
    /// Create a deterministic recap seismic state without launching network threads
    /// (used by tests and as the base for `start`).
    pub(crate) fn new_offline(
        sim_from: i64,
        sim_to: i64,
        wall_duration: f64,
        seeds: Vec<RecapQuakeSeed>,
        seed_inventory: Option<&Inventory>,
    ) -> Self {
        let stations = seed_inventory
            .map(clone_inventory_epochs)
            .unwrap_or_default();
        let inventory_ready = !stations.is_empty();
        let mut state = Self {
            sim_from,
            sim_to,
            wall_duration: wall_duration.max(1.0),
            stations,
            quakes: seeds.into_iter().map(RecapQuake::from_seed).collect(),
            active_quake_idx: None,
            active_candidate_idx: 0,
            active_switched_wall: None,
            seismogram: Seismogram::default(),
            prefetch_quake_idx: None,
            prefetch_candidate_idx: 0,
            prefetch: Seismogram::default(),
            inventory_ready,
            updates: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        if !state.stations.is_empty() {
            state.rebuild_all_quakes();
        }
        state
    }

    /// Create and launch background inventory + USGS phase-arrival loading for the recap.
    pub(crate) fn start(
        sim_from: i64,
        sim_to: i64,
        wall_duration: f64,
        seeds: Vec<RecapQuakeSeed>,
        seed_inventory: Option<&Inventory>,
    ) -> Self {
        let mut state = Self::new_offline(
            sim_from,
            sim_to,
            wall_duration,
            seeds.clone(),
            seed_inventory,
        );
        let (tx, rx) = unbounded();
        state.updates = Some(rx);
        let cancelled = Arc::clone(&state.cancelled);
        std::thread::spawn(move || {
            let send = |update| {
                if tx.send(update).is_ok() {
                    crate::app::request_repaint();
                }
            };
            load_worker(sim_from, sim_to, seeds, &cancelled, &send);
            send(Update::Done);
        });
        state
    }

    pub fn loading(&self) -> bool {
        self.updates.is_some()
    }

    pub fn station_count(&self) -> usize {
        self.stations.len()
    }

    pub fn quake_count(&self) -> usize {
        self.quakes.len()
    }

    pub fn total_mapped_arrivals(&self) -> usize {
        self.quakes.iter().map(|q| q.arrivals.len()).sum()
    }

    pub fn active_quake(&self) -> Option<&RecapQuake> {
        self.quakes.get(self.active_quake_idx?)
    }

    pub fn active_nearest(&self) -> Option<&NearestStation> {
        let quake = self.active_quake()?;
        quake
            .nearest_stations
            .get(self.active_candidate_idx)
            .or_else(|| quake.nearest_stations.first())
    }

    pub fn origin_wall(&self, quake: &RecapQuake) -> f64 {
        let span = (self.sim_to - self.sim_from).max(1) as f64;
        let frac = ((quake.origin_ms as f64 / 1000.0 - self.sim_from as f64) / span).clamp(0.0, 1.0);
        frac * self.wall_duration
    }

    pub fn cascade_wall(&self, quake: &RecapQuake) -> f64 {
        if quake.arrivals.len() <= 1 {
            return 0.0;
        }
        let max_dt_s = (quake.max_pick_offset_ms() as f64 / 1000.0).max(1.0);
        let sim_rate = (self.sim_to - self.sim_from).max(1) as f64 / self.wall_duration.max(1.0);
        let natural_wall = max_dt_s / sim_rate;
        natural_wall.clamp(MIN_CASCADE_WALL_S, MAX_CASCADE_WALL_S)
    }

    pub fn arrival_trigger_wall(&self, quake: &RecapQuake, arrival: &RecapArrival) -> f64 {
        let origin = self.origin_wall(quake);
        let cascade = self.cascade_wall(quake);
        if cascade <= 0.0 {
            return origin;
        }
        let max_dt = quake.max_pick_offset_ms().max(1) as f64;
        let dt = (arrival.pick.time_ms - quake.origin_ms).max(0) as f64;
        origin + (dt / max_dt).clamp(0.0, 1.0) * cascade
    }

    pub fn active_quake_triggered(&self, wall_elapsed: f64) -> bool {
        self.active_quake()
            .is_some_and(|quake| wall_elapsed >= self.origin_wall(quake))
    }

    /// Animated playhead timestamp inside the active seismogram window while
    /// the selected earthquake's activations are replaying.
    pub fn readout_playhead_ms(&self, wall_elapsed: f64) -> Option<i64> {
        let quake = self.active_quake()?;
        let req = self.seismogram.request.as_ref()?;
        let origin_wall = self.origin_wall(quake);
        if wall_elapsed < origin_wall {
            return None;
        }
        let (from, to) = req.range(quake.origin_ms);
        let sweep_wall = (self.cascade_wall(quake) + 2.0).max(3.6);
        let frac = ((wall_elapsed - origin_wall) / sweep_wall).clamp(0.0, 1.0);
        Some(from + (frac * (to - from) as f64).round() as i64)
    }

    /// Most recently triggered arrival at `station_id` by `wall_elapsed` (for hover tooltip).
    pub fn latest_station_arrival(
        &self,
        station_id: &StationId,
        wall_elapsed: f64,
    ) -> Option<(&RecapQuake, &RecapArrival)> {
        let mut best: Option<(f64, &RecapQuake, &RecapArrival)> = None;
        for quake in &self.quakes {
            if wall_elapsed < self.origin_wall(quake) {
                continue;
            }
            for arrival in &quake.arrivals {
                if &arrival.station != station_id {
                    continue;
                }
                let trigger = self.arrival_trigger_wall(quake, arrival);
                if trigger <= wall_elapsed && best.as_ref().is_none_or(|(t, _, _)| trigger >= *t) {
                    best = Some((trigger, quake, arrival));
                }
            }
        }
        best.map(|(_, q, a)| (q, a))
    }

    /// Inject station inventory + picks deterministically in tests.
    #[cfg(test)]
    pub(crate) fn inject_data(
        &mut self,
        stations: Inventory,
        event_id: &str,
        origin_ms: i64,
        picks: Picks,
    ) {
        merge_inventory(&mut self.stations, stations);
        self.inventory_ready = !self.stations.is_empty();
        if let Some(quake) = self.quakes.iter_mut().find(|q| q.event_id == event_id) {
            quake.origin_ms = origin_ms;
            quake.raw_picks = picks;
            quake.picks_loaded = true;
        }
        self.rebuild_all_quakes();
    }

    pub(crate) fn poll(&mut self) {
        let mut inventory_changed = false;
        let mut dirty_quakes: Vec<usize> = Vec::new();
        while let Some(rx) = &self.updates {
            match rx.try_recv() {
                Ok(Update::Inventory(stations)) => {
                    merge_inventory(&mut self.stations, stations);
                    self.inventory_ready = !self.stations.is_empty();
                    inventory_changed = true;
                }
                Ok(Update::Picks {
                    event_id,
                    usgs_id,
                    origin_ms,
                    epicenter,
                    picks,
                    extra_stations,
                }) => {
                    for (id, point) in extra_stations {
                        let entry = self.stations.entry(id).or_default();
                        if entry.epochs.is_empty() {
                            entry.epochs.push(Epoch {
                                point,
                                start_ms: i64::MIN,
                                end_ms: i64::MAX,
                            });
                            inventory_changed = true;
                        }
                    }
                    if let Some(idx) = self.quakes.iter().position(|q| q.event_id == event_id) {
                        let quake = &mut self.quakes[idx];
                        quake.usgs_id = Some(usgs_id);
                        quake.origin_ms = origin_ms;
                        if let Some(point) = epicenter {
                            quake.epicenter = point;
                        }
                        quake.raw_picks = picks;
                        quake.picks_loaded = true;
                        dirty_quakes.push(idx);
                    }
                }
                Ok(Update::PickUnavailable { event_id }) => {
                    if let Some(idx) = self.quakes.iter().position(|q| q.event_id == event_id) {
                        self.quakes[idx].picks_loaded = true;
                        dirty_quakes.push(idx);
                    }
                }
                Ok(Update::Done) | Err(TryRecvError::Disconnected) => {
                    self.updates = None;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        if inventory_changed {
            self.rebuild_all_quakes();
        } else {
            dirty_quakes.sort_unstable();
            dirty_quakes.dedup();
            for idx in dirty_quakes {
                self.rebuild_quake(idx);
            }
        }
    }

    pub(crate) fn tick(&mut self, wall_elapsed: f64, ctx: Option<&egui::Context>) {
        self.poll();
        if self.quakes.is_empty() {
            return;
        }
        self.sync_active_quake(wall_elapsed);
        self.sync_seismogram_slots(wall_elapsed, ctx);
    }

    fn sync_active_quake(&mut self, wall_elapsed: f64) {
        // Find all quakes whose simulated origin time has been reached.
        let triggered: Vec<usize> = self
            .quakes
            .iter()
            .enumerate()
            .filter(|(_, q)| self.origin_wall(q) <= wall_elapsed)
            .map(|(idx, _)| idx)
            .collect();

        let desired = if triggered.is_empty() {
            // Standby on the first upcoming earthquake so its nearest station preloads early.
            0
        } else {
            let newest_idx = *triggered.last().unwrap();
            let newest_wall = self.origin_wall(&self.quakes[newest_idx]);
            // If multiple quakes burst within 0.6 wall seconds (~14 sim minutes), pick
            // the strongest (or most widely recorded) quake in that burst.
            let burst_best = triggered
                .iter()
                .copied()
                .filter(|&i| newest_wall - self.origin_wall(&self.quakes[i]) <= 0.6)
                .max_by(|&a, &b| {
                    let qa = &self.quakes[a];
                    let qb = &self.quakes[b];
                    qa.magnitude
                        .unwrap_or(-1.0)
                        .total_cmp(&qb.magnitude.unwrap_or(-1.0))
                        .then_with(|| qa.arrivals.len().cmp(&qb.arrivals.len()))
                        .then_with(|| a.cmp(&b))
                })
                .unwrap_or(newest_idx);

            match self.active_quake_idx {
                None => burst_best,
                Some(current) => {
                    if current == burst_best {
                        current
                    } else if self.origin_wall(&self.quakes[current]) > wall_elapsed {
                        // Previously in standby; switch immediately as soon as a quake triggers.
                        burst_best
                    } else {
                        let hold = wall_elapsed - self.active_switched_wall.unwrap_or(0.0);
                        let cur_mag = self.quakes[current].magnitude.unwrap_or(0.0);
                        let new_mag = self.quakes[burst_best].magnitude.unwrap_or(0.0);
                        let significantly_stronger = new_mag >= cur_mag + 0.5;
                        if hold >= MIN_READOUT_HOLD_WALL_S || significantly_stronger {
                            burst_best
                        } else {
                            current
                        }
                    }
                }
            }
        };

        let is_triggered = self.origin_wall(&self.quakes[desired]) <= wall_elapsed;
        if self.active_quake_idx != Some(desired) {
            if self.prefetch_quake_idx == Some(desired) {
                self.seismogram = std::mem::take(&mut self.prefetch);
                self.active_candidate_idx = self.prefetch_candidate_idx;
                self.prefetch_quake_idx = None;
                self.prefetch_candidate_idx = 0;
            } else {
                self.seismogram = Seismogram::default();
                self.active_candidate_idx = 0;
            }
            self.active_quake_idx = Some(desired);
            self.active_switched_wall = is_triggered.then_some(wall_elapsed);
        } else if is_triggered && self.active_switched_wall.is_none() {
            self.active_switched_wall = Some(wall_elapsed);
        }
    }

    fn sync_seismogram_slots(&mut self, wall_elapsed: f64, ctx: Option<&egui::Context>) {
        let now_ms = Utc::now().timestamp_millis();

        if let Some(idx) = self.active_quake_idx {
            // If a better nearest station arrived (e.g. USGS picks arrived after inventory
            // fallback) and we don't have samples yet, upgrade immediately to candidate 0.
            if !self.seismogram.has_samples()
                && let Some(first) = self.quakes[idx].nearest_stations.first()
            {
                let current_station = self
                    .seismogram
                    .request
                    .as_ref()
                    .map(|r| &r.station);
                if self.active_candidate_idx == 0 && current_station != Some(&first.station) {
                    select_candidate_into(&mut self.seismogram, &self.quakes[idx], 0);
                }
            }
            if self.seismogram.request.is_none() {
                select_candidate_into(
                    &mut self.seismogram,
                    &self.quakes[idx],
                    self.active_candidate_idx,
                );
            }
            if let Some(ctx) = ctx {
                self.seismogram.tick(ctx, now_ms);
            }
            // Automatically step to the next nearest station if the current station has no
            // archived vertical waveform data.
            if self.seismogram.is_finished_empty() {
                let limit = self.quakes[idx]
                    .nearest_stations
                    .len()
                    .min(MAX_WAVEFORM_CANDIDATES);
                if self.active_candidate_idx + 1 < limit {
                    self.active_candidate_idx += 1;
                    select_candidate_into(
                        &mut self.seismogram,
                        &self.quakes[idx],
                        self.active_candidate_idx,
                    );
                    if let Some(ctx) = ctx {
                        self.seismogram.tick(ctx, now_ms);
                    }
                }
            }
        }

        // Lookahead prefetch the next upcoming quake so switching is instantaneous.
        let next_idx = self
            .active_quake_idx
            .and_then(|idx| {
                let candidate = idx + 1;
                (candidate < self.quakes.len()).then_some(candidate)
            })
            .filter(|&next| {
                let dt = self.origin_wall(&self.quakes[next]) - wall_elapsed;
                dt > 0.0 && dt <= PREFETCH_LOOKAHEAD_WALL_S
            });

        if let Some(next) = next_idx {
            if self.prefetch_quake_idx != Some(next) {
                self.prefetch_quake_idx = Some(next);
                self.prefetch_candidate_idx = 0;
                self.prefetch = Seismogram::default();
            }
            if self.prefetch.request.is_none() {
                select_candidate_into(&mut self.prefetch, &self.quakes[next], self.prefetch_candidate_idx);
            }
            if let Some(ctx) = ctx {
                self.prefetch.tick(ctx, now_ms);
            }
            if self.prefetch.is_finished_empty() {
                let limit = self.quakes[next]
                    .nearest_stations
                    .len()
                    .min(MAX_WAVEFORM_CANDIDATES);
                if self.prefetch_candidate_idx + 1 < limit {
                    self.prefetch_candidate_idx += 1;
                    select_candidate_into(
                        &mut self.prefetch,
                        &self.quakes[next],
                        self.prefetch_candidate_idx,
                    );
                    if let Some(ctx) = ctx {
                        self.prefetch.tick(ctx, now_ms);
                    }
                }
            }
        }
    }

    fn rebuild_all_quakes(&mut self) {
        for idx in 0..self.quakes.len() {
            self.rebuild_quake(idx);
        }
    }

    fn rebuild_quake(&mut self, idx: usize) {
        let quake = &mut self.quakes[idx];
        let origin_ms = quake.origin_ms;
        let epicenter = quake.epicenter;

        let mut arrivals = Vec::new();
        let mut earliest_by_station: BTreeMap<StationId, (GeoPoint, f64, Pick)> = BTreeMap::new();

        for (station_id, picks) in &quake.raw_picks {
            let Some(station) = self.stations.get(station_id) else {
                continue;
            };
            let mut deduped = picks.clone();
            deduped.sort_by(|a, b| (a.time_ms, &a.phase).cmp(&(b.time_ms, &b.phase)));
            deduped.dedup_by(|a, b| a.time_ms == b.time_ms && a.phase == b.phase);
            for pick in deduped {
                if !(MIN_PICK_MS..=MAX_PICK_MS).contains(&(pick.time_ms - origin_ms)) {
                    continue;
                }
                let Some(point) = station
                    .location(pick.time_ms)
                    .or_else(|| station.location(origin_ms))
                    .or_else(|| station.any_location())
                else {
                    continue;
                };
                let distance_km = locate::distance_km(epicenter, point);
                let replace = earliest_by_station
                    .get(station_id)
                    .is_none_or(|(_, _, existing)| pick.time_ms < existing.time_ms);
                if replace {
                    earliest_by_station.insert(station_id.clone(), (point, distance_km, pick.clone()));
                }
                arrivals.push(RecapArrival {
                    station: station_id.clone(),
                    point,
                    pick,
                    distance_km,
                });
            }
        }

        arrivals.sort_by(|a, b| {
            (a.pick.time_ms, &a.station, &a.pick.phase).cmp(&(
                b.pick.time_ms,
                &b.station,
                &b.pick.phase,
            ))
        });

        let mut picked_nearest: Vec<NearestStation> = earliest_by_station
            .into_iter()
            .map(|(station, (point, distance_km, pick))| {
                let reference_ms = pick.time_ms;
                NearestStation {
                    station,
                    point,
                    distance_km,
                    pick: Some(pick),
                    reference_ms,
                }
            })
            .collect();
        picked_nearest.sort_by(|a, b| {
            a.distance_km
                .total_cmp(&b.distance_km)
                .then_with(|| a.reference_ms.cmp(&b.reference_ms))
                .then_with(|| a.station.cmp(&b.station))
        });
        picked_nearest.truncate(MAX_NEAREST_PICKED);

        // Also include nearest stations from the full global inventory as fallback in case
        // USGS has no phase-data product yet or picked stations lack archived waveforms.
        let mut seen: HashSet<StationId> = picked_nearest
            .iter()
            .map(|n| n.station.clone())
            .collect();
        let mut inv_best: Vec<(f64, StationId, GeoPoint)> = Vec::with_capacity(MAX_NEAREST_INVENTORY_FALLBACK + 1);
        for (id, station) in &self.stations {
            if seen.contains(id) {
                continue;
            }
            let Some(point) = station
                .location(origin_ms)
                .or_else(|| station.any_location())
            else {
                continue;
            };
            let dist = locate::distance_km(epicenter, point);
            if inv_best.len() < MAX_NEAREST_INVENTORY_FALLBACK
                || dist < inv_best.last().map_or(f64::INFINITY, |x| x.0)
            {
                let pos = inv_best.partition_point(|x| x.0 <= dist);
                inv_best.insert(pos, (dist, id.clone(), point));
                if inv_best.len() > MAX_NEAREST_INVENTORY_FALLBACK {
                    inv_best.pop();
                }
            }
        }
        for (distance_km, station, point) in inv_best {
            if seen.insert(station.clone()) {
                // Estimate P-wave travel time (~6 km/s) purely to center the 120s archive
                // fetch window; `pick: None` keeps the UI honest (no fabricated pick).
                let est_travel_ms = ((distance_km / 6.0).clamp(0.0, 1200.0) * 1000.0).round() as i64;
                picked_nearest.push(NearestStation {
                    station,
                    point,
                    distance_km,
                    pick: None,
                    reference_ms: origin_ms + est_travel_ms,
                });
            }
        }

        quake.arrivals = arrivals;
        quake.nearest_stations = picked_nearest;
    }
}

fn select_candidate_into(chart: &mut Seismogram, quake: &RecapQuake, candidate_idx: usize) {
    let Some(nearest) = quake.nearest_stations.get(candidate_idx) else {
        return;
    };
    let pick = nearest.pick.clone().unwrap_or_else(|| Pick {
        phase: "Origin".into(),
        time_ms: nearest.reference_ms,
        used: false,
    });
    let label = quake
        .usgs_id
        .as_deref()
        .map(|id| format!("USGS {id}"))
        .unwrap_or_else(|| quake.title.clone());
    chart.select(Request {
        station: nearest.station.clone(),
        arrival: Some((pick, label)),
    });
}

fn clone_inventory_epochs(src: &Inventory) -> Inventory {
    src.iter()
        .map(|(id, station)| (id.clone(), station.clone_epochs()))
        .collect()
}

fn merge_inventory(dst: &mut Inventory, src: Inventory) {
    for (id, mut station) in src {
        match dst.get_mut(&id) {
            Some(existing) => {
                for epoch in station.epochs.drain(..) {
                    let dup = existing.epochs.iter().any(|e| {
                        e.start_ms == epoch.start_ms
                            && e.end_ms == epoch.end_ms
                            && (e.point.lat - epoch.point.lat).abs() < 1e-4
                            && (e.point.lon - epoch.point.lon).abs() < 1e-4
                    });
                    if !dup {
                        existing.epochs.push(epoch);
                    }
                }
                existing
                    .epochs
                    .sort_by_key(|epoch| std::cmp::Reverse(epoch.start_ms));
            }
            None => {
                dst.insert(id, station);
            }
        }
    }
}

/// Extract earthquake records from a continent's 24-hour recap events.
pub(crate) fn extract_quake_seeds(events: &[(i64, EventRecord)]) -> Vec<RecapQuakeSeed> {
    let mut seeds: Vec<RecapQuakeSeed> = Vec::new();
    for (occurred_unix, event) in events {
        let usgs_id = extract_usgs_id(event);
        if !is_earthquake_event(event, usgs_id.is_some()) {
            continue;
        }
        let magnitude = parse_quake_magnitude(&event.title)
            .or_else(|| parse_quake_magnitude(&event.summary));
        let origin_ms = event
            .factal_brief
            .as_ref()
            .and_then(|b| b.occurred_at_raw.as_deref())
            .and_then(source::parse_utc)
            .map(|dt| dt.timestamp_millis())
            .unwrap_or(occurred_unix.saturating_mul(1000));
        let candidate = RecapQuakeSeed {
            event_id: event.id.clone(),
            usgs_id,
            title: event.title.clone(),
            epicenter: event.location,
            origin_ms,
            magnitude,
        };
        // Deduplicate co-located multi-source reports of the same earthquake
        // (e.g., USGS + EMSC or USGS + Factal within 75 km and 120 seconds).
        if let Some(existing) = seeds.iter_mut().find(|existing| {
            existing.origin_ms.abs_diff(candidate.origin_ms) <= 120_000
                && locate::distance_km(existing.epicenter, candidate.epicenter) <= 75.0
        }) {
            let prefer_candidate = (candidate.usgs_id.is_some() && existing.usgs_id.is_none())
                || (candidate.usgs_id.is_some() == existing.usgs_id.is_some()
                    && candidate.magnitude.unwrap_or(-1.0) > existing.magnitude.unwrap_or(-1.0));
            if prefer_candidate {
                *existing = candidate;
            }
        } else {
            seeds.push(candidate);
        }
    }
    seeds.sort_by(|a, b| a.origin_ms.cmp(&b.origin_ms).then_with(|| a.event_id.cmp(&b.event_id)));
    seeds
}

pub(crate) fn extract_usgs_id(event: &EventRecord) -> Option<String> {
    let raw = event
        .id
        .strip_prefix("hist-usgs-")
        .or_else(|| event.id.strip_prefix("usgs-"))
        .or_else(|| {
            event
                .factal_brief
                .as_ref()
                .and_then(|b| b.factal_id.strip_prefix("usgs-"))
        })?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()
        && trimmed.len() <= 48
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then(|| trimmed.to_owned())
}

fn is_earthquake_event(event: &EventRecord, has_usgs_id: bool) -> bool {
    if has_usgs_id
        || event.id.starts_with("emsc-")
        || event.id.starts_with("hist-emsc-")
        || event.source.eq_ignore_ascii_case("USGS")
        || event.source.eq_ignore_ascii_case("EMSC")
    {
        return true;
    }
    if let Some(brief) = &event.factal_brief {
        if brief
            .vertical
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("earthquake"))
            || brief
                .topics
                .iter()
                .any(|t| t.eq_ignore_ascii_case("earthquake"))
        {
            return true;
        }
    }
    if parse_quake_magnitude(&event.title).is_some() {
        return true;
    }
    event.title.to_ascii_lowercase().contains("earthquake")
}

fn load_worker(
    sim_from: i64,
    sim_to: i64,
    mut seeds: Vec<RecapQuakeSeed>,
    cancelled: &AtomicBool,
    send: &(impl Fn(Update) + Sync),
) {
    // 1. Load full global seismic station inventory (EarthScope + ORFEUS) for the
    //    UTC day(s) spanning [sim_from, sim_to]. SQLite cache makes repeat loads instant.
    let mut inventory = Inventory::new();
    let from_day = DateTime::from_timestamp(sim_from, 0)
        .unwrap_or_default()
        .date_naive();
    let to_day = DateTime::from_timestamp(sim_to, 0)
        .unwrap_or_default()
        .date_naive();
    let mut days = vec![from_day];
    if to_day != from_day {
        days.push(to_day);
    }
    for day in days {
        if cancelled.load(Ordering::Relaxed) {
            return;
        }
        let start = day.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp();
        let end = start + DAY;
        if let Ok(part) = day::load_inventory(start, end, cancelled, |_| {}) {
            merge_inventory(&mut inventory, part);
        }
    }
    let known_stations: HashSet<StationId> = inventory.keys().cloned().collect();
    if !inventory.is_empty() {
        send(Update::Inventory(inventory));
    }

    if cancelled.load(Ordering::Relaxed) {
        return;
    }

    // 2. If any earthquake in the recap came from a non-USGS source (EMSC/Factal),
    //    try a single USGS phase-data catalog query to associate its USGS event ID.
    let client = match source::client() {
        Ok(c) => c,
        Err(_) => return,
    };
    if seeds.iter().any(|s| s.usgs_id.is_none()) {
        if let Ok(catalog) = fetch_usgs_catalog(&client, sim_from - 120, sim_to + 120, cancelled) {
            for seed in seeds.iter_mut().filter(|s| s.usgs_id.is_none()) {
                if let Some(matched) = catalog.iter().min_by(|a, b| {
                    let da = locate::distance_km(seed.epicenter, a.epicenter);
                    let db = locate::distance_km(seed.epicenter, b.epicenter);
                    da.total_cmp(&db)
                }) {
                    if locate::distance_km(seed.epicenter, matched.epicenter) <= 100.0
                        && seed.origin_ms.abs_diff(matched.origin_ms) <= 180_000
                    {
                        seed.usgs_id = Some(matched.id.clone());
                    }
                }
            }
        }
    }

    // 3. Emit any cached phase picks immediately from SQLite before hitting the network.
    let mut uncached: Vec<RecapQuakeSeed> = Vec::new();
    for seed in seeds {
        if cancelled.load(Ordering::Relaxed) {
            return;
        }
        let Some(usgs_id) = seed.usgs_id.clone() else {
            send(Update::PickUnavailable {
                event_id: seed.event_id,
            });
            continue;
        };
        if let Some((origin_ms, picks)) = load_cached_picks(&usgs_id) {
            let extra_stations =
                fetch_missing_stations(&client, &picks, &known_stations, origin_ms, cancelled);
            send(Update::Picks {
                event_id: seed.event_id,
                usgs_id,
                origin_ms,
                epicenter: None,
                picks,
                extra_stations,
            });
        } else {
            uncached.push(seed);
        }
    }

    // 4. Prioritize uncached downloads: if there are many quakes, select the largest
    //    magnitudes first (up to MAX_UNCACHED_DOWNLOADS), then fetch in chronological
    //    order so early quakes in the 60s playback are ready first.
    if uncached.len() > MAX_UNCACHED_DOWNLOADS {
        uncached.sort_by(|a, b| {
            b.magnitude
                .unwrap_or(-1.0)
                .total_cmp(&a.magnitude.unwrap_or(-1.0))
                .then_with(|| a.origin_ms.cmp(&b.origin_ms))
        });
        for skipped in uncached.drain(MAX_UNCACHED_DOWNLOADS..) {
            send(Update::PickUnavailable {
                event_id: skipped.event_id,
            });
        }
        uncached.sort_by_key(|s| s.origin_ms);
    }

    for (idx, seed) in uncached.into_iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            return;
        }
        if idx > 0 {
            // Polite pacing between USGS detail/QuakeML fetches.
            for _ in 0..5 {
                if cancelled.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let Some(usgs_id) = seed.usgs_id else {
            continue;
        };
        match source::event_picks(&client, &usgs_id, cancelled) {
            Ok((_, origin, picks)) => {
                if let Ok(bytes) =
                    serde_json::to_vec(&(origin.time_ms, picks.iter().collect::<Vec<_>>()))
                {
                    day::cache::put(
                        &format!("phase/{usgs_id}"),
                        crate::event_store::now_unix(),
                        &bytes,
                    );
                }
                let extra_stations = fetch_missing_stations(
                    &client,
                    &picks,
                    &known_stations,
                    origin.time_ms,
                    cancelled,
                );
                send(Update::Picks {
                    event_id: seed.event_id,
                    usgs_id,
                    origin_ms: origin.time_ms,
                    epicenter: Some(origin.point),
                    picks,
                    extra_stations,
                });
            }
            Err(_) => {
                send(Update::PickUnavailable {
                    event_id: seed.event_id,
                });
            }
        }
    }
}

fn load_cached_picks(usgs_id: &str) -> Option<(i64, Picks)> {
    type CachedPicks = (i64, Vec<(StationId, Vec<Pick>)>);
    let bytes = day::cache::get_latest(&format!("phase/{usgs_id}"), 30 * DAY)?;
    let (origin_ms, picks) = serde_json::from_slice::<CachedPicks>(&bytes).ok()?;
    Some((origin_ms, picks.into_iter().collect()))
}

fn fetch_missing_stations(
    client: &reqwest::blocking::Client,
    picks: &Picks,
    known: &HashSet<StationId>,
    origin_ms: i64,
    cancelled: &AtomicBool,
) -> HashMap<StationId, GeoPoint> {
    let missing: Vec<StationId> = picks
        .keys()
        .filter(|id| !known.contains(*id))
        .cloned()
        .collect();
    if missing.is_empty() {
        return HashMap::new();
    }
    let Some(time) = DateTime::<Utc>::from_timestamp_millis(origin_ms) else {
        return HashMap::new();
    };
    let mut found = HashMap::new();
    for service in [source::STATIONS, source::EIDA_STATIONS] {
        let still_missing: Vec<StationId> = missing
            .iter()
            .filter(|id| !found.contains_key(*id))
            .cloned()
            .collect();
        if still_missing.is_empty() || cancelled.load(Ordering::Relaxed) {
            break;
        }
        for batch in still_missing.chunks(250) {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            if let Ok(result) = source::fetch_stations(client, service, batch, time) {
                for (id, sta) in result {
                    found.insert(id, sta.point);
                }
            }
        }
    }
    found
}

struct CatalogMatch {
    id: String,
    origin_ms: i64,
    epicenter: GeoPoint,
}

fn fetch_usgs_catalog(
    client: &reqwest::blocking::Client,
    from: i64,
    to: i64,
    cancelled: &AtomicBool,
) -> Result<Vec<CatalogMatch>, String> {
    source::check_active(cancelled)?;
    let start = DateTime::from_timestamp(from, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Secs, true);
    let end = DateTime::from_timestamp(to, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Secs, true);
    let query = client.get(source::USGS_QUERY).query(&[
        ("format", "geojson"),
        ("eventtype", "earthquake"),
        ("producttype", "phase-data"),
        ("orderby", "time-asc"),
        ("starttime", &start),
        ("endtime", &end),
        ("limit", "500"),
    ]);
    let body = source::read(query, "USGS recap catalog")?;
    if body.is_empty() {
        return Ok(Vec::new());
    }
    let json: serde_json::Value =
        serde_json::from_str(&body).map_err(|_| "Invalid USGS recap catalog.")?;
    let Some(features) = json["features"].as_array() else {
        return Ok(Vec::new());
    };
    let mut matches = Vec::new();
    for f in features {
        let Some(id) = f["id"].as_str() else { continue };
        let Some(origin_ms) = f["properties"]["time"].as_i64() else {
            continue;
        };
        let coords = &f["geometry"]["coordinates"];
        let Some(epicenter) = source::point(coords[1].as_f64(), coords[0].as_f64()) else {
            continue;
        };
        matches.push(CatalogMatch {
            id: id.to_owned(),
            origin_ms,
            epicenter,
        });
    }
    Ok(matches)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EventSeverity, FactalBrief};

    fn station_id(net: &str, code: &str) -> StationId {
        StationId {
            network: net.into(),
            code: code.into(),
        }
    }

    fn usgs_event(usgs_id: &str, title: &str, point: GeoPoint) -> EventRecord {
        EventRecord {
            id: format!("hist-usgs-{usgs_id}"),
            title: title.into(),
            summary: format!("Magnitude 5.0 earthquake near {usgs_id}"),
            severity: EventSeverity::Elevated,
            location_name: "Test".into(),
            location: point,
            source: "History".into(),
            occurred_at: "2026-11-30".into(),
            factal_brief: Some(FactalBrief {
                factal_id: format!("usgs-{usgs_id}"),
                severity_value: Some(2),
                occurred_at_raw: None,
                point_wkt: None,
                vertical: Some("Earthquake".into()),
                subvertical: None,
                topics: vec!["Earthquake".into()],
                content: None,
                raw_json_pretty: String::new(),
            }),
        }
    }

    fn inv_with(entries: &[(&str, &str, f32, f32)]) -> Inventory {
        let mut inv = Inventory::new();
        for &(net, code, lat, lon) in entries {
            inv.entry(station_id(net, code))
                .or_default()
                .epochs
                .push(Epoch {
                    point: GeoPoint { lat, lon },
                    start_ms: i64::MIN,
                    end_ms: i64::MAX,
                });
        }
        inv
    }

    #[test]
    fn selects_nearest_station_to_epicenter_and_falls_back_when_waveform_empty() {
        let sim_from = 1_800_000_000_i64;
        let sim_to = sim_from + DAY;
        let origin_s = sim_from + DAY / 4; // 15s into 60s recap
        let origin_ms = origin_s * 1000;
        let epicenter = GeoPoint {
            lat: 35.70,
            lon: -117.60,
        };
        let events = vec![(origin_s, usgs_event("ci1234", "M 5.4 - Ridgecrest, CA", epicenter))];
        let seeds = extract_quake_seeds(&events);
        assert_eq!(seeds.len(), 1);
        assert_eq!(seeds[0].usgs_id.as_deref(), Some("ci1234"));

        let inv = inv_with(&[
            ("CI", "FAR", 37.50, -119.50),
            ("CI", "NEAR", 35.75, -117.62),
            ("CI", "MID", 36.10, -117.90),
            ("CI", "QUIET", 35.71, -117.61), // closer than NEAR, no picks -> fallback after picked
        ]);
        let picks = BTreeMap::from([
            (
                station_id("CI", "FAR"),
                vec![Pick {
                    phase: "P".into(),
                    time_ms: origin_ms + 38_000,
                    used: true,
                }],
            ),
            (
                station_id("CI", "NEAR"),
                vec![
                    Pick {
                        phase: "Pg".into(),
                        time_ms: origin_ms + 3_000,
                        used: true,
                    },
                    Pick {
                        phase: "Sg".into(),
                        time_ms: origin_ms + 5_500,
                        used: true,
                    },
                ],
            ),
            (
                station_id("CI", "MID"),
                vec![Pick {
                    phase: "Pg".into(),
                    time_ms: origin_ms + 11_000,
                    used: true,
                }],
            ),
        ]);

        let mut seismic = RecapSeismic::new_offline(sim_from, sim_to, 60.0, seeds, None);
        seismic.inject_data(inv, "hist-usgs-ci1234", origin_ms, picks);

        // Picked stations ordered nearest-first, followed by nearest unpicked inventory station.
        let nearest = &seismic.quakes[0].nearest_stations;
        assert_eq!(nearest[0].station, station_id("CI", "NEAR"));
        assert!(nearest[0].pick.is_some());
        assert_eq!(nearest[1].station, station_id("CI", "MID"));
        assert_eq!(nearest[2].station, station_id("CI", "FAR"));
        assert_eq!(nearest[3].station, station_id("CI", "QUIET"));
        assert!(nearest[3].pick.is_none());

        // Tick before origin -> standby on quake 0, nearest station CI.NEAR selected.
        seismic.tick(5.0, None);
        assert_eq!(seismic.active_quake_idx, Some(0));
        assert!(!seismic.active_quake_triggered(5.0));
        assert_eq!(
            seismic.seismogram.request.as_ref().unwrap().station,
            station_id("CI", "NEAR")
        );
        assert!(seismic.readout_playhead_ms(5.0).is_none());

        // Simulate CI.NEAR returning no archived vertical samples -> automatically falls back to CI.MID!
        seismic.seismogram.finished = true;
        seismic.tick(15.5, None);
        assert!(seismic.active_quake_triggered(15.5));
        assert_eq!(seismic.active_candidate_idx, 1);
        assert_eq!(
            seismic.seismogram.request.as_ref().unwrap().station,
            station_id("CI", "MID")
        );
        assert!(seismic.readout_playhead_ms(15.5).is_some());

        // Check activation cascade order: NEAR fires before MID fires before FAR.
        let q = &seismic.quakes[0];
        let t_near = seismic.arrival_trigger_wall(q, &q.arrivals[0]);
        let t_mid = seismic.arrival_trigger_wall(q, &q.arrivals[2]);
        let t_far = seismic.arrival_trigger_wall(q, &q.arrivals[3]);
        assert!(t_near < t_mid && t_mid < t_far);
        assert!(t_far - t_near >= 1.5, "cascade spreads local arrivals visibly");
    }

    #[test]
    fn switches_seismograph_across_multiple_earthquakes_during_recap() {
        let sim_from = 1_800_000_000_i64;
        let sim_to = sim_from + DAY;
        let q1_s = sim_from + DAY / 6; // 10s
        let q2_s = sim_from + DAY / 2; // 30s
        let p1 = GeoPoint { lat: 34.0, lon: -118.0 };
        let p2 = GeoPoint { lat: 61.2, lon: -149.9 };
        let events = vec![
            (q1_s, usgs_event("ci1", "M 3.8 - Los Angeles, CA", p1)),
            (q2_s, usgs_event("ak2", "M 5.9 - Anchorage, AK", p2)),
        ];
        let seeds = extract_quake_seeds(&events);
        let inv = inv_with(&[
            ("CI", "LA1", 34.02, -118.01),
            ("AK", "ANC", 61.21, -149.88),
        ]);
        let mut seismic = RecapSeismic::new_offline(sim_from, sim_to, 60.0, seeds, Some(&inv));
        seismic.tick(11.0, None);
        assert_eq!(seismic.active_quake_idx, Some(0));
        assert_eq!(
            seismic.active_nearest().unwrap().station,
            station_id("CI", "LA1")
        );
        // At 22s (8s before q2 at 30s), prefetch starts loading q2's nearest station!
        seismic.tick(22.0, None);
        assert_eq!(seismic.prefetch_quake_idx, Some(1));
        assert_eq!(
            seismic.prefetch.request.as_ref().unwrap().station,
            station_id("AK", "ANC")
        );
        // At 30.1s, q2 triggers and swaps in the prefetched seismogram!
        seismic.tick(30.1, None);
        assert_eq!(seismic.active_quake_idx, Some(1));
        assert_eq!(
            seismic.seismogram.request.as_ref().unwrap().station,
            station_id("AK", "ANC")
        );
    }

    #[test]
    fn ignores_non_earthquake_events_and_deduplicates_multi_source_quakes() {
        let sim_from = 1_800_000_000_i64;
        let p = GeoPoint { lat: 38.0, lon: 23.7 };
        let non_quake = EventRecord {
            id: "factal-99".into(),
            title: "Power outage in Athens".into(),
            summary: "Grid disruption reported".into(),
            severity: EventSeverity::Elevated,
            location_name: "Athens".into(),
            location: p,
            source: "Factal".into(),
            occurred_at: "2026-11-30".into(),
            factal_brief: None,
        };
        let emsc = EventRecord {
            id: "emsc-20261130_001".into(),
            title: "M4.8 - GREECE".into(),
            summary: "Depth 10.0 km".into(),
            severity: EventSeverity::Elevated,
            location_name: "GREECE".into(),
            location: GeoPoint { lat: 38.05, lon: 23.72 },
            source: "EMSC".into(),
            occurred_at: "2026-11-30".into(),
            factal_brief: None,
        };
        let usgs = usgs_event("us7000abc", "M 4.9 - 5 km N of Athens, Greece", p);
        let seeds = extract_quake_seeds(&[
            (sim_from + 100, non_quake),
            (sim_from + 200, emsc),
            (sim_from + 205, usgs),
        ]);
        assert_eq!(seeds.len(), 1);
        assert_eq!(seeds[0].usgs_id.as_deref(), Some("us7000abc"));
    }
}
