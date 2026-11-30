use crate::camera_feed_viewer::CameraFeedViewer;
use crate::camera_registry;
use crate::deflock_source;
use crate::factal_stream;
use crate::fire_source;
use crate::model::AppModel;
use crate::panels;
use crate::panels::world_map::{contour_pass, globe_pass};
use crate::submarine_cables;
use crate::theme;
use crate::open_events_stream;
use crate::usgs_stream;
use std::sync::OnceLock;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Global egui context — lets fire-and-forget background threads wake the
// event loop when they finish, even when the window is on a hidden macOS Space.
// ---------------------------------------------------------------------------
static REPAINT_CTX: OnceLock<egui::Context> = OnceLock::new();

/// Called once at startup from `DashboardApp::new`.
pub(crate) fn register_repaint_ctx(ctx: &egui::Context) {
    let _ = REPAINT_CTX.set(ctx.clone());
}

/// Call this from any background thread that has just produced new data the
/// UI should show.  Safe to call from any thread, any number of times.
pub fn request_repaint() {
    if let Some(ctx) = REPAINT_CTX.get() {
        ctx.request_repaint();
    }
}

pub struct DashboardApp {
    pub(crate) model: AppModel,
    camera_feed_viewer: CameraFeedViewer,
    event_camera_sidebar: panels::EventCameraSidebar,
    event_radio: panels::EventRadio,
    command_palette: panels::CommandPalette,
    narrator: crate::narrator::Narrator,
    agent_harness: crate::agent_harness::AgentHarness,
    agent_director: crate::agent_director::AgentDirector,
    screenshot_in_flight: bool,
    seismic_stream: crate::seismic_stream::Stream,
    /// Shared WGPU render state captured at startup for offscreen high-DPI poster export.
    wgpu_render_state: Option<eframe::egui_wgpu::RenderState>,
    /// Gruve mesh bridge: serves the companion web view + announces to the local
    /// agent. `None` when no port was free; the app runs identically without it.
    gruve: Option<crate::gruve::GruveBridge>,
}

impl DashboardApp {
    pub fn new(cc: &eframe::CreationContext<'_>, share_map: bool) -> Self {
        if let Some(state) = &cc.wgpu_render_state {
            Self::register_passes(
                &state.device,
                state.target_format,
                &mut state.renderer.write(),
            );
        }
        let mut app = Self::initialize(&cc.egui_ctx, true);
        app.wgpu_render_state = cc.wgpu_render_state.clone();
        app.model.share_map = share_map && app.gruve.is_some();
        app
    }

    pub(crate) fn register_passes(
        device: &eframe::wgpu::Device,
        format: eframe::wgpu::TextureFormat,
        renderer: &mut eframe::egui_wgpu::Renderer,
    ) {
        renderer.callback_resources.insert(
            panels::world_map::target_pass::Resources::new(device, format),
        );
        renderer
            .callback_resources
            .insert(globe_pass::GlobePassResources::new(device, format));
        renderer
            .callback_resources
            .insert(contour_pass::ContourPassResources::new(device, format));
        renderer.callback_resources.insert(
            panels::world_map::local_contour_pass::LocalContourPassResources::new(device, format),
        );
        renderer.callback_resources.insert(
            panels::world_map::unified_scene_target::UnifiedSceneTarget::new(device, format),
        );
        renderer.callback_resources.insert(
            panels::world_map::unified_globe_pass::UnifiedGlobePassResources::new(device, format),
        );
        renderer.callback_resources.insert(
            panels::world_map::unified_line_pass::UnifiedLineResources::new(device),
        );
        renderer.callback_resources.insert(
            panels::world_map::unified_terrain_pass::UnifiedTerrainResources::new(device),
        );
        renderer.callback_resources.insert(
            panels::world_map::point_cloud_pass::PointCloudResources::new(device),
        );
    }

    pub(crate) fn initialize(ctx: &egui::Context, announce: bool) -> Self {
        theme::install(ctx);
        register_repaint_ctx(ctx);
        crate::event_store::open();
        let mut model = AppModel::new();
        let gruve = announce
            .then(|| crate::gruve::GruveBridge::start(&model))
            .flatten();
        model.shared_map_port = gruve.as_ref().map(|bridge| bridge.port());
        Self {
            model,
            camera_feed_viewer: CameraFeedViewer::default(),
            event_camera_sidebar: panels::EventCameraSidebar::default(),
            event_radio: panels::EventRadio::default(),
            command_palette: panels::CommandPalette::default(),
            narrator: crate::narrator::Narrator::default(),
            agent_harness: crate::agent_harness::AgentHarness::default(),
            agent_director: crate::agent_director::AgentDirector::default(),
            screenshot_in_flight: false,
            seismic_stream: crate::seismic_stream::Stream::default(),
            wgpu_render_state: None,
            gruve,
        }
    }
}

