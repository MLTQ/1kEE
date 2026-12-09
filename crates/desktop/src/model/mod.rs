pub mod admin;
mod arcgis;
mod asset_inventory;
mod cameras;
pub mod clock;
pub mod convergence;
mod recap_regions;
mod events;
mod event_follow;
mod flights;
pub mod follow_recap;
mod geo;
pub mod gravity;
pub mod sar;
mod geojson_layer;
mod kml_layer;
pub mod replay;
pub(crate) mod seismic;
mod vessels;

pub use crate::deflock_source::DeflockAlprLocation;
pub use crate::fire_source::FireDetection;
pub use arcgis::*;
pub use cameras::*;
pub use events::*;
pub use flights::*;
pub use geo::*;
pub use geojson_layer::*;
pub use replay::{ActiveFlare, ReplayState};
pub use vessels::*;

use crate::city_catalog;
use crate::osm_ingest::OsmInventory;
use crate::panels::world_map::global_weather;
use crate::settings_store;
use crate::stellar_time;
use crate::terrain_assets::TerrainInventory;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveBody {
    Earth,
    Moon,
    Mars,
}

impl ActiveBody {
    /// Mean volumetric sphere radius in metres for unified 3D ECEF projection.
    pub const fn radius_m(self) -> f64 {
        match self {
            Self::Earth => 6_371_008.8,
            Self::Moon => 1_737_400.0,
            Self::Mars => 3_389_500.0,
        }
    }
}

impl Default for ActiveBody {
    fn default() -> Self {
        ActiveBody::Earth
    }
}

/// GPU analytical terrain relief shader mode (Atlas / Target DEM).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TerrainAnalysisMode {
    #[default]
    None = 0,
    Slope = 1,
    Aspect = 2,
    Ridgeline = 3,
}

impl TerrainAnalysisMode {
    pub const ALL: &'static [Self] = &[Self::None, Self::Slope, Self::Aspect, Self::Ridgeline];
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "Off",
            Self::Slope => "Slope",
            Self::Aspect => "Aspect",
            Self::Ridgeline => "Ridgelines",
        }
    }
}

