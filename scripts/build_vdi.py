#!/usr/bin/env python3
"""Build the multi-resolution Fused Void & Deflection Index (VDI) pyramid for 1kEE.

Fuses up to 5 independent physical modalities per pixel into a sparse variable-resolution
1x1 deg tile pyramid + 4096x2048 global overview under <asset-root>/Derived/vdi/:

  1. Dual-band multi-quake seismic wave-speed residual (-z_speed)
  2. Multi-quake vertical site amplification / resonance (+z_amp)
  3. Dense 5-minute GNSS M2 lunar body-tide residual (z_tide, polarity-aligned)
  4. NOAA 4 km Isostatic + high-pass local gravity (-z_grav)
  5. Orbital Sentinel-1 InSAR vertical land motion (-z_insar) + local high-pass bowl cue
     (plus azimuthal arrival scatter boost where available)

Pixel encoding (4 bytes/pixel, little-endian, north-up .bil):
  - int16  vdi_centi : VDI * 100 (0.01 sigma precision; -32768 = nodata)
  - uint8  conc_pct  : multi-modal concordance in [0..100]
  - uint8  n_mod     : number of active physical modalities fused at this pixel [0..5]

Convention (matching HOTBOD fusion_metric.py):
  +VDI = Void / Cave / Soft / Subsiding / Missing-mass signature
  -VDI = Rigid / Dense / Uplifting / High-velocity intrusion signature
"""
from __future__ import annotations

import argparse
import datetime
import json
import math
import pathlib
import re
from dataclasses import dataclass

import numpy as np

OVERVIEW = (4096, 2048)
NODATA_I16 = -32768
INSAR_NODATA = -32768
PIXEL_DTYPE = np.dtype([('vdi', '<i2'), ('conc', 'u1'), ('nmod', 'u1')])

# Physical scaling for Orbital InSAR VLM (mm/yr -> dimensionless sigma-equivalent)
# 12 mm/yr = 1.0 sigma so moderate urban/basin subsidence (15-40 mm/yr) maps cleanly to 1.2-3.3 sigma.
INSAR_SIGMA_MM_YR = 12.0
INSAR_HP_SIGMA_MM_YR = 8.0


@dataclass
class RegionalField:
    key: str
    lat_1d: np.ndarray  # ascending
    lon_1d: np.ndarray  # ascending
    cov_mask: np.ndarray
    z_speed: np.ndarray
    z_amp: np.ndarray
    z_tide: np.ndarray
    z_scatter: np.ndarray
    z_grav: np.ndarray | None
    has_gravity: bool
    priority: int


def tile_key(lat_south: int, lon_west: int) -> str:
    return f'lat{lat_south:+03d}_lon{lon_west:+04d}'


def load_hotbod_regions(hotbod_root: pathlib.Path) -> list[RegionalField]:
    """Load solved HOTBOD regional .npz grids ordered from highest to lowest spatial priority."""
    order = [
        ('california', 100),
        ('conus', 80),
        ('germany', 80),
        ('china', 70),
    ]
    out: list[RegionalField] = []
    for key, prio in order:
        p = hotbod_root / 'data/regions_v3' / key / f'solved_{key}.npz'
        if not p.exists():
            continue
        z = np.load(p, allow_pickle=True)
        has_g = bool(z['has_gravity'])
        z_grav = np.array(z['z_grav'], dtype=np.float32) if has_g and 'z_grav' in z else None
        out.append(
            RegionalField(
                key=key,
                lat_1d=np.array(z['glat_1d'], dtype=np.float64),
                lon_1d=np.array(z['glon_1d'], dtype=np.float64),
                cov_mask=np.array(z['cov_mask'], dtype=bool),
                z_speed=np.array(z['z_speed'], dtype=np.float32),
                z_amp=np.array(z['z_amp'], dtype=np.float32),
                z_tide=np.array(z['z_tide'], dtype=np.float32),
                z_scatter=np.array(z['z_scatter'], dtype=np.float32),
                z_grav=z_grav,
                has_gravity=has_g,
                priority=prio,
            )
        )
        print(
            f'[vdi] Loaded HOTBOD region {key}: {len(z["glat_1d"])}x{len(z["glon_1d"])} '
            f'lat=[{z["glat_1d"].min():.1f},{z["glat_1d"].max():.1f}] '
            f'lon=[{z["glon_1d"].min():.1f},{z["glon_1d"].max():.1f}] grav={has_g}',
            flush=True,
        )
    return out