impl DashboardApp {
    pub(crate) fn tick(&mut self, ctx: &egui::Context) {
        self.model.poll_asset_inventory(ctx);
        self.model.global_weather.tick(ctx, self.model.active_body);
        panels::terrain_library::tick(ctx, &mut self.model);
        factal_stream::tick(&mut self.model);
        factal_stream::history_tick(&mut self.model);
        usgs_stream::tick(&mut self.model);
        open_events_stream::tick(&mut self.model);
        self.seismic_stream.tick(ctx, &mut self.model.seismic);
        self.model.seismic.live_stations.tick(ctx, self.model.event_follow.enabled());
        if let Some((point, zoom)) = self.model.seismic.station_replay.tick(ctx.input(|i| i.time)) {
            self.model.focus_station_replay(point, zoom);
        }
        camera_registry::tick(&mut self.model);
        deflock_source::tick(&mut self.model);
        self.model.flock.tick(self.model.selected_root.as_deref());
        submarine_cables::tick(&mut self.model);
        fire_source::tick(&mut self.model);
        self.model.buildout.tick();
        self.model.ghostmaps.tick();
        crate::lidar_catalog::tick(ctx, &mut self.model);
        self.model.sync_ghostmaps_reports();
        self.model.tick_event_follow(ctx.input(|i| i.time));
        if let Some(recap) = &mut self.model.follow_recaps.active {
            recap.tick_seismic(ctx);
        }

        // The Atlas UI follows the solar clock even when terrain uses studio light.
        let earth_atlas = self.model.map_theme == theme::MapTheme::Atlas
            && self.model.active_body == crate::model::ActiveBody::Earth;
        if self.model.show_stellar_correspondence || earth_atlas {
            if self.model.stellar_live {
                let now_unix = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64();
                self.model.stellar_jd = crate::stellar_time::unix_to_jd(now_unix);
            } else if self.model.stellar_anim_speed != 0.0 {
                let dt = ctx.input(|i| i.stable_dt) as f64;
                self.model.stellar_jd += self.model.stellar_anim_speed * dt;
                ctx.request_repaint();
            }
        }

        if let Some(day) = &mut self.model.station_day {
            day.poll();
        }

        // Advance the replay playhead and request a repaint while running.
        if let Some(state) = &mut self.model.replay_state {
            let needs_repaint = state.tick();
            if needs_repaint {
                ctx.request_repaint();
            }
        }

        // Synchronize the unified Master UTC Clock across recaps, replays, sunlight & weather.
        let now_utc_ms = chrono::Utc::now().timestamp_millis();
        if let Some(recap) = self.model.follow_recaps.active.as_ref() {
            let secs = recap.replay.unix_at_elapsed(recap.replay.wall_elapsed());
            self.model.master_clock.set_external((secs * 1000.0) as i64);
        } else if self.model.replay_mode
            && let Some(state) = self.model.replay_state.as_ref()
        {
            let secs = state.unix_at_elapsed(state.wall_elapsed());
            self.model.master_clock.set_external((secs * 1000.0) as i64);
        } else {
            if matches!(
                self.model.master_clock.mode(),
                crate::model::clock::ClockMode::External { .. }
            ) {
                self.model.master_clock.set_live();
            }
            let dt = ctx.input(|i| i.stable_dt) as f64;
            if self.model.master_clock.tick(dt, now_utc_ms) {
                ctx.request_repaint();
            }
        }
        if self.model.master_clock.sync_subsystems && !self.model.master_clock.is_live() {
            let utc_s = self.model.master_clock.utc_secs() as i64;
            self.model.global_weather.sync_to_unix(utc_s);
        }

        // Opt-in loopback agent harness, autonomous AI Director & ReverbTTS narrator
        self.agent_harness.sync_lifecycle(
            self.model.agent_voice.agent_harness_enabled,
            self.model.agent_voice.agent_harness_port,
        );
        self.model.agent_harness_status = self.agent_harness.status.clone();

        // Deliver any completed viewport screenshot to the AI Director and HTTP /v1/screenshot.
        let mut captured_screenshot: Option<std::sync::Arc<egui::ColorImage>> = None;
        ctx.input(|i| {
            if i.pointer.any_down() {
                self.agent_harness.cancel_flight();
            }
            for event in &i.events {
                if let egui::Event::Screenshot { image, .. } = event {
                    captured_screenshot = Some(std::sync::Arc::clone(image));
                }
            }
        });
        if let Some(img) = captured_screenshot {
            self.screenshot_in_flight = false;
            if let Some(jpeg) = crate::agent_director::encode_viewport_screenshot_jpeg(&img) {
                self.agent_harness.set_latest_screenshot(jpeg.clone());
                self.agent_director.deliver_screenshot(jpeg, &self.model);
            }
        }

        self.agent_director.tick(
            &mut self.model,
            &mut self.agent_harness,
            &mut self.narrator,
            self.event_radio.is_playing(),
        );
        self.agent_harness
            .publish_and_drain(&mut self.model, &mut self.narrator);

        if !self.screenshot_in_flight
            && (self.agent_director.wants_screenshot() || self.agent_harness.wants_screenshot())
        {
            self.screenshot_in_flight = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
        }

        if let Some(test_text) = self.model.pending_test_narration.take() {
            self.narrator.enqueue(
                test_text,
                "TEST",
                crate::narrator::SpeechPriority::High,
                &self.model.agent_voice,
            );
        }
        self.narrator
            .tick(&self.model, self.event_radio.is_playing());
        self.model.active_narrator_caption = self.narrator.active_caption();
        self.model.narrator_status = self.narrator.status_summary();

        theme::sync_view(ctx, &self.model);
        // The USGS quake feed polls with no key configured, so the frame loop
        // must keep ticking even when no API keys are present.
        ctx.request_repaint_after(Duration::from_secs(1));
    }
}