pub struct AppModel {
    pub(crate) target: crate::target_mode::TargetMode,
    pub point_cloud: crate::panels::world_map::point_cloud_layer::PointCloudLayerState,
    pub events: Vec<EventRecord>,
    pub cameras: Vec<CameraFeed>,
    pub camera_health: CameraHealthTracker,
    /// Live AIS vessel positions; refreshed periodically by `moving_tracks`.
    pub tracks: Arc<Vec<MovingTrack>>,
    /// Live ADS-B flight positions; refreshed periodically by `flight_tracks`.
    pub flights: Arc<Vec<FlightTrack>>,
    pub selected_event_id: Option<String>,
    pub selected_camera_id: Option<String>,
    /// Whether the selected camera's floating live-feed window is open.
    pub camera_feed_window_open: bool,
    /// MMSI string of the currently-selected vessel (for detail panel).
    pub selected_track_mmsi: Option<u64>,
    /// ICAO24 hex of the currently-selected flight (for detail panel).
    pub selected_flight_icao24: Option<String>,
    pub globe_view: GlobeViewState,
    pub event_follow: event_follow::EventFollow,
    pub follow_recaps: follow_recap::FollowRecaps,
    pub follow_director: settings_store::FollowDirectorSettings,
    pub convergence: convergence::ConvergenceState,
    pub master_clock: clock::MasterClock,
    pub agent_voice: crate::narrator::AgentVoiceSettings,
    pub agent_annotations: Vec<crate::agent_harness::AgentAnnotation>,
    pub agent_harness_status: String,
    pub agent_director_status: String,
    pub agent_director_last_action: String,
    pub agent_director_last_thought: String,
    pub agent_director_detected_models: Vec<String>,
    pub agent_director_nudge_input: String,
    pub pending_director_step: bool,
    pub pending_director_detect: bool,
    pub pending_director_nudge: Option<String>,
    pub narrator_status: String,
    pub pending_test_narration: Option<String>,
    pub active_narrator_caption: Option<(String, String)>,
    pub focused_city_id: Option<String>,
    /// Session-only clean window capture; content layers and open briefs stay visible.
    pub obs_view: bool,
    pub show_layer_drawer: bool,
    pub show_event_list: bool,
    pub active_body: ActiveBody,
    pub map_theme: crate::theme::MapTheme,
    pub atlas_style: crate::atlas_style::AtlasStyle,
    pub show_loading_animation: bool,
    pub show_event_markers: bool,
    pub(crate) seismic: seismic::SeismicLayer,
    pub show_camera_markers: bool,
    /// Optional proximity overlay, not evidence of a camera recording an event.
    pub show_camera_links: bool,
    marker_scale: f32,
    pub show_coastlines: bool,
    pub show_graticule: bool,
    pub show_major_roads: bool,
    pub show_minor_roads: bool,
    pub show_water: bool,
    pub show_beam: bool,
    pub show_bathymetry: bool,
    /// Optional SWOT marine vertical gravity gradient, independent of depth.
    pub show_swot_gravity: bool,
    pub gravity: gravity::GravityState,
    pub sar: sar::SarState,
    pub insar: sar::InsarState,
    pub vdi: sar::VdiState,
    /// Optional server-rendered hillshade projected into the local map.
    pub show_hillshade: bool,
    pub hillshade_source: crate::hillshade_source::Source,
    pub show_contours: bool,
    pub contour_occlusion: bool,
    pub tanaka_contours: bool,
    pub show_contour_labels: bool,
    pub terrain_analysis_mode: TerrainAnalysisMode,
    pub viewshed: crate::panels::world_map::viewshed::ViewshedState,
    pub poster_export: crate::panels::world_map::poster_export::PosterExportConfig,
    /// Saved multiplier used only when an older settings file has no physical
    /// pixel-width value. Keeping it preserves pre-slider visual output.
    legacy_contour_stroke_scale: f32,
    /// Operator-selected primary contour width in physical pixels. `None`
    /// selects the legacy multiplier compatibility path above.
    contour_stroke_width_px: Option<f32>,
    pub show_trees: bool,
    pub show_buildings: bool,
    pub show_admin: bool,
    pub admin_options: admin::AdminOptions,
    // Infrastructure layers
    pub show_power: bool,
    pub show_rail: bool,
    pub show_platforms: bool,
    pub platform_filters: tile_archive::platforms::Filter,
    pub show_pipeline: bool,
    pub pipeline_filters: tile_archive::pipelines::Filter,
    pub pipeline_capacity: bool,
    pub pipeline_osm: bool,
    pub show_aeroway: bool,
    pub show_military: bool,
    pub show_comm: bool,
    pub show_industrial: bool,
    pub show_port: bool,
    pub show_government: bool,
    pub show_surveillance: bool,
    pub show_ships: bool,
    pub show_flights: bool,
    pub transit: crate::transit::Transit,
    pub show_stellar_correspondence: bool,
    // ── Stellar Observatory ───────────────────────────────────────────────────
    /// Julian Date for the stellar/planet layer (updated by live mode or animation).
    pub stellar_jd: f64,
    /// When true, `stellar_jd` tracks the real-time system clock each frame.
    pub stellar_live: bool,
    /// Animation speed in JD per real second (0.0 = paused).
    pub stellar_anim_speed: f64,
    /// Whether the Stellar Observatory floating panel is open.
    pub stellar_observatory_open: bool,
    /// Apply IAU 1976 precession to star coordinates from J2000.0 to `stellar_jd`.
    pub stellar_precess: bool,
    /// Show Sun, Moon, and planets as geographic positions.
    pub show_planets: bool,
    /// Draw planet ground tracks.
    pub show_planet_trails: bool,
    /// Trail length in years (0.0 = use each planet's default).
    pub planet_trail_years: f32,
    /// User-uploaded vector overlay layers (GeoJSON, KML, or KMZ).
    pub geojson_layers: Vec<GeoJsonLayer>,
    pub(crate) lidar: crate::lidar_catalog::Layer,
    pub satellite_layers: Vec<crate::panels::world_map::satellite_layer::SatelliteLayer>,
    pub global_weather: global_weather::GlobalWeather,
    /// ArcGIS FeatureServer sources added by the user.
    pub arcgis_sources: Vec<ArcGisSourceRef>,
    /// Merged features from all enabled source/layer combos (refreshed each frame).
    pub arcgis_features: Arc<Vec<ArcGisFeature>>,
    /// Selected feature for the detail panel: (source_url, object_id).
    pub selected_arcgis_feature: Option<(String, i64)>,
    /// Public DeFlock-compatible ALPR locations loaded from the local cache or
    /// a transparent OpenStreetMap refresh.
    pub deflock_alpr_locations: Arc<Vec<DeflockAlprLocation>>,
    /// User-downloaded Flock positions, with their own provenance and filters.
    pub flock: crate::flock_source::Source,
    pub buildout: crate::buildout::Source,
    pub(crate) ghostmaps: crate::ghostmaps::Source,
    /// Optional public ALPR overlay. It remains off until the operator enables it.
    pub show_deflock_alprs: bool,
    /// Human-readable cache/refresh state for the public ALPR source.
    pub deflock_status: String,
    /// Monotonically changes whenever the ALPR Arc snapshot is replaced. Mesh
    /// caches use this instead of an allocation address, which can be reused.
    deflock_snapshot_revision: u64,
    /// TeleGeography submarine cable routes and landing points, held as ordinary
    /// overlay layers so they reuse the uploaded-layer renderer.
    pub submarine_cable_layers: Arc<Vec<GeoJsonLayer>>,
    /// Optional public cable overlay. It remains off until the operator enables
    /// it, and nothing is fetched until then.
    pub show_submarine_cables: bool,
    /// Human-readable cache/refresh state for the submarine cable source.
    pub submarine_cable_status: String,
    /// Landing point shown in the detail panel, as an index into
    /// `submarine_cables::catalog().landings` (and the landing layer).
    pub selected_landing_point: Option<usize>,
    /// NASA FIRMS active-fire detections from the last 24 hours.
    pub active_fires: Arc<Vec<FireDetection>>,
    /// Optional public active-fire overlay. Off until the operator enables it.
    pub show_active_fires: bool,
    /// Human-readable cache/refresh state for the active-fire source.
    pub fire_status: String,
    /// Monotonically changes whenever the fire Arc snapshot is replaced. Mesh
    /// caches use this instead of an allocation address, which can be reused.
    fire_snapshot_revision: u64,
    /// Increments whenever camera data that contributes to nearby-camera
    /// records changes. It is intentionally private so cache invalidation stays
    /// coupled to the mutation methods below.
    camera_registry_revision: u64,
    nearby_camera_cache: RefCell<Option<NearbyCameraCache>>,
    pub selected_root: Option<PathBuf>,
    pub settings_open: bool,
    /// Session-only host settings for the Gruve map surface.
    pub shared_map_port: Option<u16>,
    pub share_map: bool,
    pub factal_brief_open: bool,
    pub factal_api_key: String,
    pub windy_webcams_api_key: String,
    pub ny511_api_key: String,
    pub eyes_on_enabled: bool,
    pub open_public_cameras_enabled: bool,
    pub eyes_on_country_code: String,
    pub eyes_on_requests_per_minute: u16,
    pub aisstream_api_key: String,
    pub settings_asset_root: String,
    pub settings_data_root: String,
    pub settings_derived_root: String,
    pub settings_srtm_root: String,
    pub settings_planet_path: String,
    pub settings_gdal_bin_dir: String,
    pub settings_osmium_bin_dir: String,
    pub settings_prefer_overpass: bool,
    pub settings_threedep_enabled: bool,
    pub settings_threedep_cache_budget_gb: f32,
    pub settings_local_contour_vram_budget_gb: f32,
    pub city_filter: String,
    pub selected_city_ids: BTreeSet<String>,
    pub activity_log: Vec<String>,
    pub factal_stream_status: String,
    pub usgs_stream_status: String,
    pub open_events_stream_status: String,
    pub camera_registry_status: String,
    /// True while a background camera registry poll is discovering or checking feeds.
    pub camera_registry_scanning: bool,
    /// Normalized progress for the active camera scan.
    pub camera_registry_progress: f32,
    /// Human-readable phase/counter text shown beside the scan progress bar.
    pub camera_registry_progress_label: String,
    // ── Replay mode ──────────────────────────────────────────────────────────
    pub replay_mode: bool,
    /// Start of the replay window (unix seconds).
    pub replay_from_unix: i64,
    /// End of the replay window (unix seconds, ≤ now).
    pub replay_to_unix: i64,
    /// Edit buffer for the "from" date text input (kept in sync with replay_from_unix).
    pub replay_from_str: String,
    /// Edit buffer for the "to" date text input (kept in sync with replay_to_unix).
    pub replay_to_str: String,
    /// Wall-clock duration of the full replay in seconds (60–300).
    pub replay_duration_secs: u32,
    pub replay_state: Option<ReplayState>,
    pub(crate) station_day: Option<crate::station_replay::day::StationDay>,
    /// Human-readable status for the history backfill fetch.
    pub replay_history_status: String,
    pub terrain_inventory: TerrainInventory,
    pub osm_inventory: OsmInventory,
    asset_scan: asset_inventory::Scan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NearbyCameraCacheKey {
    selected_event_location: Option<(u32, u32)>,
    radius_km_bits: u32,
    registry_revision: u64,
}

struct NearbyCameraCache {
    key: NearbyCameraCacheKey,
    cameras: Arc<Vec<NearbyCamera>>,
}

impl AppModel {
    pub fn new() -> Self {
        let app_settings = settings_store::load_app_settings();
        let selected_root = settings_store::effective_asset_root();
        let asset_scan = asset_inventory::Scan::new(selected_root.clone());
        let terrain_inventory = TerrainInventory {
            primary_runtime_source: "Scanning terrain assets…",
            ..Default::default()
        };
        let osm_inventory = OsmInventory {
            primary_runtime_source: "Scanning OSM assets…",
            ..Default::default()
        };
        let factal_api_key = app_settings.factal_api_key.trim().to_owned();
        let windy_webcams_api_key = app_settings.windy_webcams_api_key.trim().to_owned();
        let ny511_api_key = app_settings.ny511_api_key.trim().to_owned();
        let eyes_on_enabled = app_settings.eyes_on_enabled;
        let eyes_on_country_code = app_settings.eyes_on_country_code.clone();
        let eyes_on_requests_per_minute = app_settings.eyes_on_requests_per_minute;
        let aisstream_api_key = app_settings.aisstream_api_key.trim().to_owned();

        Self {
            events: Vec::new(),
            cameras: Vec::new(),
            camera_health: CameraHealthTracker::default(),
            tracks: Arc::new(Vec::new()),
            flights: Arc::new(Vec::new()),
            selected_event_id: None,
            selected_camera_id: None,
            camera_feed_window_open: false,
            selected_track_mmsi: None,
            selected_flight_icao24: None,
            globe_view: GlobeViewState::from_focus(GeoPoint { lat: 0.0, lon: 0.0 }),
            target: Default::default(),
            point_cloud: Default::default(),
            event_follow: event_follow::EventFollow::with_dwell_seconds(
                app_settings.event_follow_dwell_seconds,
            ),
            follow_recaps: follow_recap::FollowRecaps::default(),
            follow_director: app_settings.follow_director.normalized(),
            convergence: convergence::ConvergenceState::default(),
            master_clock: clock::MasterClock::default(),
            agent_voice: app_settings.agent_voice.normalized(),
            agent_annotations: Vec::new(),
            agent_harness_status: "off".into(),
            agent_director_status: "Standby".into(),
            agent_director_last_action: String::new(),
            agent_director_last_thought: String::new(),
            agent_director_detected_models: Vec::new(),
            agent_director_nudge_input: String::new(),
            pending_director_step: false,
            pending_director_detect: false,
            pending_director_nudge: None,
            narrator_status: "Idle".into(),
            pending_test_narration: None,
            active_narrator_caption: None,
            focused_city_id: None,
            obs_view: false,
            show_layer_drawer: false,
            show_event_list: false,
            active_body: ActiveBody::Earth,
            map_theme: crate::theme::MapTheme::Topo,
            atlas_style: app_settings.atlas_style,
            show_loading_animation: app_settings.show_loading_animation,
            show_event_markers: true,
            seismic: seismic::SeismicLayer::default(),
            show_camera_markers: false,
            show_camera_links: false,
            marker_scale: app_settings.marker_scale,
            show_coastlines: true,
            show_graticule: false,
            show_major_roads: false,
            show_minor_roads: false,
            show_water: false,
            show_hillshade: false,
            hillshade_source: crate::hillshade_source::Source::default(),
            show_beam: false,
            show_bathymetry: true,
            show_swot_gravity: false,
            gravity: gravity::GravityState::default(),
            sar: sar::SarState::default(),
            insar: sar::InsarState::default(),
            vdi: sar::VdiState::default(),
            show_contours: true,
            contour_occlusion: true,
            tanaka_contours: app_settings.tanaka_contours,
            show_contour_labels: app_settings.show_contour_labels,
            terrain_analysis_mode: TerrainAnalysisMode::None,
            viewshed: Default::default(),
            poster_export: Default::default(),
            legacy_contour_stroke_scale: app_settings.contour_stroke_scale,
            contour_stroke_width_px: app_settings.contour_stroke_width_px,
            show_trees: false,
            show_buildings: false,
            show_admin: false,
            admin_options: admin::AdminOptions::default(),
            show_power: false,
            show_rail: false,
            show_platforms: false,
            platform_filters: tile_archive::platforms::Filter::default(),
            show_pipeline: false,
            pipeline_filters: tile_archive::pipelines::Filter::default(),
            pipeline_capacity: false,
            pipeline_osm: true,
            show_aeroway: false,
            show_military: false,
            show_comm: false,
            show_industrial: false,
            show_port: false,
            show_government: false,
            show_surveillance: false,
            show_ships: false,
            show_flights: false,
            transit: crate::transit::Transit::default(),
            show_stellar_correspondence: false,
            stellar_jd: stellar_time::unix_to_jd(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64(),
            ),
            stellar_live: true,
            stellar_anim_speed: 0.0,
            stellar_observatory_open: false,
            stellar_precess: true,
            show_planets: false,
            show_planet_trails: false,
            planet_trail_years: 0.0,
            geojson_layers: Vec::new(),
            lidar: crate::lidar_catalog::Layer::new(
                crate::lidar_catalog::db_path(app_settings.data_root.as_deref(), selected_root.as_deref())),
            satellite_layers: Vec::new(),
            global_weather: global_weather::GlobalWeather::new(
                app_settings.global_weather,
                global_weather::cache_path(
                    app_settings.data_root.as_deref(), selected_root.as_deref(),
                ),
            ),
            arcgis_sources: Vec::new(),
            arcgis_features: Arc::new(Vec::new()),
            selected_arcgis_feature: None,
            deflock_alpr_locations: Arc::new(Vec::new()),
            flock: crate::flock_source::Source::default(),
            ghostmaps: crate::ghostmaps::Source::new(
                app_settings.ghostmaps,
                crate::ghostmaps::cache_path(app_settings.data_root.as_deref(), selected_root.as_deref()),
            ),
            buildout: crate::buildout::Source::new(
                app_settings.ai_buildout_enabled,
                crate::buildout::cache_path(
                    app_settings.data_root.as_deref(),
                    selected_root.as_deref(),
                ),
            ),
            show_deflock_alprs: false,
            deflock_status: "cache pending".into(),
            deflock_snapshot_revision: 0,
            submarine_cable_layers: Arc::new(Vec::new()),
            show_submarine_cables: false,
            submarine_cable_status: "not loaded".into(),
            selected_landing_point: None,
            active_fires: Arc::new(Vec::new()),
            show_active_fires: false,
            fire_status: "not loaded".into(),
            fire_snapshot_revision: 0,
            camera_registry_revision: 0,
            nearby_camera_cache: RefCell::new(None),
            selected_root,
            settings_open: false,
            shared_map_port: None,
            share_map: false,
            factal_brief_open: false,
            factal_api_key: factal_api_key.clone(),
            windy_webcams_api_key: windy_webcams_api_key.clone(),
            ny511_api_key: ny511_api_key.clone(),
            eyes_on_enabled,
            open_public_cameras_enabled: app_settings.open_public_cameras_enabled,
            eyes_on_country_code,
            eyes_on_requests_per_minute,
            aisstream_api_key: aisstream_api_key.clone(),
            settings_asset_root: settings_store::effective_asset_root()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            settings_data_root: app_settings.data_root.unwrap_or_default(),
            settings_derived_root: app_settings.derived_root.unwrap_or_default(),
            settings_srtm_root: app_settings.srtm_root.unwrap_or_default(),
            settings_planet_path: app_settings.planet_path.unwrap_or_default(),
            settings_gdal_bin_dir: app_settings.gdal_bin_dir.unwrap_or_default(),
            settings_osmium_bin_dir: app_settings.osmium_bin_dir.unwrap_or_default(),
            settings_prefer_overpass: app_settings.prefer_overpass,
            settings_threedep_enabled: app_settings.threedep_enabled,
            settings_threedep_cache_budget_gb: app_settings.threedep_cache_budget_gb,
            settings_local_contour_vram_budget_gb: app_settings.local_contour_vram_budget_gb,
            city_filter: String::new(),
            selected_city_ids: BTreeSet::new(),
            activity_log: {
                let mut lines = vec![
                    if factal_api_key.is_empty() {
                        "Factal stream inactive; configure an API key to enable it.".into()
                    } else {
                        "Factal API key loaded from local settings; live polling is ready.".into()
                    },
                    if windy_webcams_api_key.is_empty()
                        && ny511_api_key.is_empty()
                        && !eyes_on_enabled
                    {
                        "Camera registry inactive; enable a live source to populate it.".into()
                    } else if eyes_on_enabled {
                        "Project Eyes On public-directory sync is enabled.".into()
                    } else {
                        "Camera registry keys loaded; live camera sync is ready.".into()
                    },
                ];
                lines.push("Scanning terrain and OSM assets in the background…".into());
                lines
            },
            replay_mode: false,
            replay_from_unix: crate::event_store::now_unix() - 30 * 86_400,
            replay_to_unix: crate::event_store::now_unix(),
            replay_from_str: crate::event_store::unix_to_date_str(
                crate::event_store::now_unix() - 30 * 86_400,
            ),
            replay_to_str: crate::event_store::unix_to_date_str(crate::event_store::now_unix()),
            replay_duration_secs: 120,
            replay_state: None,
            station_day: None,
            replay_history_status: String::new(),
            factal_stream_status: if factal_api_key.is_empty() {
                "inactive".into()
            } else {
                "configured".into()
            },
            // The USGS quake feed is public and keyless; polling starts
            // immediately.
            usgs_stream_status: "syncing".into(),
            open_events_stream_status: "syncing".into(),
            camera_registry_status: if windy_webcams_api_key.is_empty()
                && ny511_api_key.is_empty()
                && !eyes_on_enabled
            {
                "inactive".into()
            } else {
                "configured".into()
            },
            camera_registry_scanning: false,
            camera_registry_progress: 0.0,
            camera_registry_progress_label: String::new(),
            terrain_inventory,
            osm_inventory,
            asset_scan,
        }
    }

