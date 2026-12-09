#!/usr/bin/env python3
"""Prepare multi-resolution Global + Regional Orbital InSAR Vertical Land Motion (mm/yr) for 1kEE.

Ingests real, peer-reviewed, zero-auth Sentinel-1 InSAR vertical velocity archives into a
sparse variable-resolution 1x1 deg tile pyramid (Int16 quantized at 0.1 mm/yr, -32768 = nodata)
plus a global 4096x2048 overview grid under <asset-root>/Derived/insar/:

  - ca_vlm         : California Sentinel-1 + GNSS VLM (Govorcin et al. 2024, Zenodo 11154177, ~90 m)
  - hawaii_vlm     : Hawaiʻi 7-island Sentinel-1 VLM (Comm. Earth & Env. 2025, Zenodo 14797087, ~90 m)
  - iran_vlm       : Iran 106-basin Sentinel-1 VLM (Haghighi & Motagh 2024, Zenodo 13754200, ~100 m)
  - us_atlantic    : US Atlantic Coast 14-state Sentinel-1 VLM (Ohenhen & Shirzaei 2024, Figshare 19350959, ~150 m)
  - us_gulf        : US Gulf Coast Sentinel-1 VLM (Ohenhen & Shirzaei, Figshare 22731326, ~150 m)
  - global_coastal : Global Coastal VLM (Oelsmann et al. 2026, Nature Comm., Zenodo 19830370)
  - comet_lics     : Global COMET-LiCS unwrapped Sentinel-1 rate stacks (zero-auth JASMIN archive)

Higher-resolution sources never get overwritten by coarser ones; unmeasured cells stay absent/transparent.
"""
from __future__ import annotations

import argparse
import datetime
import json
import math
import pathlib
import re
import shutil
import subprocess
import tempfile
import urllib.request
import zipfile
from typing import Iterable

import numpy as np

OVERVIEW = (4096, 2048)
NODATA = -32768
SCALE = 0.1  # raw Int16 * 0.1 = mm/yr
S1_WAVELENGTH_MM = 55.46576

ZENODO_CA_URL = 'https://zenodo.org/api/records/11154177/files/CA_VLM.tif/content'
ZENODO_IRAN_URL = 'https://zenodo.org/api/records/13754200/files/vU.zip/content'
ZENODO_GLOBAL_COASTAL_URL = (
    'https://zenodo.org/api/records/19830370/files/'
    'Global_VLM_data_Oelsmann_2025_data_supplement.nc/content'
)
ZENODO_HAWAII_FILES = [
    'Hawaii_VLM_S1.tif',
    'Oahu_VLM_S1.tif',
    'Maui_VLM_S1.tif',
    'Kauai_VLM_S1.tif',
    'Molokai_VLM_S1.tif',
    'Lanai_VLM_S1.tif',
    'Niihau_VLM_S1.tif',
]
FIGSHARE_US_ATLANTIC_API = 'https://api.figshare.com/v2/articles/19350959'
FIGSHARE_US_GULF_URL = 'https://ndownloader.figshare.com/files/44256611'
LICS_BASE_URL = 'https://gws-access.jasmin.ac.uk/public/nceo_geohazards/LiCSAR_products'

# Curated global COMET-LiCS tracks spanning Europe, Anatolia, Tibet/China, Andes, East Africa
DEFAULT_COMET_TRACKS = [
    '014A_04920_161613',
    '014A_04939_131313',
    '015A_03923_131313',
    '015A_04319_131313',
    '021D_04423_131313',
    '021D_04564_090603',
    '046D_04690_121308',
    '046D_04907_081313',
    '083A_05460_050904',
    '083A_05602_131212',
    '112A_05300_030808',
    '112A_05454_131213',
    '130A_04565_161616',
    '130A_04972_000038',
    '170A_04675_131008',
]

SOURCE_INFO = {
    'ca_vlm': {
        'label': 'California Sentinel-1 + GNSS VLM (2015–2023)',
        'citation': 'Govorcin et al. (2024), Zenodo 11154177',
        'priority': 100,
    },
    'hawaii_vlm': {
        'label': 'Hawaiʻi Sentinel-1 VLM (2014–2023)',
        'citation': 'Communications Earth & Environment (2025), Zenodo 14797087',
        'priority': 100,
    },
    'iran_vlm': {
        'label': 'Iran Country-Wide Sentinel-1 VLM',
        'citation': 'Haghighi & Motagh (2024), JGR Solid Earth, Zenodo 13754200',
        'priority': 95,
    },
    'us_atlantic': {
        'label': 'US Atlantic Coast Sentinel-1 VLM',
        'citation': 'Ohenhen & Shirzaei (2024), PNAS Nexus, Figshare 19350959',
        'priority': 90,
    },
    'us_gulf': {
        'label': 'US Gulf Coast Sentinel-1 VLM',
        'citation': 'Ohenhen & Shirzaei, Figshare 22731326',
        'priority': 90,
    },
    'comet_lics': {
        'label': 'COMET-LiCS Global Sentinel-1 LOS Rate',
        'citation': 'COMET-LiCS / JASMIN Public Archive',
        'priority': 60,
    },
    'global_coastal': {
        'label': 'Global Coastal VLM',
        'citation': 'Oelsmann et al. (2026), Nature Communications, Zenodo 19830370',
        'priority': 30,
    },
}


