//! Unit tests for the sparse multi-resolution Orbital InSAR VLM reader.
use super::*;

#[test]
fn insar_colormap_distinguishes_subsidence_uplift_and_nodata() {
    assert_eq!(color(NODATA, 25.0), egui::Color32::TRANSPARENT);
    let sub = color(-200, 25.0); // -20.0 mm/yr
    let up = color(200, 25.0); // +20.0 mm/yr
    assert!(sub.r() > sub.b(), "subsidence should be warm orange/red");
    assert!(up.b() > up.r(), "uplift should be cool cyan/blue");
}

#[test]
fn variable_resolution_sparse_tiles_composite_with_transparent_gaps() {
    let tmp = std::env::temp_dir().join(format!("1kee-insar-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let tiles = tmp.join("tiles");
    std::fs::create_dir_all(&tiles).unwrap();

    // Tile 1: lat [33, 34], lon [-119, -118] at 100x100, subsiding -15.0 mm/yr (-150)
    let t1_bytes: Vec<u8> = (-150i16)
        .to_le_bytes()
        .repeat(100 * 100);
    std::fs::write(tiles.join("lat+33_lon-119.bil"), t1_bytes).unwrap();

    // Tile 2: lat [33, 34], lon [-117, -116] at 20x20, uplifting +12.0 mm/yr (+120)
    let t2_bytes: Vec<u8> = (120i16)
        .to_le_bytes()
        .repeat(20 * 20);
    std::fs::write(tiles.join("lat+33_lon-117.bil"), t2_bytes).unwrap();

    // Middle cell lon [-118, -117] intentionally absent -> must remain transparent.
    let manifest = serde_json::json!({
        "schema": 1,
        "units": "mm/yr",
        "scale": 0.1,
        "nodata": -32768,
        "tiles": {
            "lat+33_lon-119": {"size": [100, 100], "source": "ca_vlm"},
            "lat+33_lon-117": {"size": [20, 20], "source": "comet_lics"}
        }
    });
    std::fs::write(tmp.join("manifest.json"), manifest.to_string()).unwrap();

    let win = Window::from_bounds(-119.0, 33.0, -116.0, 34.0).unwrap();
    let res = read_image(&tmp, Some(win), 25.0, 600).unwrap();
    assert_eq!(res.tiles_used, 2);
    assert_eq!(res.total_tiles, 2);
    assert_eq!(res.sources, vec!["ca_vlm".to_string(), "comet_lics".to_string()]);
    let [w, h] = res.image.size;
    assert_eq!(w, 300);
    assert_eq!(h, 100);

    // Left third: subsiding (-15.0 mm/yr)
    assert_eq!(res.image.pixels[(h / 2) * w + w / 6], color(-150, 25.0));
    // Middle third: unmeasured -> transparent
    assert_eq!(res.image.pixels[(h / 2) * w + w / 2], egui::Color32::TRANSPARENT);
    // Right third: uplifting (+12.0 mm/yr)
    assert_eq!(res.image.pixels[(h / 2) * w + (w * 5) / 6], color(120, 25.0));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
#[ignore = "Requires prepared InSAR data on /run/media/m/Minkowski/Derived/insar"]
fn real_minkowski_insar_loads_overview_and_native_california_tiles() {
    let root = std::path::Path::new("/run/media/m/Minkowski/Derived/insar");
    assert!(root.is_dir(), "Minkowski InSAR directory missing");
    let ov = read_image(root, None, 25.0, 4096).unwrap();
    assert!(ov.total_tiles > 0);
    assert!(ov.image.pixels.iter().any(|&p| p != egui::Color32::TRANSPARENT));

    // Central Valley / LA (34..37, -121..-118) should load native ~90m California tiles
    let ca = Window::from_bounds(-121.0, 34.0, -118.0, 37.0).unwrap();
    let detail = read_image(root, Some(ca), 25.0, 2048).unwrap();
    assert!(detail.tiles_used >= 4, "expected >=4 CA tiles, got {}", detail.tiles_used);
    assert!(detail.image.pixels.iter().any(|&p| p != egui::Color32::TRANSPARENT));
}