    pub fn has_factal_api_key(&self) -> bool {
        !self.factal_api_key.trim().is_empty()
    }

    pub fn has_camera_source_keys(&self) -> bool {
        !self.windy_webcams_api_key.trim().is_empty() || !self.ny511_api_key.trim().is_empty()
    }

    pub fn has_enabled_camera_sources(&self) -> bool {
        self.has_camera_source_keys() || self.eyes_on_enabled || self.open_public_cameras_enabled
    }

    /// Return the primary globe contour width in physical pixels. Older
    /// settings files intentionally resolve their stored multiplier at the
    /// current display scale, preserving the exact legacy visual weight.
    pub fn contour_stroke_width_px(&self, pixels_per_point: f32) -> f32 {
        let pixels_per_point = normalized_pixels_per_point(pixels_per_point);
        self.contour_stroke_width_px
            .unwrap_or_else(|| {
                settings_store::LEGACY_CONTOUR_STROKE_WIDTH_POINTS
                    * self.legacy_contour_stroke_scale
                    * pixels_per_point
            })
            .max(settings_store::MIN_CONTOUR_STROKE_WIDTH_PX)
    }

    /// Convert the selected physical primary width to the legacy relative
    /// scale used by local major/minor, coastline, and bathymetry painters.
    /// This deliberately preserves their established visual hierarchy.
    pub fn contour_stroke_scale_for_pixels_per_point(&self, pixels_per_point: f32) -> f32 {
        let pixels_per_point = normalized_pixels_per_point(pixels_per_point);
        self.contour_stroke_width_px(pixels_per_point)
            / (settings_store::LEGACY_CONTOUR_STROKE_WIDTH_POINTS * pixels_per_point)
    }