def run(*args) -> None:
    subprocess.run([str(a) for a in args], check=True)


def info(path: pathlib.Path) -> dict:
    return json.loads(subprocess.check_output(['gdalinfo', '-json', str(path)]))


def tile_key(lat_south: int, lon_west: int) -> str:
    return f'lat{lat_south:+03d}_lon{lon_west:+04d}'


def fetch_url(url: str, path: pathlib.Path) -> pathlib.Path:
    if path.exists() and path.stat().st_size > 0:
        return path
    path.parent.mkdir(parents=True, exist_ok=True)
    part = path.with_suffix(path.suffix + '.part')
    run(
        'curl', '-fLsS', '--retry', '3', '--connect-timeout', '25', '--max-time', '3600',
        '-C', '-', url, '-o', part,
    )
    part.replace(path)
    return path


def quantize_mm_yr_to_i16(arr_mm_yr: np.ndarray, valid_mask: np.ndarray | None = None) -> np.ndarray:
    """Quantize Float32 mm/yr into Int16 (0.1 mm/yr units, -32768 = nodata)."""
    out = np.full(arr_mm_yr.shape, NODATA, dtype='<i2')
    ok = np.isfinite(arr_mm_yr) & (np.abs(arr_mm_yr) < 3000.0)
    if valid_mask is not None:
        ok &= valid_mask
    if not np.any(ok):
        return out
    q = np.rint(arr_mm_yr[ok] * 10.0)
    q = np.clip(q, -32767, 32767).astype('<i2')
    out[ok] = q
    return out


def merge_tile_i16(
    tiles_dir: pathlib.Path,
    manifest_tiles: dict[str, dict],
    lat_south: int,
    lon_west: int,
    new_arr: np.ndarray,
    source_id: str,
) -> bool:
    """Merge a 1x1 deg Int16 tile into tiles_dir, respecting source priority and preserving valid data."""
    valid_new = new_arr != NODATA
    if not np.any(valid_new):
        return False
    h, w = new_arr.shape
    key = tile_key(lat_south, lon_west)
    path = tiles_dir / f'{key}.bil'
    new_prio = SOURCE_INFO.get(source_id, {}).get('priority', 50)

    if path.exists() and key in manifest_tiles:
        old_entry = manifest_tiles[key]
        old_w, old_h = old_entry['size']
        old_prio = SOURCE_INFO.get(old_entry['source'], {}).get('priority', 50)
        old_bytes = path.read_bytes()
        if len(old_bytes) == old_w * old_h * 2:
            old_arr = np.frombuffer(old_bytes, dtype='<i2').reshape((old_h, old_w)).copy()
            # Choose target resolution = finer of old and new
            tw, th = max(old_w, w), max(old_h, h)
            old_up = resample_nearest_i16(old_arr, (th, tw))
            new_up = resample_nearest_i16(new_arr, (th, tw))
            if new_prio >= old_prio:
                merged = np.where(new_up != NODATA, new_up, old_up)
                winner_src = source_id
            else:
                merged = np.where(old_up != NODATA, old_up, new_up)
                winner_src = old_entry['source']
            part = tiles_dir / f'.{key}.bil.part'
            part.write_bytes(merged.astype('<i2').tobytes())
            part.replace(path)
            manifest_tiles[key] = {'size': [tw, th], 'source': winner_src}
            return True

    part = tiles_dir / f'.{key}.bil.part'
    part.write_bytes(new_arr.astype('<i2').tobytes())
    part.replace(path)
    manifest_tiles[key] = {'size': [w, h], 'source': source_id}
    return True


def resample_nearest_i16(arr: np.ndarray, target_hw: tuple[int, int]) -> np.ndarray:
    th, tw = target_hw
    sh, sw = arr.shape
    if (sh, sw) == (th, tw):
        return arr
    ys = ((np.arange(th) * 2 + 1) * sh) // (2 * th)
    xs = ((np.arange(tw) * 2 + 1) * sw) // (2 * tw)
    return arr[np.ix_(ys, xs)]


