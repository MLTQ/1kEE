//! Fused Void & Deflection Index (VDI) layer combining seismic, GPS M2 tide, gravity & InSAR.
mod grid;
mod render;

use super::layer_snapshot::Snapshot;
use crate::model::{ActiveBody, AppModel, sar::VdiPolarity};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub(super) use render::{draw_globe, draw_local, draw_unified};

#[derive(Clone, PartialEq, Eq)]
struct Request {
    root: Option<PathBuf>,
    filter: grid::Filter,
    window: Option<grid::Window>,
    max_edge: usize,
}

struct LoadedImage {
    texture: egui::TextureHandle,
    window: Option<grid::Window>,
    tiles_used: usize,
    total_tiles: usize,
    max_modalities: u8,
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
    filter: grid::Filter,
    window: Option<grid::Window>,
    scene: Scene,
) -> Option<Arc<Result<LoadedImage, String>>> {
    let request = Request {
        root: root.map(Path::to_path_buf),
        filter,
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
        "fused-vdi-image",
        |a, b| a.root == b.root && a.filter == b.filter,
        move |request| {
            let result = (|| {
                let derived = crate::terrain_assets::find_derived_root(request.root.as_deref())
                    .ok_or_else(|| {
                        "Prepare Fused VDI data in the selected Derived folder first.".to_string()
                    })?;
                let read = grid::read_image(
                    &derived.join("vdi"),
                    request.window,
                    request.filter,
                    request.max_edge,
                )?;
                Ok(LoadedImage {
                    texture: wake.load_texture(
                        "fused-vdi",
                        read.image,
                        egui::TextureOptions::LINEAR,
                    ),
                    window: request.window,
                    tiles_used: read.tiles_used,
                    total_tiles: read.total_tiles,
                    max_modalities: read.max_modalities,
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
                    "VDI · global overview ({} tiles · up to {} modalities)",
                    loaded.total_tiles, loaded.max_modalities
                )
            } else if loaded.tiles_used == 0 {
                format!("No VDI tiles match filter ({} prepared)", loaded.total_tiles)
            } else {
                let spacing = loaded
                    .best_spacing_m
                    .map(|m| format!("~{m} m"))
                    .unwrap_or_else(|| "native".into());
                let src_preview = if loaded.sources.len() <= 3 {
                    loaded.sources.join(", ")
                } else {
                    format!(
                        "{}, +{}",
                        loaded.sources[..2].join(", "),
                        loaded.sources.len() - 2
                    )
                };
                format!(
                    "VDI · {spacing} · up to {}-mod ({} tiles · {src_preview})",
                    loaded.max_modalities, loaded.tiles_used
                )
            }
        }
        Some(Err(error)) => error.clone(),
        None => "Computing Fused VDI view…".into(),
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
            egui::Checkbox::new(&mut model.vdi.enabled, "Fused Void & Deflection (VDI)"),
        )
        .on_hover_text(
            "Concordance-gated HOTBOD multi-modal fusion: Seismic speed + Site amp + GPS M₂ tide + 4 km Gravity + Sentinel-1 InSAR. +VDI = void/soft/subsiding; −VDI = rigid/dense.",
        )
        .on_disabled_hover_text("Available on Earth");
    if response.changed() && !model.vdi.enabled {
        clear();
    }
    if !model.vdi.enabled {
        return;
    }
    let before = grid::Filter::new(
        model.vdi.polarity,
        model.vdi.min_sigma,
        model.vdi.min_concordance,
        model.vdi.min_modalities,
    );
    ui.indent("fused-vdi-controls", |ui| {
        egui::ComboBox::from_id_salt("fused-vdi-polarity")
            .selected_text(model.vdi.polarity.label())
            .show_ui(ui, |ui| {
                for option in VdiPolarity::ALL {
                    ui.selectable_value(&mut model.vdi.polarity, option, option.label());
                }
            });

        ui.add(
            egui::Slider::new(&mut model.vdi.min_sigma, 0.0..=2.5)
                .step_by(0.05)
                .suffix(" σ")
                .text("Min |VDI|"),
        );

        let mut conc_u32 = model.vdi.min_concordance as u32;
        if ui
            .add(
                egui::Slider::new(&mut conc_u32, 0..=90)
                    .step_by(5.0)
                    .suffix("%")
                    .text("Concordance"),
            )
            .changed()
        {
            model.vdi.min_concordance = conc_u32 as u8;
        }

        ui.horizontal(|ui| {
            ui.small("Modalities:");
            for (n, lbl) in [(1u8, "1+"), (3u8, "3+"), (4u8, "4+"), (5u8, "5")] {
                ui.selectable_value(&mut model.vdi.min_modalities, n, lbl);
            }
        });

        let mut pct = model.vdi.opacity * 100.0;
        if ui
            .add(
                egui::Slider::new(&mut pct, 15.0..=100.0)
                    .step_by(5.0)
                    .suffix("%")
                    .text("Opacity"),
            )
            .changed()
        {
            model.vdi.opacity = pct / 100.0;
        }

        ui.horizontal(|ui| {
            for (v, lbl) in [(-2.0, "−2σ Rigid"), (0.0, "0"), (2.0, "+2σ Void")] {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 8.0), egui::Sense::hover());
                ui.painter().rect_filled(rect, 0.0, grid::color_swatch(v));
                ui.small(lbl);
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
            .unwrap_or_else(|| "Enable to load Fused VDI.".into());
        ui.small(status);
    });

    let after = grid::Filter::new(
        model.vdi.polarity,
        model.vdi.min_sigma,
        model.vdi.min_concordance,
        model.vdi.min_modalities,
    );
    if before != after {
        clear();
    }
}