    /// Set the physical width exposed in the layer drawer. Settings storage
    /// preserves the old multiplier separately for backwards compatibility.
    pub fn set_contour_stroke_width_px(&mut self, width_px: f32) {
        self.contour_stroke_width_px =
            Some(settings_store::normalize_contour_stroke_width_px(width_px));
    }

    /// Replaces the immutable public ALPR snapshot and advances its cache
    /// revision even when an allocator happens to reuse the prior Arc address.
    pub fn replace_deflock_alpr_locations(&mut self, locations: Vec<DeflockAlprLocation>) {
        self.deflock_alpr_locations = Arc::new(locations);
        self.deflock_snapshot_revision = self.deflock_snapshot_revision.wrapping_add(1);
    }

    /// Shared batched map input, keeping the two source inventories independent.
    pub(crate) fn public_camera_positions(
        &self,
    ) -> impl Iterator<Item = (GeoPoint, Option<f32>)> + '_ {
        self.deflock_alpr_locations
            .iter()
            .take(if self.show_deflock_alprs {
                self.deflock_alpr_locations.len()
            } else {
                0
            })
            .map(|camera| (camera.location, camera.direction_degrees))
            .chain(self.flock.visible_positions().map(|point| (point, None)))
    }

    pub(crate) fn deflock_snapshot_revision(&self) -> u64 {
        self.deflock_snapshot_revision
    }

    /// Edit the installed submarine cable layers in place (visibility, label
    /// flags). The parsed snapshot is shared, so the first edit takes a private
    /// copy; later edits reuse it.
    pub fn update_submarine_cable_layers(&mut self, edit: impl FnOnce(&mut Vec<GeoJsonLayer>)) {
        edit(Arc::make_mut(&mut self.submarine_cable_layers));
    }

    /// Replaces the active-fire snapshot and advances its cache revision even
    /// when an allocator happens to reuse the prior Arc address.
    pub fn replace_active_fires(&mut self, detections: Vec<FireDetection>) {
        self.active_fires = Arc::new(detections);
        self.fire_snapshot_revision = self.fire_snapshot_revision.wrapping_add(1);
    }

    pub(crate) fn fire_snapshot_revision(&self) -> u64 {
        self.fire_snapshot_revision
    }

    pub fn set_selected_root(&mut self, root: PathBuf) {
        self.selected_root = Some(root.clone());
        self.settings_asset_root = root.display().to_string();
        let _ = self.save_settings();
        self.request_asset_inventory();
        self.push_log(format!("Asset root selected: {}", root.display()));
    }

    pub fn marker_scale(&self) -> f32 {
        self.marker_scale
    }

    pub fn set_marker_scale(&mut self, scale: f32) {
        self.marker_scale = settings_store::normalize_marker_scale(scale);
    }