def sample_regional_bilinear(
    reg: RegionalField,
    lats: np.ndarray,  # shape (H,)
    lons: np.ndarray,  # shape (W,)
) -> dict[str, np.ndarray] | None:
    """Bilinearly sample a RegionalField onto a tile grid (H, W). Returns None if disjoint."""
    if (
        lats.max() < reg.lat_1d[0]
        or lats.min() > reg.lat_1d[-1]
        or lons.max() < reg.lon_1d[0]
        or lons.min() > reg.lon_1d[-1]
    ):
        return None

    h, w = lats.size, lons.size
    lat0, lat1 = float(reg.lat_1d[0]), float(reg.lat_1d[-1])
    lon0, lon1 = float(reg.lon_1d[0]), float(reg.lon_1d[-1])
    ny, nx = reg.lat_1d.size, reg.lon_1d.size

    fy = (lats - lat0) / max(lat1 - lat0, 1e-9) * (ny - 1)
    fx = (lons - lon0) / max(lon1 - lon0, 1e-9) * (nx - 1)
    in_y = (fy >= 0.0) & (fy <= ny - 1)
    in_x = (fx >= 0.0) & (fx <= nx - 1)
    if not (np.any(in_y) and np.any(in_x)):
        return None

    y0 = np.clip(np.floor(fy).astype(np.int32), 0, ny - 2)
    x0 = np.clip(np.floor(fx).astype(np.int32), 0, nx - 2)
    wy = np.clip(fy - y0, 0.0, 1.0).astype(np.float32)[:, None]
    wx = np.clip(fx - x0, 0.0, 1.0).astype(np.float32)[None, :]

    def bilerp(arr: np.ndarray) -> np.ndarray:
        a = np.where(np.isfinite(arr), arr, 0.0).astype(np.float32)
        v00 = a[np.ix_(y0, x0)]
        v01 = a[np.ix_(y0, x0 + 1)]
        v10 = a[np.ix_(y0 + 1, x0)]
        v11 = a[np.ix_(y0 + 1, x0 + 1)]
        return (1 - wy) * ((1 - wx) * v00 + wx * v01) + wy * ((1 - wx) * v10 + wx * v11)

    cov_f = bilerp(reg.cov_mask.astype(np.float32))
    valid = (cov_f >= 0.5) & in_y[:, None] & in_x[None, :]
    if not np.any(valid):
        return None

    res = {
        'valid': valid,
        'z_speed': bilerp(reg.z_speed),
        'z_amp': bilerp(reg.z_amp),
        'z_tide': bilerp(reg.z_tide),
        'z_scatter': bilerp(reg.z_scatter),
        'z_grav': bilerp(reg.z_grav) if reg.z_grav is not None else None,
    }
    return res


def box_smooth_nan(arr: np.ndarray, radius: int) -> np.ndarray:
    """Fast NaN-aware separable box smoothing using cumulative sums."""
    if radius <= 0:
        return arr.copy()
    valid = np.isfinite(arr)
    vals = np.where(valid, arr, 0.0).astype(np.float64)
    cnts = valid.astype(np.float64)

    def smooth_1d(a: np.ndarray, axis: int) -> np.ndarray:
        k = 2 * radius + 1
        pad_width = [(0, 0), (0, 0)]
        pad_width[axis] = (radius, radius)
        ap = np.pad(a, pad_width, mode='edge')
        cs = np.cumsum(ap, axis=axis)
        if axis == 0:
            z = np.zeros((1, ap.shape[1]), dtype=np.float64)
            cs = np.concatenate([z, cs], axis=0)
            return cs[k:] - cs[:-k]
        z = np.zeros((ap.shape[0], 1), dtype=np.float64)
        cs = np.concatenate([z, cs], axis=1)
        return cs[:, k:] - cs[:, :-k]

    s = smooth_1d(smooth_1d(vals, 0), 1)
    c = smooth_1d(smooth_1d(cnts, 0), 1)
    out = np.full(arr.shape, np.nan, dtype=np.float32)
    ok = c > 0.5
    out[ok] = (s[ok] / c[ok]).astype(np.float32)
    return out


