//! Global + Regional Orbital InSAR Vertical Land Motion (mm/yr) layer.
mod grid;
mod render;

use super::layer_snapshot::Snapshot;
use crate::model::{ActiveBody, AppModel, sar::InsarScale};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub(super) use render::{draw_globe, draw_local, draw_unified};

#[derive(Clone, PartialEq, Eq)]
struct Request {
    root: Option<PathBuf>,
    scale: InsarScale,
    window: Option<grid::Window>,
    max_edge: usize,
}

struct LoadedImage {
    texture: egui::TextureHandle,
    window: Option<grid::Window>,
    tiles_used: usize,
    total_tiles: usize,
    best_spacing_m: Option<u32>,
    sources: Vec<String>,
}

#[derive(Clone, Copy)]
enum Scene {
    Overview,
    Detail,
    Local,
}

#[derive(Default)]
struct Cache {
    image: Snapshot<Request, Result<LoadedImage, String>>,
    status: String,
}

static OVERVIEW: OnceLock<Mutex<Cache>> = OnceLock::new();
static DETAIL: OnceLock<Mutex<Cache>> = OnceLock::new();
static LOCAL: OnceLock<Mutex<Cache>> = OnceLock::new();

fn cache(scene: Scene) -> &'static Mutex<Cache> {
    match scene {
        Scene::Overview => &OVERVIEW,
        Scene::Detail => &DETAIL,
        Scene::Local => &LOCAL,
    }
    .get_or_init(Default::default)
}

fn texture(
    ctx: &egui::Context,
    root: Option<&Path>,
    scale: InsarScale,
    window: Option<grid::Window>,
    scene: Scene,
) -> Option<Arc<Result<LoadedImage, String>>> {
    let request = Request {
        root: root.map(Path::to_path_buf),
        scale,
        window,
        max_edge: ctx.input(|i| i.max_texture_side).clamp(
            1,
            match scene {
                Scene::Local => 1536,
                Scene::Detail => 2048,
                Scene::Overview => 4096,
            },
        ),
    };
    let wake = ctx.clone();
    let mut cache = cache(scene).lock().ok()?;
    let image = cache.image.get(
        request,
        "orbital-insar-image",
        |a, b| a.root == b.root && a.scale == b.scale,
        move |request| {
            let result = (|| {
                let derived = crate::terrain_assets::find_derived_root(request.root.as_deref())
                    .ok_or_else(|| {
                        "Prepare Orbital InSAR data in the selected Derived folder first."
                            .to_string()
                    })?;
                let read = grid::read_image(
                    &derived.join("insar"),
                    request.window,
                    request.scale.limit_mm_yr(),
                    request.max_edge,
                )?;
                Ok(LoadedImage {
                    texture: wake.load_texture(
                        "orbital-insar",
                        read.image,
                        egui::TextureOptions::LINEAR,
                    ),
                    window: request.window,
                    tiles_used: read.tiles_used,
                    total_tiles: read.total_tiles,
                    best_spacing_m: read.best_spacing_m,
                    sources: read.sources,
                })
            })();
            Some(result)
        },
    );
    cache.status = match image.as_deref() {
        Some(Ok(loaded)) => {
            if loaded.window.is_none() {
                format!(
                    "InSAR VLM · global overview ({} tiles across {} archives)",
                    loaded.total_tiles,
                    loaded.sources.len()
                )
            } else if loaded.tiles_used == 0 {
                format!(
                    "No InSAR tiles in view ({} prepared worldwide)",
                    loaded.total_tiles
                )
            } else {
                let spacing = loaded
                    .best_spacing_m
                    .map(|m| format!("~{m} m"))
                    .unwrap_or_else(|| "native".into());
                format!(
                    "InSAR VLM · {spacing} ({} tiles · {})",
                    loaded.tiles_used,
                    loaded.sources.join(", ")
                )
            }
        }
        Some(Err(error)) => error.clone(),
        None => "Loading Orbital InSAR…".into(),
    };
    if image.is_none() {
        ctx.request_repaint_after(std::time::Duration::from_millis(180));
    }
    image
}

pub(super) fn clear() {
    for state in [&OVERVIEW, &DETAIL, &LOCAL] {
        if let Some(cache) = state.get()
            && let Ok(mut cache) = cache.lock()
        {
            cache.image.clear();
            cache.status.clear();
        }
    }
}

pub(crate) fn controls(ui: &mut egui::Ui, model: &mut AppModel) {
    let response = ui
        .add_enabled(
            model.active_body == ActiveBody::Earth,
            egui::Checkbox::new(&mut model.insar.enabled, "Orbital InSAR (VLM)"),
        )
        .on_hover_text(
            "Measured Sentinel-1 orbital vertical land motion (mm/yr). Subsidence = orange/red, uplift = cyan/blue. Unmeasured regions stay transparent.",
        )
        .on_disabled_hover_text("Available on Earth");
    if response.changed() && !model.insar.enabled {
        clear();
    }
    if !model.insar.enabled {
        return;
    }
    let before = model.insar.scale;
    ui.indent("orbital-insar-controls", |ui| {
        egui::ComboBox::from_id_salt("orbital-insar-scale")
            .selected_text(model.insar.scale.label())
            .show_ui(ui, |ui| {
                for option in InsarScale::ALL {
                    ui.selectable_value(&mut model.insar.scale, option, option.label());
                }
            });
        let mut pct = model.insar.opacity * 100.0;
        if ui
            .add(
                egui::Slider::new(&mut pct, 15.0..=100.0)
                    .step_by(5.0)
                    .suffix("%")
                    .text("Opacity"),
            )
            .changed()
        {
            model.insar.opacity = pct / 100.0;
        }
        let lim = model.insar.scale.limit_mm_yr();
        let lim_raw = (lim * 10.0).round() as i16;
        ui.horizontal(|ui| {
            for (raw, label) in [
                (-lim_raw, format!("−{lim:.0}")),
                (0, "0".into()),
                (lim_raw, format!("+{lim:.0}")),
            ] {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 8.0), egui::Sense::hover());
                ui.painter().rect_filled(rect, 0.0, grid::color(raw, lim));
                ui.small(label);
            }
        });
        ui.small("mm/yr · orange = sinking, cyan = rising");
        let status = [Scene::Detail, Scene::Local, Scene::Overview]
            .into_iter()
            .find_map(|s| {
                cache(s)
                    .lock()
                    .ok()
                    .and_then(|c| (!c.status.is_empty()).then(|| c.status.clone()))
            })
            .unwrap_or_else(|| "Enable to load Orbital InSAR.".into());
        ui.small(status);
    });
    if before != model.insar.scale {
        clear();
    }
}