impl Drop for DashboardApp {
    fn drop(&mut self) {
        factal_stream::shutdown();
        usgs_stream::shutdown();
        open_events_stream::shutdown();
        camera_registry::shutdown();
        deflock_source::shutdown();
        fire_source::shutdown();
        panels::world_map::srtm_focus_cache::shutdown_terrain_jobs();
    }
}

impl eframe::App for DashboardApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Handle escape before hidden panels can consume it. Presentation mode
        // changes only visibility, so returning restores the operator's layout.
        self.model.target.consume_escape(ctx);
        ctx.input_mut(|input| {
            if self.model.obs_view && input.consume_key(egui::Modifiers::NONE, egui::Key::Escape) {
                self.model.obs_view = false;
            } else if input.consume_key(egui::Modifiers::NONE, egui::Key::F10) {
                self.model.obs_view = !self.model.obs_view;
            }
        });

        // Apply any commands web viewers sent (steer globe / select event) before
        // the panels read the model this frame.
        if let Some(bridge) = &self.gruve {
            bridge.drain_commands(&mut self.model);
        }

        panels::layer_file_import::poll(ctx, &mut self.model);
        self.tick(ctx);

        self.event_camera_sidebar.render(ctx, &mut self.model);

        // Preserve the panel flags while hiding operator chrome for capture.
        if !self.model.obs_view {
            panels::render_layer_drawer(ctx, &mut self.model);
            if self.model.show_event_list {
                panels::render_event_list(ctx, &mut self.model, &mut self.event_radio);
            }
        }

        panels::seismogram::render(ctx, &mut self.model.seismic.seismogram);
        panels::render_factal_brief(ctx, &mut self.model, &mut self.event_radio);

        let map_rect = egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::canvas_background()))
            .show(ctx, |ui| {
                panels::render_world_map(ui, &mut self.model)
            }).inner;

        if !self.model.obs_view {
            panels::render_settings(ctx, &mut self.model);
            panels::render_stellar_observatory(ctx, &mut self.model);
            panels::world_map::poster_export::render_dialog(
                ctx,
                &mut self.model,
                self.wgpu_render_state.as_ref(),
            );
            self.command_palette.render(ctx, &mut self.model);
        }
        self.camera_feed_viewer.render(ctx, &mut self.model);
        self.event_radio.render(ctx, self.model.selected_event());

        // Refresh the snapshot the companion web view polls, now that this frame's
        // interaction has been folded into the model.
        if let Some(bridge) = &mut self.gruve {
            bridge.update_surface(ctx, &self.model, map_rect);
            bridge.publish(&self.model);
        }
    }
}