def compute_fused_vdi_tile(
    z_speed: np.ndarray | None,
    z_amp: np.ndarray | None,
    z_tide: np.ndarray | None,
    z_scatter: np.ndarray | None,
    z_grav: np.ndarray | None,
    reg_valid: np.ndarray | None,
    insar_mm_yr: np.ndarray | None,
) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    """Compute signed VDI, concordance [0..100], and modality count [0..5] per pixel."""
    shape = insar_mm_yr.shape if insar_mm_yr is not None else reg_valid.shape  # type: ignore[union-attr]
    h, w = shape

    w_sum = np.zeros((h, w), dtype=np.float32)
    e_num = np.zeros((h, w), dtype=np.float32)
    n_mod = np.zeros((h, w), dtype=np.uint8)
    channels: list[tuple[np.ndarray, np.ndarray, float]] = []

    has_reg = reg_valid is not None and np.any(reg_valid)
    if has_reg:
        rv = reg_valid
        e_vel = np.where(rv, -np.clip(z_speed, -4.5, 4.5), 0.0).astype(np.float32)
        e_def = np.where(rv, np.clip(z_amp, -4.5, 4.5), 0.0).astype(np.float32)
        pol = np.sign(e_vel + e_def)
        pol = np.where(pol == 0.0, 1.0, pol)
        e_tid = np.where(rv, np.maximum(np.clip(z_tide, -4.5, 4.5), 0.0) * pol, 0.0).astype(np.float32)

        channels.append((e_vel, rv, 0.28))
        channels.append((e_def, rv, 0.22))
        channels.append((e_tid, rv, 0.12))
        if z_grav is not None:
            e_grv = np.where(rv, -np.clip(z_grav, -4.5, 4.5), 0.0).astype(np.float32)
            channels.append((e_grv, rv, 0.22))

    if insar_mm_yr is not None:
        iv = np.isfinite(insar_mm_yr)
        if np.any(iv):
            # Signed orbital InSAR vertical deflection: negative mm/yr (subsidence) -> positive void/deflection evidence
            e_ins = np.where(iv, np.clip(-insar_mm_yr / INSAR_SIGMA_MM_YR, -4.5, 4.5), 0.0).astype(np.float32)
            channels.append((e_ins, iv, 0.28))
            # Local high-pass subsidence bowl cue (isolates sharp localized bowls vs broad regional drift)
            rad = max(3, min(25, w // 24))
            smooth = box_smooth_nan(insar_mm_yr, rad)
            hp = insar_mm_yr - smooth
            hp_valid = iv & np.isfinite(hp)
            e_hp = np.where(hp_valid, np.clip(-hp / INSAR_HP_SIGMA_MM_YR, -4.5, 4.5), 0.0).astype(np.float32)
            # Only add local bowl cue where no regional seismic/gravity exists OR as gentle corroboration
            w_hp = 0.16
            channels.append((e_hp, hp_valid & (~reg_valid if has_reg else True), w_hp))

    for e, mask, weight in channels:
        m_f = mask.astype(np.float32)
        e_num += e * (weight * m_f)
        w_sum += weight * m_f

    # Count distinct physical modalities (seismic speed + amp = 1 seismic or 2? Count distinct observables up to 5:
    # 1: seismic speed, 2: seismic amp, 3: GPS M2 tide, 4: Gravity, 5: Orbital InSAR)
    if has_reg:
        rv_u8 = reg_valid.astype(np.uint8)
        n_mod += rv_u8 * (4 if z_grav is not None else 3)
    if insar_mm_yr is not None:
        n_mod += np.isfinite(insar_mm_yr).astype(np.uint8)

    valid_any = w_sum > 1e-5
    e_bar = np.zeros((h, w), dtype=np.float32)
    e_bar[valid_any] = e_num[valid_any] / w_sum[valid_any]
    main_sign = np.sign(e_bar)
    main_sign = np.where(main_sign == 0.0, 1.0, main_sign)

    agree_w = np.zeros((h, w), dtype=np.float32)
    for e, mask, weight in channels:
        m_f = mask.astype(np.float32)
        ag = np.clip(0.5 + 0.5 * np.tanh(e * main_sign * 1.4), 0.0, 1.0)
        agree_w += ag * (weight * m_f)

    conc = np.zeros((h, w), dtype=np.float32)
    conc[valid_any] = agree_w[valid_any] / w_sum[valid_any]

    scat_boost = np.ones((h, w), dtype=np.float32)
    if has_reg and z_scatter is not None:
        scat_boost = np.where(
            reg_valid, 1.0 + 0.25 * np.clip(z_scatter, 0.0, 3.0), 1.0
        ).astype(np.float32)

    vdi = np.full((h, w), np.nan, dtype=np.float32)
    vdi[valid_any] = e_bar[valid_any] * (0.35 + 0.65 * conc[valid_any]) * scat_boost[valid_any]
    conc_pct = np.clip(np.rint(conc * 100.0), 0, 100).astype(np.uint8)
    conc_pct[~valid_any] = 0
    return vdi, conc_pct, n_mod


def encode_vdi_tile(vdi: np.ndarray, conc_pct: np.ndarray, n_mod: np.ndarray) -> np.ndarray:
    """Pack (vdi, conc_pct, n_mod) into structured 4-byte-per-pixel array."""
    out = np.zeros(vdi.shape, dtype=PIXEL_DTYPE)
    out['vdi'] = NODATA_I16
    ok = np.isfinite(vdi) & (n_mod > 0)
    if np.any(ok):
        q = np.clip(np.rint(vdi[ok] * 100.0), -32767, 32767).astype('<i2')
        out['vdi'][ok] = q
        out['conc'][ok] = conc_pct[ok]
        out['nmod'][ok] = n_mod[ok]
    return out


def resample_insar_tile(raw_i16: np.ndarray, target_ppd: int) -> np.ndarray:
    """Convert raw InSAR Int16 (0.1 mm/yr) to Float32 mm/yr at target_ppd."""
    h, w = raw_i16.shape
    if h != target_ppd or w != target_ppd:
        ys = ((np.arange(target_ppd) * 2 + 1) * h) // (2 * target_ppd)
        xs = ((np.arange(target_ppd) * 2 + 1) * w) // (2 * target_ppd)
        raw_i16 = raw_i16[np.ix_(ys, xs)]
    out = np.full((target_ppd, target_ppd), np.nan, dtype=np.float32)
    valid = raw_i16 != INSAR_NODATA
    out[valid] = raw_i16[valid].astype(np.float32) * 0.1
    return out


def build_vdi_pyramid(asset_root: pathlib.Path, hotbod_root: pathlib.Path) -> pathlib.Path:
    derived_root = asset_root / 'Derived'
    insar_dir = derived_root / 'insar'
    vdi_dir = derived_root / 'vdi'
    tiles_dir = vdi_dir / 'tiles'
    tiles_dir.mkdir(parents=True, exist_ok=True)

    regions = load_hotbod_regions(hotbod_root)
    insar_tiles: dict[str, dict] = {}
    insar_mf_path = insar_dir / 'manifest.json'
    if insar_mf_path.exists():
        insar_mf = json.loads(insar_mf_path.read_text())
        insar_tiles = insar_mf.get('tiles', {})
        print(f'[vdi] Loaded Orbital InSAR manifest: {len(insar_tiles)} tiles', flush=True)

    # Collect union of all 1x1 deg cells covered by HOTBOD regions OR Orbital InSAR
    cells: set[tuple[int, int]] = set()
    for reg in regions:
        for lat_s in range(int(math.floor(reg.lat_1d.min())), int(math.ceil(reg.lat_1d.max()))):
            for lon_w in range(int(math.floor(reg.lon_1d.min())), int(math.ceil(reg.lon_1d.max()))):
                cells.add((lat_s, lon_w))
    for k in insar_tiles:
        m = re.match(r'^lat([+-]\d+)_lon([+-]\d+)$', k)
        if m:
            cells.add((int(m.group(1)), int(m.group(2))))

    print(f'[vdi] Fusing {len(cells)} candidate 1x1 deg cells…', flush=True)

    manifest_tiles: dict[str, dict] = {}
    ow, oh = OVERVIEW
    ov_vdi_sum = np.zeros((oh, ow), dtype=np.float64)
    ov_conc_sum = np.zeros((oh, ow), dtype=np.float64)
    ov_nmod_max = np.zeros((oh, ow), dtype=np.uint8)
    ov_cnt = np.zeros((oh, ow), dtype=np.uint32)

    done = 0
    for lat_s, lon_w in sorted(cells):
        key = tile_key(lat_s, lon_w)
        ins_entry = insar_tiles.get(key)

        # Pick native tile resolution:
        # - Up to 600x600 (~185 m) where high-res InSAR (CA, HI, Iran, US Atlantic/Gulf, COMET-LiCS) exists
        # - 60x60 (~1.8 km) for regional seismic+GPS+gravity or global coastal cells
        ins_arr_raw = None
        ins_src = None
        if ins_entry is not None:
            tw, th = ins_entry['size']
            p = insar_dir / 'tiles' / f'{key}.bil'
            if p.exists() and p.stat().st_size == tw * th * 2:
                ins_arr_raw = np.fromfile(p, dtype='<i2').reshape((th, tw))
                ins_src = ins_entry['source']

        if ins_arr_raw is not None:
            ppd = min(600, max(60, max(ins_arr_raw.shape)))
        else:
            ppd = 60

        # North-up tile pixel centers
        lats = (lat_s + 1.0) - (np.arange(ppd, dtype=np.float64) + 0.5) / ppd
        lons = lon_w + (np.arange(ppd, dtype=np.float64) + 0.5) / ppd

        # Sample highest-priority covering HOTBOD region(s)
        reg_valid = np.zeros((ppd, ppd), dtype=bool)
        z_speed = np.zeros((ppd, ppd), dtype=np.float32)
        z_amp = np.zeros((ppd, ppd), dtype=np.float32)
        z_tide = np.zeros((ppd, ppd), dtype=np.float32)
        z_scatter = np.zeros((ppd, ppd), dtype=np.float32)
        z_grav = np.zeros((ppd, ppd), dtype=np.float32)
        has_grav_tile = False
        reg_used: list[str] = []

        for reg in regions:
            sampled = sample_regional_bilinear(reg, lats, lons)
            if sampled is None:
                continue
            new_m = sampled['valid'] & (~reg_valid)
            if not np.any(new_m):
                continue
            z_speed[new_m] = sampled['z_speed'][new_m]
            z_amp[new_m] = sampled['z_amp'][new_m]
            z_tide[new_m] = sampled['z_tide'][new_m]
            z_scatter[new_m] = sampled['z_scatter'][new_m]
            if sampled['z_grav'] is not None:
                z_grav[new_m] = sampled['z_grav'][new_m]
                has_grav_tile = True
            reg_valid |= new_m
            reg_used.append(reg.key)

        insar_mm_yr = resample_insar_tile(ins_arr_raw, ppd) if ins_arr_raw is not None else None
        if not np.any(reg_valid) and (insar_mm_yr is None or not np.any(np.isfinite(insar_mm_yr))):
            continue

        vdi, conc_pct, n_mod = compute_fused_vdi_tile(
            z_speed if np.any(reg_valid) else None,
            z_amp if np.any(reg_valid) else None,
            z_tide if np.any(reg_valid) else None,
            z_scatter if np.any(reg_valid) else None,
            z_grav if has_grav_tile else None,
            reg_valid if np.any(reg_valid) else None,
            insar_mm_yr,
        )
        packed = encode_vdi_tile(vdi, conc_pct, n_mod)
        valid = packed['vdi'] != NODATA_I16
        if not np.any(valid):
            continue

        part = tiles_dir / f'.{key}.bil.part'
        part.write_bytes(packed.tobytes())
        part.replace(tiles_dir / f'{key}.bil')

        max_m = int(packed['nmod'][valid].max())
        tags = list(reg_used)
        if ins_src is not None:
            tags.append(ins_src)
        manifest_tiles[key] = {
            'size': [ppd, ppd],
            'max_mod': max_m,
            'sources': tags,
        }

        # Accumulate into global 4096x2048 overview
        y0 = max(0, int(math.floor((90.0 - (lat_s + 1.0)) * oh / 180.0)))
        y1 = min(oh, max(y0 + 1, int(math.ceil((90.0 - lat_s) * oh / 180.0))))
        x0 = max(0, int(math.floor((lon_w + 180.0) * ow / 360.0)))
        x1 = min(ow, max(x0 + 1, int(math.ceil((lon_w + 181.0) * ow / 360.0))))
        bh, bw = y1 - y0, x1 - x0
        ys = np.clip((np.arange(ppd) * bh) // ppd, 0, bh - 1)
        xs = np.clip((np.arange(ppd) * bw) // ppd, 0, bw - 1)
        vy, vx = np.nonzero(valid)
        oy = ys[vy] + y0
        ox = xs[vx] + x0
        np.add.at(ov_vdi_sum, (oy, ox), packed['vdi'][vy, vx].astype(np.float64))
        np.add.at(ov_conc_sum, (oy, ox), packed['conc'][vy, vx].astype(np.float64))
        np.maximum.at(ov_nmod_max, (oy, ox), packed['nmod'][vy, vx])
        np.add.at(ov_cnt, (oy, ox), 1)

        done += 1
        if done % 500 == 0:
            print(f'[vdi] Fused {done} tiles…', flush=True)

    # Publish global 4096x2048 overview (4 bytes/pixel matching tile format!)
    ov = np.zeros((oh, ow), dtype=PIXEL_DTYPE)
    ov['vdi'] = NODATA_I16
    has = ov_cnt > 0
    ov['vdi'][has] = np.clip(np.rint(ov_vdi_sum[has] / ov_cnt[has]), -32767, 32767).astype('<i2')
    ov['conc'][has] = np.clip(np.rint(ov_conc_sum[has] / ov_cnt[has]), 0, 100).astype(np.uint8)
    ov['nmod'][has] = ov_nmod_max[has]

    ov_path = vdi_dir / f'overview_{ow}x{oh}.bil'
    ov_part = vdi_dir / f'.overview_{ow}x{oh}.bil.part'
    ov_part.write_bytes(ov.tobytes())
    ov_part.replace(ov_path)

    manifest = {
        'schema': 1,
        'product': '1kEE Fused Void & Deflection Index (VDI)',
        'updated_utc': datetime.datetime.now(datetime.timezone.utc).isoformat(),
        'units': 'sigma',
        'scale': 0.01,
        'nodata': NODATA_I16,
        'pixel_format': 'i16_vdi_centi_u8_conc_pct_u8_nmod',
        'bytes_per_pixel': 4,
        'overview': ov_path.name,
        'overview_size': [ow, oh],
        'tile_count': len(manifest_tiles),
        'tiles': manifest_tiles,
    }
    mf_path = vdi_dir / 'manifest.json'
    mf_part = vdi_dir / '.manifest.json.part'
    mf_part.write_text(json.dumps(manifest, separators=(',', ':')) + '\n')
    mf_part.replace(mf_path)

    n5 = sum(1 for v in manifest_tiles.values() if v['max_mod'] >= 5)
    n4 = sum(1 for v in manifest_tiles.values() if v['max_mod'] == 4)
    n3 = sum(1 for v in manifest_tiles.values() if v['max_mod'] == 3)
    print(
        f'Published Fused VDI pyramid at {vdi_dir}: {len(manifest_tiles)} tiles '
        f'(5-mod={n5}, 4-mod={n4}, 3-mod={n3}, 1-2-mod={len(manifest_tiles)-n5-n4-n3}; '
        f'{int(has.sum()):,} non-empty overview cells)',
        flush=True,
    )
    return vdi_dir


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--asset-root', required=True, type=pathlib.Path)
    ap.add_argument(
        '--hotbod-root',
        type=pathlib.Path,
        default=pathlib.Path.home() / 'Code/HOTBOD',
        help='Path to solved HOTBOD workspace containing data/regions_v3/',
    )
    args = ap.parse_args()
    if not args.asset_root.is_dir():
        ap.error(f'Asset root not available: {args.asset_root}')
    build_vdi_pyramid(args.asset_root, args.hotbod_root)


if __name__ == '__main__':
    main()
