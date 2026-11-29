//! Keyless public geolocated event feeds: NASA EONET, GDACS, NOAA/NWS Severe Alerts, and EMSC Seismic.
//!
//! Runs on a single non-blocking background thread (3-minute cadence) so each
//! upstream fails independently without ever stalling the UI thread.

use crate::model::{AppModel, EventRecord, EventSeverity, GeoPoint, haversine_km};
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT, HeaderMap, HeaderValue, USER_AGENT};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const EONET_EVENT_PREFIX: &str = "eonet-";
pub const GDACS_EVENT_PREFIX: &str = "gdacs-";
pub const NWS_EVENT_PREFIX: &str = "nws-";
pub const EMSC_EVENT_PREFIX: &str = "emsc-";

const EONET_URL: &str = "https://eonet.gsfc.nasa.gov/api/v3/events?status=open&days=14&limit=60";
const GDACS_URL: &str =
    "https://www.gdacs.org/gdacsapi/api/events/geteventlist/SEARCH?alertlevel=Orange;Red;Green&eventlist=TC;FL;VO;WF;DR";
const NWS_URL: &str = "https://api.weather.gov/alerts/active?status=actual&message_type=alert";
const EMSC_URL: &str =
    "https://www.seismicportal.eu/fdsnws/event/1/query?format=json&limit=50&minmag=3.8";

const POLL_INTERVAL: Duration = Duration::from_secs(180);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const USER_AGENT_STR: &str = "(1kEE-Desktop/1.0, geospatial-osint)";

pub fn is_open_event_id(id: &str) -> bool {
    id.starts_with(EONET_EVENT_PREFIX)
        || id.starts_with(GDACS_EVENT_PREFIX)
        || id.starts_with(NWS_EVENT_PREFIX)
        || id.starts_with(EMSC_EVENT_PREFIX)
}

struct PollManager {
    active: Option<JoinHandle<OpenFeedOutcome>>,
    next_poll_at: Option<Instant>,
    shutdown: bool,
}

struct OpenFeedOutcome {
    events: Vec<EventRecord>,
    ok_sources: usize,
    counts: [usize; 4], // [eonet, gdacs, nws, emsc]
}

fn manager() -> &'static Mutex<PollManager> {
    static MANAGER: OnceLock<Mutex<PollManager>> = OnceLock::new();
    MANAGER.get_or_init(|| {
        Mutex::new(PollManager {
            active: None,
            next_poll_at: Some(Instant::now()),
            shutdown: false,
        })
    })
}

/// Advance the keyless open-events polling lifecycle (called every frame from `app.rs`).
pub fn tick(model: &mut AppModel) {
    let now = Instant::now();
    let mut finished = None;
    {
        let mut mgr = manager().lock().unwrap();
        if mgr.active.as_ref().is_some_and(|h| h.is_finished()) {
            finished = mgr.active.take();
        }
    }

    if let Some(handle) = finished {
        match handle.join() {
            Ok(outcome) => apply_outcome(model, outcome),
            Err(_) => {
                model.open_events_stream_status = "error".into();
                model.push_log("Open events poll worker panicked before returning data.".into());
            }
        }
    }

    let mut should_spawn = false;
    {
        let mut mgr = manager().lock().unwrap();
        if !mgr.shutdown && mgr.active.is_none() && now >= mgr.next_poll_at.unwrap_or(now) {
            should_spawn = true;
            mgr.next_poll_at = Some(now + POLL_INTERVAL);
        }
    }

    if should_spawn {
        let handle = thread::spawn(|| {
            let outcome = fetch_all();
            crate::app::request_repaint();
            outcome
        });
        let mut mgr = manager().lock().unwrap();
        if !mgr.shutdown {
            mgr.active = Some(handle);
            if model.open_events_stream_status == "idle" {
                model.open_events_stream_status = "syncing".into();
            }
        }
    }
}

pub fn shutdown() {
    let mut mgr = manager().lock().unwrap();
    mgr.shutdown = true;
    mgr.next_poll_at = None;
}