    pub fn save_settings(&mut self) -> std::io::Result<()> {
        let settings = settings_store::AppSettings {
            factal_api_key: self.factal_api_key.trim().to_owned(),
            windy_webcams_api_key: self.windy_webcams_api_key.trim().to_owned(),
            ny511_api_key: self.ny511_api_key.trim().to_owned(),
            eyes_on_enabled: self.eyes_on_enabled,
            open_public_cameras_enabled: self.open_public_cameras_enabled,
            ai_buildout_enabled: self.buildout.enabled,
            ghostmaps: self.ghostmaps.settings.clone(),
            global_weather: self.global_weather.settings(),
            eyes_on_country_code: settings_store::normalize_eyes_on_country_code(
                &self.eyes_on_country_code,
            ),
            eyes_on_requests_per_minute: settings_store::normalize_eyes_on_requests_per_minute(
                self.eyes_on_requests_per_minute,
            ),
            aisstream_api_key: self.aisstream_api_key.trim().to_owned(),
            asset_root: optional_path_field(&self.settings_asset_root),
            data_root: optional_path_field(&self.settings_data_root),
            derived_root: optional_path_field(&self.settings_derived_root),
            srtm_root: optional_path_field(&self.settings_srtm_root),
            planet_path: optional_path_field(&self.settings_planet_path),
            gdal_bin_dir: optional_path_field(&self.settings_gdal_bin_dir),
            terrain_repair_root: settings_store::load_app_settings().terrain_repair_root,
            native_contour_store: settings_store::load_app_settings().native_contour_store,
            osmium_bin_dir: optional_path_field(&self.settings_osmium_bin_dir),
            prefer_overpass: self.settings_prefer_overpass,
            contour_stroke_scale: self.legacy_contour_stroke_scale,
            contour_stroke_width_px: self.contour_stroke_width_px,
            marker_scale: self.marker_scale,
            atlas_style: self.atlas_style.normalized(),
            show_loading_animation: self.show_loading_animation,
            event_follow_dwell_seconds: self.event_follow.dwell_seconds(),
            follow_director: self.follow_director.normalized(),
            agent_voice: self.agent_voice.clone().normalized(),
            threedep_enabled: self.settings_threedep_enabled,
            tanaka_contours: self.tanaka_contours,
            show_contour_labels: self.show_contour_labels,
            threedep_cache_budget_gb: settings_store::normalize_threedep_cache_budget_gb(
                self.settings_threedep_cache_budget_gb,
            ),
            local_contour_vram_budget_gb:
                settings_store::normalize_local_contour_vram_budget_gb(
                    self.settings_local_contour_vram_budget_gb,
                ),
        };
        settings_store::save_app_settings(&settings)?;
        let data_root = settings_store::load_app_settings().data_root;
        self.lidar.set_path(crate::lidar_catalog::db_path(data_root.as_deref(), self.selected_root.as_deref()));
        self.global_weather.set_cache_path(global_weather::cache_path(
            data_root.as_deref(), self.selected_root.as_deref(),
        ));
        self.ghostmaps.set_path(crate::ghostmaps::cache_path(
            data_root.as_deref(), self.selected_root.as_deref(),
        ));
        self.buildout.set_path(crate::buildout::cache_path(
            data_root.as_deref(),
            self.selected_root.as_deref(),
        ));
        Ok(())
    }

    pub fn apply_saved_settings(&mut self) {
        let settings = settings_store::load_app_settings();
        self.selected_root = settings_store::effective_asset_root();
        self.settings_asset_root = self
            .selected_root
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        self.buildout.enabled = settings.ai_buildout_enabled;
        self.ghostmaps.set_settings(settings.ghostmaps);
        self.global_weather.set_settings(settings.global_weather);
        self.lidar.set_path(crate::lidar_catalog::db_path(settings.data_root.as_deref(), self.selected_root.as_deref()));
        self.global_weather.set_cache_path(global_weather::cache_path(
            settings.data_root.as_deref(), self.selected_root.as_deref(),
        ));
        self.ghostmaps.set_path(crate::ghostmaps::cache_path(
            settings.data_root.as_deref(), self.selected_root.as_deref(),
        ));
        self.buildout.set_path(crate::buildout::cache_path(
            settings.data_root.as_deref(),
            self.selected_root.as_deref(),
        ));
        self.settings_data_root = settings.data_root.unwrap_or_default();
        self.settings_derived_root = settings.derived_root.unwrap_or_default();
        self.settings_srtm_root = settings.srtm_root.unwrap_or_default();
        self.settings_planet_path = settings.planet_path.unwrap_or_default();
        self.settings_gdal_bin_dir = settings.gdal_bin_dir.unwrap_or_default();
        self.settings_osmium_bin_dir = settings.osmium_bin_dir.unwrap_or_default();
        self.settings_prefer_overpass = settings.prefer_overpass;
        self.settings_threedep_enabled = settings.threedep_enabled;
        self.tanaka_contours = settings.tanaka_contours;
        self.show_contour_labels = settings.show_contour_labels;
        self.settings_threedep_cache_budget_gb =
            settings_store::normalize_threedep_cache_budget_gb(settings.threedep_cache_budget_gb);
        self.settings_local_contour_vram_budget_gb =
            settings_store::normalize_local_contour_vram_budget_gb(
                settings.local_contour_vram_budget_gb,
            );
        self.legacy_contour_stroke_scale =
            settings_store::normalize_contour_stroke_scale(settings.contour_stroke_scale);
        self.contour_stroke_width_px = settings.contour_stroke_width_px;
        self.set_marker_scale(settings.marker_scale);
        self.atlas_style = settings.atlas_style;
        self.show_loading_animation = settings.show_loading_animation;
        self.event_follow.set_dwell_seconds(settings.event_follow_dwell_seconds);
        self.follow_director = settings.follow_director.normalized();
        self.agent_voice = settings.agent_voice.normalized();
        self.windy_webcams_api_key = settings.windy_webcams_api_key.trim().to_owned();
        self.ny511_api_key = settings.ny511_api_key.trim().to_owned();
        self.eyes_on_enabled = settings.eyes_on_enabled;
        self.open_public_cameras_enabled = settings.open_public_cameras_enabled;
        self.eyes_on_country_code = settings.eyes_on_country_code;
        self.eyes_on_requests_per_minute = settings.eyes_on_requests_per_minute;
        self.aisstream_api_key = settings.aisstream_api_key.trim().to_owned();

        self.request_asset_inventory();
        self.camera_registry_status = if self.has_enabled_camera_sources() {
            "configured".into()
        } else {
            "inactive".into()
        };

        if let Some(root) = self.selected_root.clone() {
            self.push_log(format!(
                "Settings applied with asset root: {}",
                root.display()
            ));
        }
    }

    pub fn selected_event(&self) -> Option<&EventRecord> {
        let selected_id = self.selected_event_id.as_deref()?;
        self.events.iter().find(|event| event.id == selected_id)
            .or_else(|| self.event_follow.target().filter(|event| event.id == selected_id))
    }

    /// Include the current idle target after it has paged out of the live feed.
    pub fn map_events(&self) -> impl Iterator<Item = &EventRecord> {
        self.events.iter().chain(self.event_follow.target().filter(|target| {
            self.event_follow.enabled() && !self.events.iter().any(|e| e.id == target.id)
        }))
    }