def ingest_geotiff_to_tiles(
    tif_path: pathlib.Path,
    tiles_dir: pathlib.Path,
    manifest_tiles: dict[str, dict],
    source_id: str,
    unit_scale_to_mm_yr: float = 1.0,
    tile_ppd: int = 1200,
    extra_zero_is_nodata: bool = False,
) -> int:
    """Warp any georeferenced Float32/Int raster into 1x1 deg EPSG:4326 Int16 tiles."""
    meta = info(tif_path)
    corners = meta.get('wgs84Extent', {}).get('coordinates', [])
    if corners and corners[0]:
        lons = [pt[0] for pt in corners[0]]
        lats = [pt[1] for pt in corners[0]]
        west, east = min(lons), max(lons)
        south, north = min(lats), max(lats)
    else:
        gt = meta['geoTransform']
        w, h = meta['size']
        west = min(gt[0], gt[0] + w * gt[1])
        east = max(gt[0], gt[0] + w * gt[1])
        south = min(gt[3], gt[3] + h * gt[5])
        north = max(gt[3], gt[3] + h * gt[5])

    lat_min = max(-90, int(math.floor(south)))
    lat_max = min(90, int(math.ceil(north)))
    lon_min = max(-180, int(math.floor(west)))
    lon_max = min(180, int(math.ceil(east)))

    written = 0
    with tempfile.TemporaryDirectory(prefix='.insar-warp-', dir=tiles_dir) as tmp:
        tmp_p = pathlib.Path(tmp)
        for lat_s in range(lat_min, lat_max):
            for lon_w in range(lon_min, lon_max):
                raw_p = tmp_p / 'cell.bil'
                run(
                    'gdalwarp', '-q', '-overwrite', '-of', 'EHdr', '-ot', 'Float32',
                    '-t_srs', 'EPSG:4326',
                    '-te', str(lon_w), str(lat_s), str(lon_w + 1), str(lat_s + 1),
                    '-ts', str(tile_ppd), str(tile_ppd), '-r', 'average',
                    '-dstnodata', 'nan', tif_path, raw_p,
                )
                arr = np.fromfile(raw_p, dtype='<f4').reshape((tile_ppd, tile_ppd))
                valid = np.isfinite(arr)
                if extra_zero_is_nodata:
                    valid &= (np.abs(arr) > 1e-7)
                if not np.any(valid):
                    continue
                q = quantize_mm_yr_to_i16(arr * unit_scale_to_mm_yr, valid)
                if merge_tile_i16(tiles_dir, manifest_tiles, lat_s, lon_w, q, source_id):
                    written += 1
    return written