fn apply_outcome(model: &mut AppModel, outcome: OpenFeedOutcome) {
    if outcome.ok_sources == 0 {
        model.open_events_stream_status = "offline".into();
        return;
    }
    let prev_count = model
        .events
        .iter()
        .filter(|e| is_open_event_id(&e.id))
        .count();
    let usgs_locs: Vec<GeoPoint> = model
        .events
        .iter()
        .filter(|e| e.id.starts_with(crate::model::USGS_EVENT_PREFIX))
        .map(|e| e.location)
        .collect();
    // Skip EMSC earthquakes that duplicate an already-loaded USGS quake within 35 km.
    let mut events = outcome.events;
    events.retain(|e| {
        if !e.id.starts_with(EMSC_EVENT_PREFIX) {
            return true;
        }
        !usgs_locs
            .iter()
            .any(|&u| haversine_km(u, e.location) < 35.0)
    });
    let total = events.len();
    crate::event_store::upsert_events(&events);
    model.replace_open_events(events);
    let was_live = model.open_events_stream_status.starts_with("live");
    model.open_events_stream_status = format!("live ({total})");
    if !was_live || prev_count != total {
        let [eonet, gdacs, nws, emsc] = outcome.counts;
        model.push_log(format!(
            "Open event feeds synced {total} active events (EONET {eonet} · GDACS {gdacs} · NWS {nws} · EMSC {emsc})."
        ));
    }
}

fn fetch_all() -> OpenFeedOutcome {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(USER_AGENT_STR));
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/geo+json, application/json"),
    );
    let Ok(client) = Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .default_headers(headers)
        .build()
    else {
        return OpenFeedOutcome {
            events: Vec::new(),
            ok_sources: 0,
            counts: [0; 4],
        };
    };

    let mut events = Vec::new();
    let mut ok_sources = 0;
    let mut counts = [0usize; 4];

    if let Some(json) = get_json(&client, EONET_URL) {
        ok_sources += 1;
        let parsed = parse_eonet(&json);
        counts[0] = parsed.len();
        events.extend(parsed);
    }
    if let Some(json) = get_json(&client, GDACS_URL) {
        ok_sources += 1;
        let parsed = parse_gdacs(&json);
        counts[1] = parsed.len();
        events.extend(parsed);
    }
    if let Some(json) = get_json(&client, NWS_URL) {
        ok_sources += 1;
        let parsed = parse_nws(&json);
        counts[2] = parsed.len();
        events.extend(parsed);
    }
    if let Some(json) = get_json(&client, EMSC_URL) {
        ok_sources += 1;
        let parsed = parse_emsc(&json);
        counts[3] = parsed.len();
        events.extend(parsed);
    }

    OpenFeedOutcome {
        events,
        ok_sources,
        counts,
    }
}

fn get_json(client: &Client, url: &str) -> Option<Value> {
    let resp = client.get(url).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    serde_json::from_str(&resp.text().ok()?).ok()
}

fn geometry_centroid(geom: &Value) -> Option<GeoPoint> {
    let gtype = geom.get("type")?.as_str()?;
    let coords = geom.get("coordinates")?;
    match gtype {
        "Point" => pair_to_geo(coords),
        "Polygon" => ring_centroid(coords.as_array()?.first()?.as_array()?),
        "MultiPolygon" => {
            let first_poly = coords.as_array()?.first()?.as_array()?;
            ring_centroid(first_poly.first()?.as_array()?)
        }
        "LineString" => ring_centroid(coords.as_array()?),
        _ => None,
    }
}

fn pair_to_geo(val: &Value) -> Option<GeoPoint> {
    let arr = val.as_array()?;
    let lon = arr.first()?.as_f64()? as f32;
    let lat = arr.get(1)?.as_f64()? as f32;
    (lat.is_finite() && lon.is_finite() && lat.abs() <= 90.0 && lon.abs() <= 180.0)
        .then_some(GeoPoint { lat, lon })
}