    pub fn selected_event_has_factal_brief(&self) -> bool {
        self.selected_event()
            .and_then(|event| event.factal_brief.as_ref())
            .is_some()
    }

    pub fn focused_city(&self) -> Option<city_catalog::CityEntry> {
        city_catalog::by_id(self.focused_city_id.as_deref()?)
    }

    pub fn terrain_focus_location(&self) -> Option<GeoPoint> {
        self.focused_city()
            .map(|city| city.location)
            .or_else(|| self.selected_event().map(|event| event.location))
    }

    pub(crate) fn focus_station_replay(&mut self, point: GeoPoint, zoom: f32) {
        if self.active_body == ActiveBody::Earth
            && !self.replay_mode
            && self.follow_recaps.active.is_none()
        {
            self.stop_event_follow();
            self.globe_view.stop_motion();
            self.globe_view.focus_on(point);
            self.globe_view.zoom = zoom;
            self.globe_view.range_m =
                GlobeViewState::range_for_legacy_globe_zoom(zoom, ActiveBody::Earth.radius_m());
        }
    }

    pub fn terrain_focus_title(&self) -> String {
        if let Some(city) = self.focused_city() {
            format!("City focus: {}", city.name)
        } else if let Some(event) = self.selected_event() {
            event.title.clone()
        } else {
            "No terrain focus".into()
        }
    }

    pub fn terrain_focus_location_name(&self) -> String {
        if let Some(city) = self.focused_city() {
            city.location_label()
        } else if let Some(event) = self.selected_event() {
            event.location_name.clone()
        } else {
            "No focus selected".into()
        }
    }

