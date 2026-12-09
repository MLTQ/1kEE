# Orbital SAR & Orbital InSAR layers

1kEE supports two complementary offline satellite radar layers on Earth, available in **Unified 3D**, **Globe**, and **Local Earth** views under **Layers**:

1. **Orbital SAR (Sentinel-1)** — 100% global land coverage (`−58°S…+81°N`) from the Earth Big Data / NASA ASF Global Seasonal Sentinel-1 Interferometric Coherence & Backscatter dataset.
2. **Orbital InSAR (VLM)** — measured multi-resolution vertical land motion (`mm/yr`) from peer-reviewed Sentinel-1 InSAR archives worldwide.

Both layers start hidden, stream bounded windows off disk on background worker threads without holding global grids in RAM, and keep unmeasured or ocean pixels transparent.

---

## 1. Orbital SAR (`Derived/sar/`)

Enable **Layers → Orbital SAR (Sentinel-1)** and choose a physical quantity:

| Quantity | ID | Units & Scale | Physical meaning |
|---|---|---|---|
| **12-day Coherence (VV)** | `coh12` | `0.00–1.00` (`u8`, `0.01/DN`, `0 = nodata`) | Sentinel-1 C-band 12-day interferometric phase coherence. High values highlight rigid bedrock, concrete, arid geology, and persistent urban scatterers; low values highlight forests, water, and rapidly disturbed surfaces. |
| **Radar Backscatter (VV)** | `amp` | `−28…+10 dB` (`u8` quantized at `0.15 dB`, `0 = nodata`, converted via `20 log10(DN) − 83`) | C-band VV backscatter amplitude. Highlights surface roughness, mountain scarps, coastlines, and built infrastructure. |

### 3-Tier Multi-Resolution Pyramid

- **Tier 0 — Global Overview (`overview_4096x2048.bil`)**: 8 MiB global equirectangular overview painted continuously at wide zoom so pans never flash blank.
- **Tier 1 — Global ~1 km Mosaic (`global_36000x18000.bil`)**: 100 pixels/degree (`−58°S…+81°N`, 648 MiB per product). Random-access row seeks read only the visible viewport columns, including dateline wrapping.
- **Tier 2 — Native ~90 m 1°×1° Tiles (`tiles/lat+33_lon-119.bil`)**: 3 arcsec (`1200×1200`, 1.44 MiB per land cell). When zoomed inside an `≤ 8°` window, 1kEE composites any installed 90 m tiles pixel-accurately and seamlessly falls back to Tier 1 (`1 km`) for cells without a local 90 m tile.

### Sources & Preparation

- **Source:** Kellndorfer et al. (2022), *Global seasonal Sentinel-1 interferometric coherence and backscatter data set*, Scientific Data 9, 73 (`https://doi.org/10.1038/s41597-022-01227-3`), hosted anonymously on AWS Open Data (`s3://sentinel-1-global-coherence-earthbigdata`).
- **Prepare on data drive** (requires Python 3.11+, `numpy`, `curl`, and GDAL):

```bash
python3 scripts/fetch_sar.py --asset-root /run/media/m/Minkowski --products coh12 amp --tile-pack world_priority
```

Use `--tile-pack global` or `--bbox W S E N` to populate native 90 m tiles over additional regions on Earth. Existing valid tiles are cached and never re-downloaded.

---

## 2. Orbital InSAR Vertical Land Motion (`Derived/insar/`)

Enable **Layers → Orbital InSAR (VLM)** to view measured satellite vertical land motion (`mm/yr`) with selectable color saturation (`±10`, `±25`, or `±100 mm/yr`) and live opacity control.

- **Orange / red** denotes negative vertical velocity (**subsidence** / downward ground motion).
- **Dark slate** denotes near-zero motion.
- **Cyan / blue** denotes positive vertical velocity (**uplift**).
- **Unmeasured cells remain transparent** — no synthetic global interpolation is fabricated over areas lacking measured InSAR data.

### Sparse Variable-Resolution Tile Pyramid

Because measured Sentinel-1 InSAR velocity archives vary in spatial resolution worldwide, `Derived/insar/` stores:

- `overview_4096x2048.bil` (`Int16`, `0.1 mm/yr`, `-32768 = nodata`): area-averaged global overview across all prepared tiles.
- `tiles/lat<±SS>_lon<±WWW>.bil` (`Int16`, `0.1 mm/yr`, north-up little-endian) + `manifest.json`: sparse 1°×1° tiles where each cell stores its own native pixel dimensions (e.g. `1200×1200` ~90 m over California and Hawaiʻi, `1000×1000` ~100 m over Iran, `720×720` ~150 m over US Atlantic/Gulf coasts, `480×480` ~250 m for COMET-LiCS tracks, and `60×60` for global coastal VLM).

### Included Zero-Auth Archives

| Source ID | Region | Native Posting | Citation |
|---|---|---|---|
| `ca_vlm` | California (2015–2023) | ~90 m (`1200×1200`) | Govorcin et al. (2024), Zenodo `11154177` |
| `hawaii_vlm` | Hawaiʻi (7 islands, 2014–2023) | ~90 m (`1200×1200`) | *Comm. Earth & Environment* (2025), Zenodo `14797087` |
| `iran_vlm` | Iran (106 subsidence basins) | ~100 m (`1000×1000`) | Haghighi & Motagh (2024), *JGR Solid Earth*, Zenodo `13754200` |
| `us_atlantic` | US Atlantic Coast (14 states) | ~150 m (`720×720`) | Ohenhen & Shirzaei (2024), *PNAS Nexus*, Figshare `19350959` |
| `us_gulf` | US Gulf Coast (TX–FL) | ~150 m (`720×720`) | Ohenhen & Shirzaei, Figshare `22731326` |
| `comet_lics` | Global Sentinel-1 tracks (175 tracks) | ~250 m (`480×480`) | COMET-LiCS / JASMIN public archive |
| `global_coastal` | Global coastlines | ~1.8 km (`60×60`) | Oelsmann et al. (2026), *Nature Comm.*, Zenodo `19830370` |

### Preparation

```bash
python3 scripts/fetch_insar.py --asset-root /run/media/m/Minkowski \
  --sources ca_vlm hawaii_vlm iran_vlm global_coastal us_atlantic us_gulf comet_lics
```

Incremental runs preserve previously prepared tiles and merge overlapping regions by physical source priority (finer calibrated VLM archives never get overwritten by coarser layers).

---

## 3. Fused Void & Deflection Index (`Derived/vdi/`)

Enable **Layers → Fused Void & Deflection (VDI)** to view the concordance-gated multi-modal fusion of up to five independent physical observables per pixel:

1. Dual-band multi-quake seismic wave-speed residual (`−z_speed`)
2. Multi-quake vertical site amplification / resonance (`+z_amp`)
3. Dense 5-minute GNSS `M₂` lunar body-tide residual (`z_tide`, polarity-aligned)
4. NOAA 4 km Isostatic + high-pass local gravity (`−z_grav`)
5. Orbital Sentinel-1 InSAR vertical land motion (`−z_insar`) + local high-pass bowl cue

Each pixel is stored as 4 little-endian bytes (`i16` VDI in `0.01 σ`, `u8` concordance `0–100%`, `u8` active modality count `1–5`), enabling interactive **polarity** (`Both` / `Void +VDI` / `Rigid −VDI`), **`Min |VDI| (σ)`**, **`Concordance (%)`**, **`Modalities (1+ / 3+ / 4+ / 5)`**, and **opacity** controls directly in the Layers drawer.

- **Warm orange → magenta (`+VDI`)**: Void / cavity / soft / subsiding / missing-mass signature.
- **Electric cyan (`−VDI`)**: Rigid / dense / uplifting / high-velocity signature.

### Preparation

```bash
python3 scripts/build_vdi.py --asset-root /run/media/m/Minkowski --hotbod-root ~/Code/HOTBOD
```

---

## Validation

```bash
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest scripts/test_fetch_sar.py scripts/test_fetch_insar.py scripts/test_build_vdi.py
cargo test -p one-thousand-electric-eye-desktop sar
cargo test -p one-thousand-electric-eye-desktop vdi
cargo test -p one-thousand-electric-eye-desktop real_minkowski -- --ignored --nocapture
```
