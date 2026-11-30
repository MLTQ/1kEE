pub(crate) mod seismogram;
mod camera_list;
pub(crate) mod command_palette;
mod event_camera_sidebar;
mod event_chyron;
mod event_list;
mod event_radio;
mod factal_brief;
mod follow_recap;
pub(crate) mod layer_drawer;
pub(crate) mod layer_file_import;
mod map_rail;
mod offline_regions;
mod replay_controls;
pub(crate) mod settings;
mod status_log;
mod stellar_observatory;
pub(crate) mod terrain_library;
pub(crate) mod world_map;

pub use command_palette::CommandPalette;
pub use event_list::render_event_list;
pub use event_camera_sidebar::EventCameraSidebar;
pub(crate) use event_camera_sidebar::nearby_preview;
pub use event_radio::EventRadio;
pub use factal_brief::render_factal_brief;
pub use layer_drawer::render_layer_drawer;
pub use replay_controls::render_replay_controls;
pub use settings::render_settings;
pub use stellar_observatory::render_stellar_observatory;
pub use world_map::render_world_map;

#[cfg(test)]
pub(crate) fn draw_follow_recap_test(
    painter: &egui::Painter,
    viewport: egui::Rect,
    recap: &crate::model::follow_recap::RegionalRecap,
) {
    follow_recap::draw(painter, viewport, recap, false);
}
