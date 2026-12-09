//! Global Sentinel-1 Orbital SAR layer (12-day VV Coherence & VV Backscatter).
mod grid;
mod render;

use super::layer_snapshot::Snapshot;
use crate::model::{ActiveBody, AppModel, sar::SarKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub(super) use render::{draw_globe, draw_local, draw_unified};

#[derive(Clone, PartialEq, Eq)]
struct Request {
    root: Option<PathBuf>,
    kind: SarKind,
    window: Option<grid::Window>,
    max_edge: usize,
}

struct LoadedImage {
    texture: egui::TextureHandle,
    window: Option<grid::Window>,
    tier: grid::TierUsed,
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
    kind: SarKind,
    window: Option<grid::Window>,
    scene: Scene,
) -> Option<Arc<Result<LoadedImage, String>>> {
    let request = Request {
        root: root.map(Path::to_path_buf),
        kind,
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
        "orbital-sar-image",
        |a, b| a.root == b.root && a.kind == b.kind,
        move |request| {
            let result = (|| {
                let derived = crate::terrain_assets::find_derived_root(request.root.as_deref())
                    .ok_or_else(|| {
                        "Prepare Sentinel-1 SAR data in the selected Derived folder first."
                            .to_string()
                    })?;
                let product_dir = derived.join("sar").join(request.kind.id());
                let read =
                    grid::read_image(&product_dir, request.kind, request.window, request.max_edge)?;
                Ok(LoadedImage {
                    texture: wake.load_texture(
                        "orbital-sar",
                        read.image,
                        egui::TextureOptions::LINEAR,
                    ),
                    window: request.window,
                    tier: read.tier,
                })
            })();
            Some(result)
        },
    );
    cache.status = match image.as_deref() {
        Some(Ok(loaded)) => match loaded.tier {
            grid::TierUsed::Overview => format!("Sentinel-1 {} · global overview", kind.id()),
            grid::TierUsed::Global1km => format!("Sentinel-1 {} · 1 km global", kind.id()),
            grid::TierUsed::Native90m { tiles } => {
                format!("Sentinel-1 {} · 90 m native ({tiles} tiles)", kind.id())
            }
        },
        Some(Err(error)) => error.clone(),
        None => format!("Loading Sentinel-1 {}…", kind.id()),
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
            egui::Checkbox::new(&mut model.sar.enabled, "Orbital SAR (Sentinel-1)"),
        )
        .on_hover_text(
            "Global Sentinel-1 C-band radar coherence and backscatter (~1 km global + ~90 m native tiles).",
        )
        .on_disabled_hover_text("Available on Earth");
    if response.changed() && !model.sar.enabled {
        clear();
    }
    if !model.sar.enabled {
        return;
    }
    let before = model.sar.kind;
    ui.indent("orbital-sar-controls", |ui| {
        egui::ComboBox::from_id_salt("orbital-sar-kind")
            .selected_text(model.sar.kind.label())
            .show_ui(ui, |ui| {
                for option in SarKind::ALL {
                    ui.selectable_value(&mut model.sar.kind, option, option.label());
                }
            });
        ui.small(model.sar.kind.description());
        let mut pct = model.sar.opacity * 100.0;
        if ui
            .add(
                egui::Slider::new(&mut pct, 15.0..=100.0)
                    .step_by(5.0)
                    .suffix("%")
                    .text("Opacity"),
            )
            .changed()
        {
            model.sar.opacity = pct / 100.0;
        }
        ui.horizontal(|ui| {
            let swatches: &[(u8, &str)] = match model.sar.kind {
                SarKind::Coherence12 => &[(10, "0.1"), (50, "0.5"), (95, "0.95")],
                SarKind::Backscatter => &[(25, "−24 dB"), (128, "−9 dB"), (235, "+7 dB")],
            };
            for &(v, label) in swatches {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 8.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(rect, 0.0, grid::color(model.sar.kind, v));
                ui.small(label);
            }
        });
        let status = [Scene::Detail, Scene::Local, Scene::Overview]
            .into_iter()
            .find_map(|s| {
                cache(s)
                    .lock()
                    .ok()
                    .and_then(|c| (!c.status.is_empty()).then(|| c.status.clone()))
            })
            .unwrap_or_else(|| "Enable to load Sentinel-1 SAR.".into());
        ui.small(status);
    });
    if before != model.sar.kind {
        clear();
    }
}