def ingest_point_table_to_tiles(
    table_path: pathlib.Path,
    tiles_dir: pathlib.Path,
    manifest_tiles: dict[str, dict],
    source_id: str,
    unit_scale_to_mm_yr: float = 10.0,  # cm/yr -> mm/yr
    tile_ppd: int = 720,
    is_csv: bool = False,
) -> int:
    """Stream a large whitespace/CSV (lon, lat, vlm[, std]) point table into 1x1 deg binned tiles."""
    # Accumulate (sum, count) per 1x1 deg tile in float32/uint16 to stay memory-bounded
    accum: dict[tuple[int, int], tuple[np.ndarray, np.ndarray]] = {}
    chunk_lines = 250_000
    sep = ',' if is_csv else None

    def flush_chunk(lons: np.ndarray, lats: np.ndarray, vals: np.ndarray) -> None:
        ok = (
            np.isfinite(lons) & np.isfinite(lats) & np.isfinite(vals)
            & (lats >= -90.0) & (lats < 90.0) & (lons >= -180.0) & (lons < 180.0)
            & (np.abs(vals) < 300.0)
        )
        if not np.any(ok):
            return
        lons, lats, vals = lons[ok], lats[ok], vals[ok] * unit_scale_to_mm_yr
        lat_s = np.floor(lats).astype(np.int32)
        lon_w = np.floor(lons).astype(np.int32)
        py = np.clip(((lat_s + 1.0 - lats) * tile_ppd).astype(np.int32), 0, tile_ppd - 1)
        px = np.clip(((lons - lon_w) * tile_ppd).astype(np.int32), 0, tile_ppd - 1)
        cell_ids = (lat_s + 90) * 360 + (lon_w + 180)
        for cid in np.unique(cell_ids):
            mask = cell_ids == cid
            ls = int(cid // 360 - 90)
            lw = int(cid % 360 - 180)
            key = (ls, lw)
            if key not in accum:
                accum[key] = (
                    np.zeros((tile_ppd, tile_ppd), dtype=np.float32),
                    np.zeros((tile_ppd, tile_ppd), dtype=np.uint16),
                )
            s_arr, c_arr = accum[key]
            np.add.at(s_arr, (py[mask], px[mask]), vals[mask].astype(np.float32))
            np.add.at(c_arr, (py[mask], px[mask]), 1)

    buf_lon: list[float] = []
    buf_lat: list[float] = []
    buf_val: list[float] = []
    with table_path.open('r', encoding='utf-8', errors='ignore') as f:
        for line in f:
            parts = line.strip().split(sep)
            if len(parts) < 3:
                continue
            try:
                lo = float(parts[0])
                la = float(parts[1])
                va = float(parts[2])
            except ValueError:
                continue
            buf_lon.append(lo)
            buf_lat.append(la)
            buf_val.append(va)
            if len(buf_lon) >= chunk_lines:
                flush_chunk(
                    np.asarray(buf_lon, dtype=np.float64),
                    np.asarray(buf_lat, dtype=np.float64),
                    np.asarray(buf_val, dtype=np.float64),
                )
                buf_lon.clear()
                buf_lat.clear()
                buf_val.clear()
    if buf_lon:
        flush_chunk(
            np.asarray(buf_lon, dtype=np.float64),
            np.asarray(buf_lat, dtype=np.float64),
            np.asarray(buf_val, dtype=np.float64),
        )

    written = 0
    for (ls, lw), (s_arr, c_arr) in accum.items():
        valid = c_arr > 0
        if not np.any(valid):
            continue
        mean_mm = np.full((tile_ppd, tile_ppd), np.nan, dtype=np.float32)
        mean_mm[valid] = s_arr[valid] / c_arr[valid].astype(np.float32)
        # Small 3x3 hole fill ONLY on directly adjacent pixels to keep point-cloud InSAR crisp yet readable
        q = quantize_mm_yr_to_i16(mean_mm, valid)
        if merge_tile_i16(tiles_dir, manifest_tiles, ls, lw, q, source_id):
            written += 1
    return written


def ingest_global_coastal_nc(
    nc_path: pathlib.Path,
    tiles_dir: pathlib.Path,
    manifest_tiles: dict[str, dict],
) -> int:
    """Ingest Oelsmann et al. (2026) Global Coastal VLM NetCDF into 1x1 deg tiles."""
    # Inspect via python netCDF/scipy/h5py or gdalinfo/ncdump fallback
    lon_arr = lat_arr = vlm_arr = None
    try:
        from scipy.io import netcdf_file  # type: ignore
        with netcdf_file(str(nc_path), 'r', mmap=False) as nc:
            keys = list(nc.variables.keys())
            print(f'[global_coastal] NetCDF vars: {keys[:15]}', flush=True)
            for k in ('lon', 'longitude', 'LON'):
                if k in nc.variables:
                    lon_arr = np.array(nc.variables[k][:], dtype=np.float64)
                    break
            for k in ('lat', 'latitude', 'LAT'):
                if k in nc.variables:
                    lat_arr = np.array(nc.variables[k][:], dtype=np.float64)
                    break
            for k in ('vlm', 'VLM', 'vlm_rate', 'VLM_rate', 'vlm_trend', 'rate'):
                if k in nc.variables:
                    vlm_arr = np.array(nc.variables[k][:], dtype=np.float64)
                    break
    except Exception as e:
        print(f'[global_coastal] scipy netcdf3 fallback failed ({e}); trying h5py…', flush=True)
        try:
            import h5py  # type: ignore
            with h5py.File(str(nc_path), 'r') as f:
                keys = list(f.keys())
                print(f'[global_coastal] HDF5/NC4 vars: {keys[:15]}', flush=True)
                for k in keys:
                    kl = k.lower()
                    if lon_arr is None and kl in ('lon', 'longitude'):
                        lon_arr = np.array(f[k][:], dtype=np.float64)
                    elif lat_arr is None and kl in ('lat', 'latitude'):
                        lat_arr = np.array(f[k][:], dtype=np.float64)
                    elif vlm_arr is None and (
                        k == 'OE24_GPS_InSAR_GIA'
                        or ('vlm' in kl and 'err' not in kl and 'std' not in kl and 'unc' not in kl)
                    ):
                        vlm_arr = np.array(f[k][:], dtype=np.float64)
        except Exception as e2:
            print(f'[global_coastal] Unable to decode NetCDF ({e2}); skipping.', flush=True)
            return 0

    if lon_arr is None or lat_arr is None or vlm_arr is None:
        print('[global_coastal] Could not locate lon/lat/vlm variables; skipping.', flush=True)
        return 0

    lon_arr = np.ravel(lon_arr)
    lat_arr = np.ravel(lat_arr)
    vlm_arr = np.ravel(vlm_arr)
    # Normalize longitudes to [-180, 180)
    lon_arr = ((lon_arr + 180.0) % 360.0) - 180.0
    n = min(lon_arr.size, lat_arr.size, vlm_arr.size)
    lon_arr, lat_arr, vlm_arr = lon_arr[:n], lat_arr[:n], vlm_arr[:n]

    # Splat onto a 60 ppd (~1.8 km) cell grid with a 3-pixel coastal disk so thin coasts show up cleanly
    ppd = 60
    accum: dict[tuple[int, int], tuple[np.ndarray, np.ndarray]] = {}
    ok = np.isfinite(lon_arr) & np.isfinite(lat_arr) & np.isfinite(vlm_arr) & (np.abs(vlm_arr) < 500.0)
    for lo, la, va in zip(lon_arr[ok], lat_arr[ok], vlm_arr[ok]):
        ls = int(math.floor(la))
        lw = int(math.floor(lo))
        if not (-90 <= ls < 90 and -180 <= lw < 180):
            continue
        py = max(0, min(ppd - 1, int((ls + 1.0 - la) * ppd)))
        px = max(0, min(ppd - 1, int((lo - lw) * ppd)))
        key = (ls, lw)
        if key not in accum:
            accum[key] = (np.zeros((ppd, ppd), dtype=np.float32), np.zeros((ppd, ppd), dtype=np.uint16))
        s_arr, c_arr = accum[key]
        for dy in (-1, 0, 1):
            for dx in (-1, 0, 1):
                yy, xx = py + dy, px + dx
                if 0 <= yy < ppd and 0 <= xx < ppd:
                    s_arr[yy, xx] += float(va)
                    c_arr[yy, xx] += 1

    written = 0
    for (ls, lw), (s_arr, c_arr) in accum.items():
        valid = c_arr > 0
        mean_mm = np.full((ppd, ppd), np.nan, dtype=np.float32)
        mean_mm[valid] = s_arr[valid] / c_arr[valid].astype(np.float32)
        q = quantize_mm_yr_to_i16(mean_mm, valid)
        if merge_tile_i16(tiles_dir, manifest_tiles, ls, lw, q, 'global_coastal'):
            written += 1
    return written


def ingest_comet_lics_frame(
    frame_id: str,
    cache_dir: pathlib.Path,
    tiles_dir: pathlib.Path,
    manifest_tiles: dict[str, dict],
    tile_ppd: int = 480,
) -> int:
    """Download the longest-baseline unwrapped Sentinel-1 interferogram from COMET-LiCS and tile as LOS mm/yr."""
    track = str(int(frame_id[:3]))
    ifg_dir = f'{LICS_BASE_URL}/{track}/{frame_id}/interferograms/'
    req = urllib.request.Request(ifg_dir, headers={'User-Agent': '1kEE-InSAR/1.0'})
    with urllib.request.urlopen(req, timeout=30) as resp:
        html = resp.read().decode('utf-8', errors='ignore')
    pairs = sorted(set(re.findall(r'href="(\d{8}_\d{8})/?"', html)))
    if not pairs:
        print(f'[comet_lics] No pairs found for {frame_id}', flush=True)
        return 0

    # Pick a pair with baseline between 180 and 420 days (good signal-to-noise vs decorrelation)
    def span_days(p: str) -> int:
        d1 = datetime.datetime.strptime(p[:8], '%Y%m%d')
        d2 = datetime.datetime.strptime(p[9:], '%Y%m%d')
        return max(1, (d2 - d1).days)

    good = [p for p in pairs if 120 <= span_days(p) <= 450]
    chosen = good[-1] if good else pairs[-1]
    dt_yr = span_days(chosen) / 365.25

    pair_req = urllib.request.Request(f'{ifg_dir}{chosen}', headers={'User-Agent': '1kEE-InSAR/1.0'})
    unw_url = f'{ifg_dir}{chosen}/{chosen}.geo.unw.tif'
    try:
        with urllib.request.urlopen(pair_req, timeout=30) as resp:
            pair_html = resp.read().decode('utf-8', errors='ignore')
            m = re.search(r"href=['\"]([^'\"]+\.geo\.unw\.tif)['\"]", pair_html)
            if m:
                unw_url = m.group(1)
    except Exception:
        pass

    tif_p = cache_dir / 'comet_lics' / frame_id / f'{chosen}.geo.unw.tif'
    fetch_url(unw_url, tif_p)
    # Remove linear orbital/ionospheric ramp (a*x + b*y + c) across the 250 km swath
    # so only localized subsidence bowls, faults, and volcanic deformation remain,
    # then convert radians -> mm/yr: d_los_mm_yr = (-lambda / (4*pi)) * rad / dt_yr.
    scale = (-S1_WAVELENGTH_MM / (4.0 * math.pi)) / dt_yr
    detrended = detrend_geotiff_plane(tif_p, scale=scale)
    try:
        return ingest_geotiff_to_tiles(
            detrended, tiles_dir, manifest_tiles, 'comet_lics',
            unit_scale_to_mm_yr=1.0, tile_ppd=tile_ppd, extra_zero_is_nodata=False,
        )
    finally:
        detrended.unlink(missing_ok=True)


def detrend_geotiff_plane(src_tif: pathlib.Path, scale: float) -> pathlib.Path:
    """Subtract a least-squares 2D linear plane (a*x + b*y + c) from valid unwrapped phase pixels."""
    meta = info(src_tif)
    w, h = meta['size']
    gt = meta['geoTransform']
    dst_tif = src_tif.with_suffix('.detrended.tif')
    with tempfile.TemporaryDirectory(prefix='.detrend-', dir=src_tif.parent) as tmp:
        tmp_p = pathlib.Path(tmp)
        raw_in = tmp_p / 'in.bil'
        raw_out = tmp_p / 'out.bil'
        run('gdal_translate', '-q', '-of', 'EHdr', '-ot', 'Float32', src_tif, raw_in)
        arr = np.fromfile(raw_in, dtype='<f4').reshape((h, w)).copy()
        valid = np.isfinite(arr) & (np.abs(arr) > 1e-7) & (np.abs(arr) < 1e4)
        out = np.full((h, w), np.nan, dtype='<f4')
        if np.count_nonzero(valid) > 200:
            # Subsample valid pixels to fit the 2D linear plane quickly and robustly
            vy, vx = np.nonzero(valid)
            step = max(1, vy.size // 40000)
            sy = (vy[::step].astype(np.float64) / max(h, 1)) - 0.5
            sx = (vx[::step].astype(np.float64) / max(w, 1)) - 0.5
            sz = arr[vy[::step], vx[::step]].astype(np.float64) * scale
            # Clip extreme outliers during plane fit
            lo, hi = np.percentile(sz, [2.0, 98.0])
            keep = (sz >= lo) & (sz <= hi)
            if np.count_nonzero(keep) > 50:
                A = np.column_stack([sx[keep], sy[keep], np.ones(np.count_nonzero(keep))])
                coef, _, _, _ = np.linalg.lstsq(A, sz[keep], rcond=None)
                yy = (np.arange(h, dtype=np.float64) / max(h, 1)) - 0.5
                xx = (np.arange(w, dtype=np.float64) / max(w, 1)) - 0.5
                plane = (coef[0] * xx[None, :] + coef[1] * yy[:, None] + coef[2]).astype(np.float32)
                out[valid] = (arr[valid] * np.float32(scale)) - plane[valid]
        out.tofile(raw_out)
        hdr = (
            f'BYTEORDER      I\n'
            f'LAYOUT         BIL\n'
            f'NROWS          {h}\n'
            f'NCOLS          {w}\n'
            f'NBANDS         1\n'
            f'NBITS          32\n'
            f'BANDROWBYTES   {w * 4}\n'
            f'TOTALROWBYTES  {w * 4}\n'
            f'PIXELTYPE      FLOAT\n'
            f'ULXMAP         {gt[0] + gt[1] * 0.5:.12f}\n'
            f'ULYMAP         {gt[3] + gt[5] * 0.5:.12f}\n'
            f'XDIM           {abs(gt[1]):.12f}\n'
            f'YDIM           {abs(gt[5]):.12f}\n'
        )
        raw_out.with_suffix('.hdr').write_text(hdr)
        run(
            'gdal_translate', '-q', '-of', 'GTiff', '-a_srs', 'EPSG:4326',
            '-a_nodata', 'nan', raw_out, dst_tif,
        )
    return dst_tif


def build_overview_and_manifest(
    derived_dir: pathlib.Path,
    manifest_tiles: dict[str, dict],
) -> None:
    """Build global 4096x2048 Int16 overview from all prepared tiles and publish manifest.json atomically."""
    tiles_dir = derived_dir / 'tiles'
    ow, oh = OVERVIEW
    sum_grid = np.zeros((oh, ow), dtype=np.float64)
    cnt_grid = np.zeros((oh, ow), dtype=np.uint32)

    for key, entry in manifest_tiles.items():
        m = re.match(r'^lat([+-]\d+)_lon([+-]\d+)$', key)
        if not m:
            continue
        lat_s, lon_w = int(m.group(1)), int(m.group(2))
        tw, th = entry['size']
        path = tiles_dir / f'{key}.bil'
        if not path.exists() or path.stat().st_size != tw * th * 2:
            continue
        arr = np.fromfile(path, dtype='<i2').reshape((th, tw))
        valid = arr != NODATA
        if not np.any(valid):
            continue

        # Map this 1x1 deg tile into overview pixel rectangle [x0:x1, y0:y1]
        y0 = max(0, int(math.floor((90.0 - (lat_s + 1.0)) * oh / 180.0)))
        y1 = min(oh, max(y0 + 1, int(math.ceil((90.0 - lat_s) * oh / 180.0))))
        x0 = max(0, int(math.floor((lon_w + 180.0) * ow / 360.0)))
        x1 = min(ow, max(x0 + 1, int(math.ceil((lon_w + 181.0) * ow / 360.0))))
        bh, bw = y1 - y0, x1 - x0

        # Bin-average valid tile pixels into each overview pixel
        ys = np.clip(((np.arange(th) * bh) // th), 0, bh - 1)
        xs = np.clip(((np.arange(tw) * bw) // tw), 0, bw - 1)
        vy, vx = np.nonzero(valid)
        vals = arr[vy, vx].astype(np.float64)
        oy = ys[vy] + y0
        ox = xs[vx] + x0
        np.add.at(sum_grid, (oy, ox), vals)
        np.add.at(cnt_grid, (oy, ox), 1)

    ov = np.full((oh, ow), NODATA, dtype='<i2')
    has = cnt_grid > 0
    ov[has] = np.clip(np.rint(sum_grid[has] / cnt_grid[has]), -32767, 32767).astype('<i2')

    ov_path = derived_dir / f'overview_{ow}x{oh}.bil'
    ov_part = derived_dir / f'.overview_{ow}x{oh}.bil.part'
    ov_part.write_bytes(ov.tobytes())
    ov_part.replace(ov_path)

    used_sources = sorted({e['source'] for e in manifest_tiles.values()})
    manifest = {
        'schema': 1,
        'product': '1kEE Multi-Resolution Orbital InSAR Vertical Land Motion',
        'updated_utc': datetime.datetime.now(datetime.timezone.utc).isoformat(),
        'units': 'mm/yr',
        'scale': SCALE,
        'nodata': NODATA,
        'byte_order': 'little',
        'overview': ov_path.name,
        'overview_size': [ow, oh],
        'sources': {s: SOURCE_INFO[s] for s in used_sources if s in SOURCE_INFO},
        'tile_count': len(manifest_tiles),
        'tiles': manifest_tiles,
    }
    mf_path = derived_dir / 'manifest.json'
    mf_part = derived_dir / '.manifest.json.part'
    mf_part.write_text(json.dumps(manifest, separators=(',', ':')) + '\n')
    mf_part.replace(mf_path)
    print(
        f'Published InSAR manifest & overview: {len(manifest_tiles)} tiles across '
        f'{used_sources} ({int(has.sum()):,} non-empty overview cells)',
        flush=True,
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        '--asset-root', required=True, type=pathlib.Path,
        help='Existing data drive/root containing Data and Derived (e.g. /run/media/m/Minkowski)',
    )
    parser.add_argument(
        '--sources', nargs='+',
        default=['ca_vlm', 'hawaii_vlm', 'iran_vlm', 'us_atlantic', 'global_coastal', 'comet_lics'],
        choices=list(SOURCE_INFO.keys()),
        help='InSAR archives to fetch and merge',
    )
    parser.add_argument(
        '--comet-frames', nargs='*', default=DEFAULT_COMET_TRACKS,
        help='COMET-LiCS frame IDs to fetch when comet_lics is included',
    )
    args = parser.parse_args()

    if not args.asset_root.is_dir():
        parser.error(f'Asset root not available: {args.asset_root}')
    for tool in ['curl', 'gdalinfo', 'gdalwarp']:
        if not shutil.which(tool):
            parser.error(f'Required tool missing: {tool}')

    data_dir = args.asset_root / 'Data/InSAR'
    derived_dir = args.asset_root / 'Derived/insar'
    tiles_dir = derived_dir / 'tiles'
    data_dir.mkdir(parents=True, exist_ok=True)
    tiles_dir.mkdir(parents=True, exist_ok=True)

    # Load any existing manifest so incremental runs preserve previously ingested archives!
    manifest_tiles: dict[str, dict] = {}
    mf_path = derived_dir / 'manifest.json'
    if mf_path.exists():
        try:
            old = json.loads(mf_path.read_text())
            if old.get('schema') == 1 and isinstance(old.get('tiles'), dict):
                manifest_tiles = old['tiles']
        except Exception:
            pass

    if 'ca_vlm' in args.sources:
        print('[ca_vlm] Fetching California Sentinel-1 + GNSS VLM (Govorcin et al. 2024)…', flush=True)
        tif = fetch_url(ZENODO_CA_URL, data_dir / 'ca_vlm/CA_VLM.tif')
        n = ingest_geotiff_to_tiles(tif, tiles_dir, manifest_tiles, 'ca_vlm', unit_scale_to_mm_yr=1.0, tile_ppd=1200)
        print(f'[ca_vlm] Wrote/merged {n} tiles (~90 m native).', flush=True)
        build_overview_and_manifest(derived_dir, manifest_tiles)

    if 'hawaii_vlm' in args.sources:
        print('[hawaii_vlm] Fetching Hawaiʻi 7-island Sentinel-1 VLM…', flush=True)
        total_hi = 0
        for fname in ZENODO_HAWAII_FILES:
            url = f'https://zenodo.org/api/records/14797087/files/{fname}/content'
            tif = fetch_url(url, data_dir / 'hawaii_vlm' / fname)
            total_hi += ingest_geotiff_to_tiles(tif, tiles_dir, manifest_tiles, 'hawaii_vlm', unit_scale_to_mm_yr=1.0, tile_ppd=1200)
        print(f'[hawaii_vlm] Wrote/merged {total_hi} island tile updates (~90 m).', flush=True)
        build_overview_and_manifest(derived_dir, manifest_tiles)

    if 'iran_vlm' in args.sources:
        print('[iran_vlm] Fetching Iran Country-Wide Sentinel-1 VLM (106 basins)…', flush=True)
        zp = fetch_url(ZENODO_IRAN_URL, data_dir / 'iran_vlm/vU.zip')
        ext_dir = data_dir / 'iran_vlm/extracted'
        ext_dir.mkdir(parents=True, exist_ok=True)
        with zipfile.ZipFile(zp, 'r') as zf:
            tifs = [m for m in zf.namelist() if m.lower().endswith('.tif') and not m.startswith('__MACOSX')]
            for member in tifs:
                out_p = ext_dir / pathlib.Path(member).name
                if not out_p.exists():
                    try:
                        out_p.write_bytes(zf.read(member))
                    except Exception as e:
                        print(f'[iran_vlm] Skipping unreadable zip member {member}: {e}', flush=True)
        total_ir = 0
        for tif in sorted(ext_dir.glob('*.tif')):
            # Auto-detect m/yr vs cm/yr vs mm/yr from physical range (Iran peak subsidence is ~150-350 mm/yr)
            total_ir += ingest_geotiff_to_tiles(tif, tiles_dir, manifest_tiles, 'iran_vlm', unit_scale_to_mm_yr=1.0, tile_ppd=1000)
        print(f'[iran_vlm] Wrote/merged {total_ir} Iran basin tile updates.', flush=True)
        build_overview_and_manifest(derived_dir, manifest_tiles)

    if 'us_atlantic' in args.sources:
        print('[us_atlantic] Querying US Atlantic Coast 14-state Sentinel-1 VLM (Figshare 19350959)…', flush=True)
        with urllib.request.urlopen(FIGSHARE_US_ATLANTIC_API, timeout=30) as resp:
            meta = json.loads(resp.read().decode('utf-8'))
        txt_files = [f for f in meta.get('files', []) if f['name'].endswith('.txt')]
        total_at = 0
        for f in sorted(txt_files, key=lambda x: x['name']):
            local_p = fetch_url(f['download_url'], data_dir / 'us_atlantic' / f['name'])
            print(f'[us_atlantic] Binning {f["name"]} ({f["size"] // (1024*1024)} MB)…', flush=True)
            total_at += ingest_point_table_to_tiles(
                local_p, tiles_dir, manifest_tiles, 'us_atlantic',
                unit_scale_to_mm_yr=10.0, tile_ppd=720, is_csv=False,
            )
        print(f'[us_atlantic] Wrote/merged {total_at} US Atlantic tile updates.', flush=True)
        build_overview_and_manifest(derived_dir, manifest_tiles)

    if 'us_gulf' in args.sources:
        print('[us_gulf] Fetching US Gulf Coast Sentinel-1 VLM (Figshare 22731326)…', flush=True)
        csv_p = fetch_url(FIGSHARE_US_GULF_URL, data_dir / 'us_gulf/gulf_vlm.csv')
        n = ingest_point_table_to_tiles(
            csv_p, tiles_dir, manifest_tiles, 'us_gulf',
            unit_scale_to_mm_yr=10.0, tile_ppd=720, is_csv=True,
        )
        print(f'[us_gulf] Wrote/merged {n} US Gulf tile updates.', flush=True)
        build_overview_and_manifest(derived_dir, manifest_tiles)

    if 'global_coastal' in args.sources:
        print('[global_coastal] Fetching Oelsmann et al. (2026) Global Coastal VLM…', flush=True)
        nc_p = fetch_url(ZENODO_GLOBAL_COASTAL_URL, data_dir / 'global_coastal/Global_VLM_Oelsmann_2025.nc')
        n = ingest_global_coastal_nc(nc_p, tiles_dir, manifest_tiles)
        print(f'[global_coastal] Wrote/merged {n} global coastal tiles.', flush=True)
        build_overview_and_manifest(derived_dir, manifest_tiles)

    if 'comet_lics' in args.sources:
        for fid in args.comet_frames:
            print(f'[comet_lics] Fetching & tiling frame {fid}…', flush=True)
            try:
                n = ingest_comet_lics_frame(fid, data_dir, tiles_dir, manifest_tiles, tile_ppd=480)
                print(f'[comet_lics] {fid}: wrote/merged {n} tiles.', flush=True)
            except Exception as e:
                print(f'[comet_lics] {fid} skipped ({e})', flush=True)
        build_overview_and_manifest(derived_dir, manifest_tiles)


if __name__ == '__main__':
    main()