fn ring_centroid(ring: &[Value]) -> Option<GeoPoint> {
    let mut sum_lat = 0.0_f64;
    let mut sum_lon = 0.0_f64;
    let mut count = 0usize;
    for pt in ring {
        if let Some(g) = pair_to_geo(pt) {
            sum_lat += f64::from(g.lat);
            sum_lon += f64::from(g.lon);
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    Some(GeoPoint {
        lat: (sum_lat / count as f64) as f32,
        lon: (sum_lon / count as f64) as f32,
    })
}

fn parse_eonet(root: &Value) -> Vec<EventRecord> {
    let Some(items) = root.get("events").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        let Some(raw_id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let id = format!("{EONET_EVENT_PREFIX}{raw_id}");
        if !seen.insert(id.clone()) {
            continue;
        }
        let Some(geoms) = item.get("geometry").and_then(Value::as_array) else {
            continue;
        };
        let Some(latest) = geoms.last() else {
            continue;
        };
        let Some(location) = geometry_centroid(latest) else {
            continue;
        };
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("NASA EONET Event")
            .trim()
            .to_owned();
        let cat_id = item
            .get("categories")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
            .and_then(|c| c.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let cat_title = item
            .get("categories")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
            .and_then(|c| c.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("Natural Event");
        let mag_val = latest.get("magnitudeValue").and_then(Value::as_f64);
        let mag_unit = latest
            .get("magnitudeUnit")
            .and_then(Value::as_str)
            .unwrap_or("");
        let severity = match cat_id {
            "volcanoes" | "severeStorms" | "floods" | "landslides" => EventSeverity::Elevated,
            "wildfires" => {
                if mag_val.is_some_and(|v| v >= 5_000.0) {
                    EventSeverity::Critical
                } else {
                    EventSeverity::Elevated
                }
            }
            _ => EventSeverity::Advisory,
        };
        let desc = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let mut summary_parts = vec![cat_title.to_owned()];
        if let Some(mv) = mag_val {
            if !mag_unit.is_empty() {
                summary_parts.push(format!("{mv:.0} {mag_unit}"));
            } else {
                summary_parts.push(format!("{mv:.1}"));
            }
        }
        if !desc.is_empty() {
            summary_parts.push(desc.to_owned());
        }
        let occurred_at = latest
            .get("date")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        out.push(EventRecord {
            id,
            title: title.clone(),
            summary: summary_parts.join(" · "),
            occurred_at,
            severity,
            location_name: title,
            location,
            source: "NASA EONET".into(),
            factal_brief: None,
        });
    }
    out
}

fn parse_gdacs(root: &Value) -> Vec<EventRecord> {
    let Some(features) = root.get("features").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut ranked: Vec<(u8, EventRecord)> = Vec::new();
    let mut seen = HashSet::new();
    for feat in features {
        let Some(props) = feat.get("properties") else {
            continue;
        };
        let is_current = match props.get("iscurrent") {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
            _ => true,
        };
        if !is_current {
            continue;
        }
        let location = feat
            .get("geometry")
            .and_then(geometry_centroid)
            .or_else(|| {
                let bb = feat.get("bbox")?.as_array()?;
                let w = bb.first()?.as_f64()? as f32;
                let s = bb.get(1)?.as_f64()? as f32;
                let e = bb.get(2)?.as_f64()? as f32;
                let n = bb.get(3)?.as_f64()? as f32;
                Some(GeoPoint {
                    lat: (s + n) * 0.5,
                    lon: (w + e) * 0.5,
                })
            });
        let Some(location) = location else {
            continue;
        };
        let ev_type = props
            .get("eventtype")
            .and_then(Value::as_str)
            .unwrap_or("EV");
        let ev_id = props
            .get("eventid")
            .and_then(|v| v.as_i64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_owned)))
            .unwrap_or_default();
        if ev_id.is_empty() {
            continue;
        }
        let id = format!("{GDACS_EVENT_PREFIX}{ev_type}-{ev_id}");
        if !seen.insert(id.clone()) {
            continue;
        }
        let alert = props
            .get("alertlevel")
            .and_then(Value::as_str)
            .unwrap_or("Green");
        let (rank, severity) = match alert.to_ascii_lowercase().as_str() {
            "red" => (3u8, EventSeverity::Critical),
            "orange" => (2u8, EventSeverity::Elevated),
            _ => (1u8, EventSeverity::Advisory),
        };
        let name = props
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| props.get("description").and_then(Value::as_str))
            .unwrap_or("GDACS Alert")
            .trim()
            .to_owned();
        let country = props
            .get("country")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let summary = props
            .get("htmldescription")
            .and_then(Value::as_str)
            .or_else(|| props.get("description").and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_owned();
        let occurred_at = props
            .get("todate")
            .or_else(|| props.get("fromdate"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        ranked.push((
            rank,
            EventRecord {
                id,
                title: format!("GDACS {alert} · {name}"),
                summary,
                occurred_at,
                severity,
                location_name: if country.is_empty() {
                    name
                } else {
                    country.to_owned()
                },
                location,
                source: "GDACS".into(),
                factal_brief: None,
            },
        ));
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.occurred_at.cmp(&a.1.occurred_at)));
    ranked.into_iter().take(40).map(|(_, e)| e).collect()
}

fn parse_nws(root: &Value) -> Vec<EventRecord> {
    let Some(features) = root.get("features").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut ranked: Vec<(u8, EventRecord)> = Vec::new();
    let mut seen = HashSet::new();
    for feat in features {
        let Some(geom) = feat.get("geometry").filter(|g| !g.is_null()) else {
            continue;
        };
        let Some(location) = geometry_centroid(geom) else {
            continue;
        };
        let Some(props) = feat.get("properties") else {
            continue;
        };
        let sev_str = props.get("severity").and_then(Value::as_str).unwrap_or("");
        let (rank, severity) = match sev_str {
            "Extreme" => (2u8, EventSeverity::Critical),
            "Severe" => (1u8, EventSeverity::Elevated),
            _ => continue,
        };
        let raw_id = props
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| feat.get("id").and_then(Value::as_str))
            .unwrap_or("");
        if raw_id.is_empty() {
            continue;
        }
        let id = format!("{NWS_EVENT_PREFIX}{}", short_hash_hex(raw_id));
        if !seen.insert(id.clone()) {
            continue;
        }
        let event_name = props
            .get("event")
            .and_then(Value::as_str)
            .unwrap_or("Severe Weather Alert")
            .trim();
        let area = props
            .get("areaDesc")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let headline = props
            .get("headline")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let title = if area.is_empty() {
            event_name.to_owned()
        } else {
            let short_area = area.split(';').take(2).collect::<Vec<_>>().join(", ");
            format!("{event_name} · {short_area}")
        };
        let summary = if !headline.is_empty() {
            headline.to_owned()
        } else {
            props
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(220)
                .collect()
        };
        let occurred_at = props
            .get("sent")
            .or_else(|| props.get("effective"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        ranked.push((
            rank,
            EventRecord {
                id,
                title,
                summary,
                occurred_at,
                severity,
                location_name: if area.is_empty() {
                    "United States".into()
                } else {
                    area.split(';').next().unwrap_or(area).trim().to_owned()
                },
                location,
                source: "NOAA NWS".into(),
                factal_brief: None,
            },
        ));
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.occurred_at.cmp(&a.1.occurred_at)));
    ranked.into_iter().take(50).map(|(_, e)| e).collect()
}

fn parse_emsc(root: &Value) -> Vec<EventRecord> {
    let Some(features) = root.get("features").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for feat in features {
        let Some(props) = feat.get("properties") else {
            continue;
        };
        let raw_id = props
            .get("unid")
            .and_then(Value::as_str)
            .or_else(|| feat.get("id").and_then(Value::as_str))
            .unwrap_or("");
        if raw_id.is_empty() {
            continue;
        }
        let id = format!("{EMSC_EVENT_PREFIX}{raw_id}");
        if !seen.insert(id.clone()) {
            continue;
        }
        let lat = props.get("lat").and_then(Value::as_f64);
        let lon = props.get("lon").and_then(Value::as_f64);
        let location = match (lat, lon) {
            (Some(la), Some(lo))
                if la.is_finite() && lo.is_finite() && la.abs() <= 90.0 && lo.abs() <= 180.0 =>
            {
                GeoPoint {
                    lat: la as f32,
                    lon: lo as f32,
                }
            }
            _ => match feat.get("geometry").and_then(geometry_centroid) {
                Some(g) => g,
                None => continue,
            },
        };
        let mag = props.get("mag").and_then(Value::as_f64).unwrap_or(0.0) as f32;
        if mag < 3.8 {
            continue;
        }
        let depth = props.get("depth").and_then(Value::as_f64).unwrap_or(0.0);
        let region = props
            .get("flynn_region")
            .and_then(Value::as_str)
            .unwrap_or("Unknown Region")
            .trim();
        let auth = props.get("auth").and_then(Value::as_str).unwrap_or("EMSC");
        let occurred_at = props
            .get("time")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let severity = if mag >= 6.0 {
            EventSeverity::Critical
        } else if mag >= 4.5 {
            EventSeverity::Elevated
        } else {
            EventSeverity::Advisory
        };
        out.push(EventRecord {
            id,
            title: format!("M{mag:.1} - {region}"),
            summary: format!("Depth {depth:.1} km · Agency {auth}"),
            occurred_at,
            severity,
            location_name: region.to_owned(),
            location,
            source: "EMSC".into(),
            factal_brief: None,
        });
    }
    out
}

fn short_hash_hex(input: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in input.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_eonet_gdacs_nws_and_emsc_payloads() {
        let eonet = json!({
            "events": [{
                "id": "EONET_26661",
                "title": "Wildfire Little Ridge, Highland, Virginia",
                "description": "12 Miles SW from Monterey, VA",
                "categories": [{"id": "wildfires", "title": "Wildfires"}],
                "geometry": [{
                    "magnitudeValue": 900.0,
                    "magnitudeUnit": "acres",
                    "date": "2026-11-21T23:15:00Z",
                    "type": "Point",
                    "coordinates": [-79.79, 38.31]
                }]
            }]
        });
        let e = parse_eonet(&eonet);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].id, "eonet-EONET_26661");
        assert_eq!(e[0].source, "NASA EONET");
        assert!((e[0].location.lat - 38.31).abs() < 1e-4);

        let gdacs = json!({
            "features": [{
                "geometry": {"type": "Point", "coordinates": [145.0, -33.5]},
                "properties": {
                    "eventtype": "WF",
                    "eventid": 1033859,
                    "name": "Forest fires in Australia",
                    "htmldescription": "Orange Forest fires in Australia",
                    "alertlevel": "Orange",
                    "iscurrent": "true",
                    "country": "Australia",
                    "todate": "2026-11-29T00:00:00Z"
                }
            }]
        });
        let g = parse_gdacs(&gdacs);
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].id, "gdacs-WF-1033859");
        assert_eq!(g[0].severity, EventSeverity::Elevated);

        let nws = json!({
            "features": [{
                "geometry": {"type": "Polygon", "coordinates": [[[-78.0, 35.0], [-77.0, 35.0], [-77.0, 36.0], [-78.0, 36.0]]]},
                "properties": {
                    "id": "urn:oid:test-1",
                    "event": "Tornado Warning",
                    "headline": "Tornado Warning issued by NWS",
                    "severity": "Extreme",
                    "areaDesc": "Duplin; Lenoir",
                    "sent": "2026-11-29T02:00:00Z"
                }
            }]
        });
        let n = parse_nws(&nws);
        assert_eq!(n.len(), 1);
        assert!(n[0].id.starts_with(NWS_EVENT_PREFIX));
        assert_eq!(n[0].severity, EventSeverity::Critical);
        assert!((n[0].location.lat - 35.5).abs() < 1e-4);
        assert!((n[0].location.lon - -77.5).abs() < 1e-4);

        let emsc = json!({
            "id": "20261129_0000091",
            "features": [{
                "id": "20261129_0000091",
                "geometry": {"type": "Point", "coordinates": [25.49, 34.54, -15.1]},
                "properties": {
                    "unid": "20261129_0000091",
                    "time": "2026-11-29T06:49:30Z",
                    "flynn_region": "CRETE, GREECE",
                    "lat": 34.54,
                    "lon": 25.49,
                    "depth": 15.1,
                    "auth": "NOA",
                    "mag": 4.8
                }
            }]
        });
        let m = parse_emsc(&emsc);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].id, "emsc-20261129_0000091");
        assert_eq!(m[0].title, "M4.8 - CRETE, GREECE");
        assert_eq!(m[0].severity, EventSeverity::Elevated);
    }
}
