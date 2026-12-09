//! Unit tests for the Fused Void & Deflection Index (VDI) reader.
use super::*;

fn pack_px(vdi_centi: i16, conc: u8, nmod: u8) -> [u8; 4] {
    let b = vdi_centi.to_le_bytes();
    [b[0], b[1], conc, nmod]
}

#[test]
fn polarity_concordance_and_modality_gating_work() {
    let f_all = Filter::new(VdiPolarity::All, 0.5, 70, 3);
    // Passes: +1.8 sigma, 85% conc, 5 modalities
    let void_c = color_pixel(180, 85, 5, f_all);
    assert_ne!(void_c, egui::Color32::TRANSPARENT);
    assert!(void_c.r() > void_c.b());

    // Fails concordance gate (60% < 70%)
    assert_eq!(color_pixel(180, 60, 5, f_all), egui::Color32::TRANSPARENT);
    // Fails modality gate (2 < 3)
    assert_eq!(color_pixel(180, 85, 2, f_all), egui::Color32::TRANSPARENT);
    // Fails polarity gate when VoidOnly is selected on rigid -1.8 sigma
    let f_void = Filter::new(VdiPolarity::VoidOnly, 0.5, 0, 1);
    assert_eq!(color_pixel(-180, 90, 5, f_void), egui::Color32::TRANSPARENT);
    let f_rigid = Filter::new(VdiPolarity::RigidOnly, 0.5, 0, 1);
    let rigid_c = color_pixel(-180, 90, 5, f_rigid);
    assert_ne!(rigid_c, egui::Color32::TRANSPARENT);
    assert!(rigid_c.b() > rigid_c.r());
}

#[test]
fn sparse_vdi_tiles_respect_modality_filter_and_resolution() {
    let tmp = std::env::temp_dir().join(format!("1kee-vdi-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let tiles = tmp.join("tiles");
    std::fs::create_dir_all(&tiles).unwrap();

    // Tile 1: 5-modality void (+1.90 sigma, 90% conc)
    let mut t1 = Vec::with_capacity(40 * 40 * 4);
    for _ in 0..(40 * 40) {
        t1.extend_from_slice(&pack_px(190, 90, 5));
    }
    std::fs::write(tiles.join("lat+35_lon-120.bil"), t1).unwrap();

    // Tile 2: 1-modality tile (-1.50 sigma, 75% conc)
    let mut t2 = Vec::with_capacity(20 * 20 * 4);
    for _ in 0..(20 * 20) {
        t2.extend_from_slice(&pack_px(-150, 75, 1));
    }
    std::fs::write(tiles.join("lat+35_lon-119.bil"), t2).unwrap();

    let manifest = serde_json::json!({
        "schema": 1,
        "units": "sigma",
        "scale": 0.01,
        "nodata": -32768,
        "bytes_per_pixel": 4,
        "tiles": {
            "lat+35_lon-120": {"size": [40, 40], "max_mod": 5, "sources": ["california", "ca_vlm"]},
            "lat+35_lon-119": {"size": [20, 20], "max_mod": 1, "sources": ["comet_lics"]}
        }
    });
    std::fs::write(tmp.join("manifest.json"), manifest.to_string()).unwrap();

    let win = Window::from_bounds(-120.0, 35.0, -118.0, 36.0).unwrap();
    // Filter requiring >=4 modalities should skip Tile 2 completely
    let res = read_image(&tmp, Some(win), Filter::new(VdiPolarity::All, 0.2, 50, 4), 400).unwrap();
    assert_eq!(res.tiles_used, 1);
    assert_eq!(res.max_modalities, 5);
    let [w, h] = res.image.size;
    assert_ne!(res.image.pixels[(h / 2) * w + w / 4], egui::Color32::TRANSPARENT);
    assert_eq!(res.image.pixels[(h / 2) * w + (w * 3) / 4], egui::Color32::TRANSPARENT);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
#[ignore = "Requires prepared VDI data on /run/media/m/Minkowski/Derived/vdi"]
fn real_minkowski_vdi_loads_overview_and_5mod_california_tiles() {
    let root = std::path::Path::new("/run/media/m/Minkowski/Derived/vdi");
    assert!(root.is_dir(), "Minkowski VDI directory missing");
    let f = Filter::new(VdiPolarity::All, 0.25, 0, 1);
    let ov = read_image(root, None, f, 4096).unwrap();
    assert!(ov.total_tiles > 100);
    assert!(ov.max_modalities >= 5);
    assert!(ov.image.pixels.iter().any(|&p| p != egui::Color32::TRANSPARENT));

    // California (35..37, -121..-119) should load 5-modality fused ~185 m tiles
    let ca = Window::from_bounds(-121.0, 35.0, -119.0, 37.0).unwrap();
    let detail = read_image(root, Some(ca), Filter::new(VdiPolarity::All, 0.25, 50, 5), 2048).unwrap();
    assert!(detail.tiles_used >= 2);
    assert_eq!(detail.max_modalities, 5);
    assert!(detail.image.pixels.iter().any(|&p| p != egui::Color32::TRANSPARENT));
}