    pub fn terrain_focus_source(&self) -> &'static str {
        if self.focused_city_id.is_some() {
            "City catalog"
        } else {
            "Factal stream"
        }
    }

    pub fn terrain_focus_severity(&self) -> Option<EventSeverity> {
        self.focused_city_id
            .is_none()
            .then(|| self.selected_event().map(|event| event.severity))
            .flatten()
    }

    pub fn selected_camera(&self) -> Option<&CameraFeed> {
        let selected_id = self.selected_camera_id.as_deref()?;
        self.cameras.iter().find(|camera| camera.id == selected_id)
    }

    pub fn select_event(&mut self, event_id: &str) {
        self.stop_event_follow();
        if self.selected_event_id.as_deref() == Some(event_id) && self.focused_city_id.is_none() {
            return;
        }

        self.focused_city_id = None;
        self.selected_event_id = Some(event_id.to_owned());
        self.selected_camera_id = self
            .nearby_cameras(250.0)
            .first()
            .map(|camera| camera.id.clone());

        if let Some((title, location_name, location)) = self.selected_event().map(|event| {
            (
                event.title.clone(),
                event.location_name.clone(),
                event.location,
            )
        }) {
            self.globe_view.focus_on(location);
            self.push_log(format!("Event selected: {} ({})", title, location_name));
        }
    }

    pub fn focus_city(&mut self, city_id: &str) {
        self.stop_event_follow();
        let Some(city) = city_catalog::by_id(city_id) else {
            return;
        };

        self.focused_city_id = Some(city.id.to_owned());
        self.globe_view.focus_on(city.location);
        self.push_log(format!("City focus selected: {}", city.location_label()));
    }

    pub fn clear_city_focus(&mut self) {
        self.stop_event_follow();
        if self.focused_city_id.take().is_some() {
            self.push_log("City focus cleared; returning to event-driven focus.".into());
            if let Some(event) = self.selected_event() {
                self.globe_view.focus_on(event.location);
            }
        }
    }

    pub fn replace_factal_events(&mut self, events: Vec<EventRecord>) {
        self.event_follow.observe(&events);
        // Preserve records from the independently refreshed public sources.
        let mut merged = events;
        merged.extend(self.events.drain(..).filter(|event| {
            event.id.starts_with(USGS_EVENT_PREFIX)
                || crate::open_events_stream::is_open_event_id(&event.id)
                || event.is_ghostmaps()
        }));
        self.replace_events(merged);
    }

    pub fn replace_usgs_events(&mut self, events: Vec<EventRecord>) {
        // Replace only the USGS-prefixed events (quakes get magnitude
        // revisions under the same id); Factal events stay in front.
        let mut merged: Vec<EventRecord> = self
            .events
            .drain(..)
            .filter(|event| !event.id.starts_with(USGS_EVENT_PREFIX))
            .collect();
        merged.extend(events);
        self.replace_events(merged);
    }

    pub fn replace_open_events(&mut self, events: Vec<EventRecord>) {
        let mut merged: Vec<EventRecord> = self
            .events
            .drain(..)
            .filter(|event| !crate::open_events_stream::is_open_event_id(&event.id))
            .collect();
        merged.extend(events);
        self.replace_events(merged);
    }

    pub(crate) fn sync_ghostmaps_reports(&mut self) {
        let Some(reports) = self.ghostmaps.take_updated_reports() else {
            return;
        };
        if reports.is_empty() && !self.events.iter().any(EventRecord::is_ghostmaps) {
            return;
        }
        let mut events = std::mem::take(&mut self.events);
        events.retain(|e| !e.is_ghostmaps());
        events.extend(reports);
        self.replace_events(events);
    }

    fn replace_events(&mut self, events: Vec<EventRecord>) {
        let previous_selected = self.selected_event_id.clone();
        self.events = events;

        if self.events.is_empty() && !self.event_follow.enabled() {
            self.selected_event_id = None;
            self.selected_camera_id = None;
            return;
        }

        let retained_selection = previous_selected
            .as_deref()
            .filter(|selected_id| self.events.iter().any(|event| event.id == *selected_id)
                || (self.event_follow.enabled() && self.event_follow.target().is_some_and(|event| event.id == *selected_id)))
            .map(str::to_owned);

        self.selected_event_id =
            retained_selection.or_else(|| self.events.first().map(|event| event.id.clone()));
        let new_event_focus = if self.selected_event_id != previous_selected
            && self.focused_city_id.is_none()
            && !self.event_follow.enabled()
        {
            self.selected_event().map(|event| event.location)
        } else {
            None
        };
        if let Some(location) = new_event_focus {
            self.globe_view.focus_on(location);
        }
        self.selected_camera_id = self
            .nearby_cameras(250.0)
            .first()
            .map(|camera| camera.id.clone());
    }

    pub fn replace_camera_registry(&mut self, cameras: Vec<CameraFeed>, source_label: &str) {
        let previous_selected = self.selected_camera_id.clone();
        self.cameras = cameras;
        self.invalidate_nearby_camera_cache();

        if self.cameras.is_empty() {
            self.selected_camera_id = None;
            self.camera_registry_status = "empty".into();
            self.push_log(format!(
                "Camera registry sync from {source_label} returned no cameras."
            ));
            return;
        }

        let retained_selection = previous_selected
            .as_deref()
            .filter(|selected_id| self.cameras.iter().any(|camera| camera.id == *selected_id))
            .map(str::to_owned);

        self.selected_camera_id = retained_selection.or_else(|| {
            self.nearby_cameras(250.0)
                .first()
                .map(|camera| camera.id.clone())
                .or_else(|| self.cameras.first().map(|camera| camera.id.clone()))
        });
        self.camera_registry_status = "live".into();
        self.push_log(format!(
            "Camera registry sync loaded {} camera(s) from {source_label}.",
            self.cameras.len()
        ));
    }

    pub fn select_camera(&mut self, camera_id: &str) {
        if self.selected_camera_id.as_deref() == Some(camera_id) {
            return;
        }

        self.selected_camera_id = Some(camera_id.to_owned());

        if let Some(camera) = self.selected_camera() {
            self.push_log(format!(
                "Camera selected: {} [{}]",
                camera.label, camera.provider
            ));
        }
    }

    pub fn open_camera_feed(&mut self, camera_id: &str) {
        if !self.cameras.iter().any(|camera| camera.id == camera_id) {
            return;
        }
        self.select_camera(camera_id);
        self.attempt_connect(camera_id);
        self.camera_feed_window_open = true;
    }

    pub fn attempt_connect(&mut self, camera_id: &str) {
        let updated = self
            .cameras
            .iter_mut()
            .find(|camera| camera.id == camera_id)
            .map(|camera| {
                camera.status = if camera.status == CameraConnectionState::Reachable {
                    CameraConnectionState::Reachable
                } else {
                    CameraConnectionState::Attempted
                };
                (
                    camera.provider.clone(),
                    camera.label.clone(),
                    camera.status.label(),
                )
            });

        if let Some((provider, label, status)) = updated {
            self.invalidate_nearby_camera_cache();
            self.selected_camera_id = Some(camera_id.to_owned());
            self.push_log(format!(
                "Feed connection attempted: {} [{}] -> {}",
                label, provider, status
            ));
        }
    }

    pub fn nearby_cameras(&self, radius_km: f32) -> Vec<NearbyCamera> {
        self.nearby_camera_snapshot(radius_km).as_ref().clone()
    }

    /// Changes whenever camera registry content or connection metadata changes.
    pub fn camera_registry_revision(&self) -> u64 {
        self.camera_registry_revision
    }

    /// Returns a shared, sorted nearby-camera snapshot for the current event.
    /// Globe and local scenes reuse this allocation across frames until either
    /// the selected event, radius, or camera registry content changes.
    pub fn nearby_camera_snapshot(&self, radius_km: f32) -> Arc<Vec<NearbyCamera>> {
        let Some(event) = self.selected_event() else {
            return Arc::new(Vec::new());
        };

        let key = NearbyCameraCacheKey {
            selected_event_location: Some((
                event.location.lat.to_bits(),
                event.location.lon.to_bits(),
            )),
            radius_km_bits: radius_km.to_bits(),
            registry_revision: self.camera_registry_revision,
        };
        if let Some(cameras) = self
            .nearby_camera_cache
            .borrow()
            .as_ref()
            .filter(|cache| cache.key == key)
            .map(|cache| Arc::clone(&cache.cameras))
        {
            return cameras;
        }

        let mut nearby: Vec<_> = self
            .cameras
            .iter()
            .filter_map(|camera| {
                let distance_km = haversine_km(event.location, camera.location);
                (distance_km <= radius_km).then(|| NearbyCamera {
                    id: camera.id.clone(),
                    label: camera.label.clone(),
                    provider: camera.provider.clone(),
                    kind: camera.kind.clone(),
                    stream_url: camera.stream_url.clone(),
                    last_seen: camera.last_seen.clone(),
                    status: camera.status,
                    distance_km,
                    location: camera.location,
                })
            })
            .collect();

        nearby.sort_by(|left, right| left.distance_km.total_cmp(&right.distance_km));
        let cameras = Arc::new(nearby);
        *self.nearby_camera_cache.borrow_mut() = Some(NearbyCameraCache {
            key,
            cameras: Arc::clone(&cameras),
        });
        cameras
    }

    fn invalidate_nearby_camera_cache(&mut self) {
        self.camera_registry_revision = self.camera_registry_revision.wrapping_add(1);
        self.nearby_camera_cache.get_mut().take();
    }

    /// Enter or exit replay mode.  On enter: loads history from the local
    /// store for the configured window and starts playback.  If the store is
    /// empty and an API key is set, triggers a background history fetch.
    pub fn toggle_replay(&mut self) {
        self.stop_event_follow();
        if self.replay_mode {
            // Exit replay
            self.station_day = None;
            self.replay_mode = false;
            self.replay_state = None;
            return;
        }
        // Enter replay
        self.replay_mode = true;
        // Fetch history only when we actually have a coverage gap.
        // We consider coverage adequate when:
        //   (a) oldest stored event ≤ replay_from_unix  (data goes back far enough)
        //   (b) newest stored event ≥ now − 1 day       (data is fresh)
        if self.has_factal_api_key() && !crate::factal_stream::is_history_fetching() {
            let now = crate::event_store::now_unix();
            let oldest = crate::event_store::oldest_event_unix().unwrap_or(i64::MAX);
            let newest = crate::event_store::newest_event_unix().unwrap_or(0);
            if oldest > self.replay_from_unix || newest < now - 86_400 {
                crate::factal_stream::trigger_history_fetch(self.factal_api_key.clone(), 365);
                self.replay_history_status = "Fetching history…".into();
                self.push_log("Replay: fetching 1 year of Factal event history…".into());
            }
        }
        self.rebuild_replay_state();
    }

    pub(crate) fn open_station_day(&mut self, date: chrono::NaiveDate, ctx: &egui::Context) {
        self.globe_view.local_mode = false;
        if self.target.engaged() {
            self.target.exit(ctx);
        }
        let day =
            crate::station_replay::day::StationDay::open(date, crate::event_store::now_unix(), ctx);
        self.replay_state = Some(ReplayState::new_paused(
            Vec::new(),
            day.from,
            day.to,
            f64::from(self.replay_duration_secs),
        ));
        self.station_day = Some(day);
    }

    /// Reload the replay state from the event store with current settings.
    pub fn rebuild_replay_state(&mut self) {
        // A background event backfill must never replace the station replay clock.
        if self.station_day.is_some() {
            return;
        }
        let events =
            crate::event_store::load_events_in_range(self.replay_from_unix, self.replay_to_unix);
        let wall_duration = self.replay_duration_secs as f64;
        if events.is_empty() {
            self.replay_state = None;
        } else {
            self.replay_state = Some(ReplayState::new(
                events,
                self.replay_from_unix,
                self.replay_to_unix,
                wall_duration,
            ));
        }
    }

    pub fn push_log(&mut self, line: String) {
        self.activity_log.push(line);

        if self.activity_log.len() > 12 {
            let extra = self.activity_log.len() - 12;
            self.activity_log.drain(0..extra);
        }
    }
}

