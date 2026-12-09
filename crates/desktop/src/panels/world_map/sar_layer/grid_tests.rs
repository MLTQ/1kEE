//! Unit tests for the 3-tier Sentinel-1 SAR reader.
use super::*;
use std::io::Write;

#[test]
fn canonical_tile_names_and_colors_preserve_nodata() {
    assert_eq!(canonical_tile_name(33, -119), "lat+33_lon-119.bil");
    assert_eq!(canonical_tile_name(-35, 151), "lat-35_lon+151.bil");
    assert_eq!(color(SarKind::Coherence12, 0), egui::Color32::TRANSPARENT);
    assert_eq!(color(SarKind::Backscatter, 0), egui::Color32::TRANSPARENT);
    assert_ne!(color(SarKind::Coherence12, 85), egui::Color32::TRANSPARENT);
    assert_ne!(color(SarKind::Backscatter, 180), egui::Color32::TRANSPARENT);
}

#[test]
fn native_90m_tile_overrides_global_1km_and_falls_back_elsewhere() {
    let tmp = std::env::temp_dir().join(format!(
        "1kee-sar-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let tiles = tmp.join("tiles");
    std::fs::create_dir_all(&tiles).unwrap();

    // Create a sparse global_36000x18000.bil with exact length (648 MB sparse on Linux tmpfs/ext4).
    let global_path = tmp.join("global_36000x18000.bil");
    let mut f = std::fs::File::create(&global_path).unwrap();
    f.set_len((GLOBAL_WIDTH * GLOBAL_HEIGHT) as u64).unwrap();
    // Write value 20 into lat [33, 34], lon [-118, -117] (row y = (90-33.5)*100 = 5650, x = (-117.5+180)*100 = 6250)
    let row_y = 5650usize;
    let col_x = 6250usize;
    f.seek(SeekFrom::Start((row_y * GLOBAL_WIDTH + col_x) as u64))
        .unwrap();
    f.write_all(&[20u8; 50]).unwrap();
    drop(f);

    // Create one native 90m tile for lat [33, 34], lon [-119, -118] filled with value 95
    let tile_path = tiles.join(canonical_tile_name(33, -119));
    std::fs::write(&tile_path, vec![95u8; TILE_SIZE * TILE_SIZE]).unwrap();

    // Request a 2-degree window spanning [-119, -117] x [33, 34]:
    // left half has native 90m tile (95), right half falls back to global 1km (20 at center)
    let win = Window::from_bounds(-119.0, 33.0, -117.0, 34.0).unwrap();
    let res = read_image(&tmp, SarKind::Coherence12, Some(win), 400).unwrap();
    assert_eq!(res.tier, TierUsed::Native90m { tiles: 1 });
    let [w, h] = res.image.size;
    assert_eq!(w, 400);
    assert_eq!(h, 400);

    // Left half center pixel (lon -118.5, lat 33.5) -> native tile value 95
    let left_px = res.image.pixels[(h / 2) * w + (w / 4)];
    assert_eq!(left_px, color(SarKind::Coherence12, 95));

    // Right half pixel inside our written band (lon -117.3, lat 33.5) -> fallback value 20
    let right_px = res.image.pixels[(h / 2) * w + (w * 3 / 4)];
    assert_eq!(right_px, color(SarKind::Coherence12, 20));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
#[ignore = "Requires prepared SAR data on /run/media/m/Minkowski/Derived/sar"]
fn real_minkowski_sar_loads_global_and_90m_tiles() {
    let root = std::path::Path::new("/run/media/m/Minkowski/Derived/sar/coh12");
    assert!(root.is_dir(), "Minkowski SAR directory missing");
    let ov = read_image(root, SarKind::Coherence12, None, 4096).unwrap();
    assert_eq!(ov.tier, TierUsed::Overview);
    assert!(ov.image.pixels.iter().any(|&p| p != egui::Color32::TRANSPARENT));

    // Los Angeles (33..35, -119..-117) should hit native 90 m tiles!
    let la = Window::from_bounds(-119.0, 33.0, -117.0, 35.0).unwrap();
    let detail = read_image(root, SarKind::Coherence12, Some(la), 2048).unwrap();
    match detail.tier {
        TierUsed::Native90m { tiles } => assert!(tiles >= 2, "expected LA 90m tiles, got {tiles}"),
        other => panic!("expected Native90m tier over LA, got {other:?}"),
    }
    assert!(detail.image.pixels.iter().any(|&p| p != egui::Color32::TRANSPARENT));
}