pub fn haversine_km(a: GeoPoint, b: GeoPoint) -> f32 {
    let earth_radius_km = 6_371.0_f32;
    let lat_delta = (b.lat - a.lat).to_radians();
    let lon_delta = (b.lon - a.lon).to_radians();
    let lat_a = a.lat.to_radians();
    let lat_b = b.lat.to_radians();

    let sin_lat = (lat_delta / 2.0).sin();
    let sin_lon = (lon_delta / 2.0).sin();

    let inner = sin_lat * sin_lat + lat_a.cos() * lat_b.cos() * sin_lon * sin_lon;
    let arc = 2.0 * inner.sqrt().atan2((1.0 - inner).sqrt());

    earth_radius_km * arc
}

fn optional_path_field(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[inline]
fn normalized_pixels_per_point(pixels_per_point: f32) -> f32 {
    if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
        pixels_per_point
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_with_event_and_camera() -> AppModel {
        let mut model = AppModel::new();
        model.replace_factal_events(vec![EventRecord {
            id: "test-event".into(),
            title: "Test event".into(),
            summary: "Test fixture".into(),
            severity: EventSeverity::Advisory,
            location_name: "Test location".into(),
            location: GeoPoint { lat: 1.0, lon: 2.0 },
            source: "test".into(),
            occurred_at: "test time".into(),
            factal_brief: None,
        }]);
        model.replace_camera_registry(
            vec![CameraFeed {
                id: "test-camera".into(),
                label: "Test camera".into(),
                provider: "test".into(),
                kind: "snapshot".into(),
                location: GeoPoint { lat: 1.0, lon: 2.0 },
                stream_url: "https://camera.test/frame.jpg".into(),
                last_seen: "test time".into(),
                status: CameraConnectionState::Idle,
            }],
            "test registry",
        );
        model
    }

    #[test]
    fn initial_model_has_no_seeded_runtime_records() {
        let model = AppModel::new();
        assert!(model.events.is_empty());
        assert!(model.cameras.is_empty());
        assert!(model.selected_event_id.is_none());
        assert!(model.selected_camera_id.is_none());
        assert!(matches!(
            model.factal_stream_status.as_str(),
            "inactive" | "configured"
        ));
        assert!(matches!(
            model.camera_registry_status.as_str(),
            "inactive" | "configured"
        ));
    }

    #[test]
    fn first_source_event_becomes_the_real_initial_focus() {
        let mut model = AppModel::new();
        let location = GeoPoint {
            lat: 48.8566,
            lon: 2.3522,
        };
        model.replace_factal_events(vec![EventRecord {
            id: "source-event".into(),
            title: "Source event".into(),
            summary: String::new(),
            severity: EventSeverity::Advisory,
            location_name: "Paris, France".into(),
            location,
            source: "source".into(),
            occurred_at: "source time".into(),
            factal_brief: None,
        }]);

        assert_eq!(model.selected_event_id.as_deref(), Some("source-event"));
        let focused = model.globe_view.globe_center_latlon();
        assert!((focused.lat - location.lat).abs() < 0.001);
        assert!((focused.lon - location.lon).abs() < 0.001);
    }

    #[test]
    fn nearby_camera_snapshot_reuses_matching_inputs_and_invalidates_on_registry_change() {
        let mut model = model_with_event_and_camera();
        let first = model.nearby_camera_snapshot(250.0);
        let second = model.nearby_camera_snapshot(250.0);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(
            first
                .windows(2)
                .all(|pair| pair[0].distance_km <= pair[1].distance_km)
        );

        let registry = model.cameras.clone();
        model.replace_camera_registry(registry, "test registry");
        let refreshed = model.nearby_camera_snapshot(250.0);
        assert!(!Arc::ptr_eq(&first, &refreshed));
        assert_eq!(
            first.iter().map(|camera| &camera.id).collect::<Vec<_>>(),
            refreshed
                .iter()
                .map(|camera| &camera.id)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn opening_camera_feed_selects_camera_and_opens_window() {
        let mut model = model_with_event_and_camera();
        let camera_id = model.cameras[0].id.clone();

        model.open_camera_feed(&camera_id);

        assert_eq!(
            model.selected_camera_id.as_deref(),
            Some(camera_id.as_str())
        );
        assert!(model.camera_feed_window_open);
        assert_eq!(
            model.selected_camera().map(|camera| camera.status),
            Some(CameraConnectionState::Attempted)
        );
    }

    #[test]
    fn contour_width_preserves_legacy_scale_then_uses_visible_pixel_bounds() {
        let mut model = AppModel::new();
        assert_eq!(
            model.contour_stroke_width_px(2.0),
            settings_store::LEGACY_CONTOUR_STROKE_WIDTH_POINTS * 2.0
        );
        assert_eq!(model.contour_stroke_scale_for_pixels_per_point(2.0), 1.0);

        model.set_contour_stroke_width_px(0.0);
        assert_eq!(
            model.contour_stroke_width_px(2.0),
            settings_store::MIN_CONTOUR_STROKE_WIDTH_PX
        );
        assert_eq!(
            model.contour_stroke_scale_for_pixels_per_point(2.0),
            settings_store::MIN_CONTOUR_STROKE_WIDTH_PX
                / (settings_store::LEGACY_CONTOUR_STROKE_WIDTH_POINTS * 2.0)
        );

        model.set_contour_stroke_width_px(99.0);
        assert_eq!(
            model.contour_stroke_width_px(2.0),
            settings_store::MAX_CONTOUR_STROKE_WIDTH_PX
        );
    }

    #[test]
    fn selected_contour_width_stays_physical_across_display_densities() {
        let mut model = AppModel::new();
        model.set_contour_stroke_width_px(2.5);

        assert_eq!(model.contour_stroke_width_px(1.0), 2.5);
        assert_eq!(model.contour_stroke_width_px(2.0), 2.5);
        assert_eq!(
            model.contour_stroke_scale_for_pixels_per_point(1.0),
            2.5 / settings_store::LEGACY_CONTOUR_STROKE_WIDTH_POINTS
        );
        assert_eq!(
            model.contour_stroke_scale_for_pixels_per_point(2.0),
            2.5 / (settings_store::LEGACY_CONTOUR_STROKE_WIDTH_POINTS * 2.0)
        );
    }

    /// Sub-pixel strokes are allowed, but there is still a floor — a width that
    /// rounds to nothing would drop contours entirely rather than draw them
    /// faintly.
    #[test]
    fn thin_widths_are_held_at_the_stroke_floor() {
        let mut model = AppModel::new();
        model.contour_stroke_width_px = Some(0.01);
        assert_eq!(
            model.contour_stroke_width_px(1.0),
            settings_store::MIN_CONTOUR_STROKE_WIDTH_PX
        );

        // A legacy multiplier now lands above the floor rather than being
        // clamped up to a full pixel, which is the point of allowing sub-pixel
        // widths at all.
        model.contour_stroke_width_px = None;
        model.legacy_contour_stroke_scale = settings_store::MIN_CONTOUR_STROKE_SCALE;
        let legacy_1x = model.contour_stroke_width_px(1.0);
        assert!(legacy_1x >= settings_store::MIN_CONTOUR_STROKE_WIDTH_PX);
        assert!(legacy_1x < 1.0, "expected a sub-pixel legacy width, got {legacy_1x}");
    }
}
