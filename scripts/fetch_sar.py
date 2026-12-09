#!/usr/bin/env python3
"""Prepare the Global Seasonal Sentinel-1 Coherence & Backscatter dataset for 1kEE.

Source: Earth Big Data / NASA ASF Global Seasonal Sentinel-1 Interferometric Coherence
and Backscatter Data Set (Kellndorfer et al., Scientific Data 9, 2022; AWS Open Data,
s3://sentinel-1-global-coherence-earthbigdata, zero credentials required).

Outputs under <asset-root>/Derived/sar/<product>/ (products: coh12, amp):
  - overview_4096x2048.bil     (u8, global -180..180, -90..90)
  - global_36000x18000.bil     (u8, global 100 ppd ~1.1 km, north-up)
  - tiles/lat+33_lon-119.bil   (u8, 1200x1200 native 3-arcsec ~90 m 1x1 deg cells)
  - manifest.json              (schema, checksums, citations, quantization)
"""
from __future__ import annotations

import argparse
import concurrent.futures
import datetime
import hashlib
import json
import math
import pathlib
import shutil
import subprocess
import tempfile
import urllib.error
import urllib.request
from typing import Iterable

import numpy as np

S3_BASE = 'https://sentinel-1-global-coherence-earthbigdata.s3.amazonaws.com'
SEASON = 'fall'
NATIVE = (36000, 18000)
OVERVIEW = (4096, 2048)
TILE_SIZE = 1200

# Amp dB quantization: byte 0 = nodata; bytes 1..255 map [-28.0, +10.0] dB linearly.
AMP_DB_MIN = -28.0
AMP_DB_MAX = 10.0

PRODUCTS = {
    'coh12': {
        'label': 'Sentinel-1 12-day VV Coherence',
        'mosaic_key': f'data/mosaics/Global_{SEASON}_vv_COH12_100ppd.tif',
        'tile_suffix': f'{SEASON}_vv_COH12.tif',
        'units': 'coherence',
        'scale': 0.01,
        'offset': 0.0,
        'nodata': 0,
        'source_dtype': 'Byte',
    },
    'amp': {
        'label': 'Sentinel-1 VV Backscatter',
        'mosaic_key': f'data/mosaics/Global_{SEASON}_vv_AMP_100ppd.tif',
        'tile_suffix': f'{SEASON}_vv_AMP.tif',
        'units': 'dB',
        'scale': (AMP_DB_MAX - AMP_DB_MIN) / 254.0,
        'offset': AMP_DB_MIN - (AMP_DB_MAX - AMP_DB_MIN) / 254.0,
        'nodata': 0,
        'source_dtype': 'UInt16',
    },
}

# Curated high-interest global regional bounding boxes [west, south, east, north]
# for native ~90 m (1200x1200) 1x1 deg tile population.
TILE_PACKS = {
    'none': [],
    'core': [
        # California & Southwest US
        (-125, 31, -114, 42),
        # US Northeast & Mid-Atlantic
        (-80, 36, -69, 44),
        # US Gulf Coast & Texas Triangle
        (-99, 25, -88, 33),
        # Pacific Northwest
        (-125, 42, -120, 49),
        # Western & Central Europe (UK, France, Germany, Alps, Italy)
        (-6, 43, 17, 55),
        # Japan & Korea
        (126, 31, 142, 42),
        # Eastern China (Beijing, Shanghai, Pearl River Delta)
        (112, 22, 122, 41),
    ],
    'world_priority': [
        # Full CONUS + Southern Canada + Northern Mexico
        (-125, 25, -67, 49),
        # Western, Central & Southern Europe
        (-10, 36, 25, 59),
        # East Asia (China coastal/central, Korea, Japan, Taiwan)
        (104, 21, 146, 45),
        # Middle East & Anatolia / Iran
        (26, 24, 61, 42),
        # Andes (Peru / Chile) & Mexico City
        (-102, 18, -96, 22),
        (-77, -36, -66, -10),
        # Hawaii & Iceland
        (-161, 18, -154, 23),
        (-25, 63, -13, 67),
    ],
}


def run(*args) -> None:
    subprocess.run([str(a) for a in args], check=True)


def info(path: pathlib.Path) -> dict:
    return json.loads(subprocess.check_output(['gdalinfo', '-json', str(path)]))


def digest(path: pathlib.Path) -> str:
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def fetch_url(url: str, path: pathlib.Path) -> None:
    if path.exists():
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    part = path.with_suffix(path.suffix + '.part')
    run(
        'curl', '-fLsS', '--retry', '3', '--connect-timeout', '20', '--max-time', '1800',
        '-C', '-', url, '-o', part,
    )
    part.replace(path)


def s3_tile_name(lat_south: int, lon_west: int) -> str:
    """Earth Big Data names 1x1 deg tiles by their NORTH latitude and WEST longitude."""
    north = lat_south + 1
    ns = f'N{north:02d}' if north >= 0 else f'S{abs(north):02d}'
    ew = f'E{lon_west:03d}' if lon_west >= 0 else f'W{abs(lon_west):03d}'
    return f'{ns}{ew}'


def canonical_tile_stem(lat_south: int, lon_west: int) -> str:
    """1kEE canonical tile name uses SOUTH latitude and WEST longitude."""
    return f'lat{lat_south:+03d}_lon{lon_west:+04d}'


def quantize_amp_u16_to_u8(arr_u16: np.ndarray) -> np.ndarray:
    """Convert Sentinel-1 linear amplitude UInt16 DN to quantized u8 dB (0 = nodata)."""
    out = np.zeros(arr_u16.shape, dtype=np.uint8)
    valid = arr_u16 > 0
    if not np.any(valid):
        return out
    dn = arr_u16[valid].astype(np.float32)
    db = 20.0 * np.log10(dn) - 83.0
    norm = np.clip((db - AMP_DB_MIN) / (AMP_DB_MAX - AMP_DB_MIN), 0.0, 1.0)
    out[valid] = np.round(norm * 254.0).astype(np.uint8) + 1
    return out


def quantize_coh_u8(arr_u8: np.ndarray) -> np.ndarray:
    """Preserve Earth Big Data coherence Byte values (0 = nodata, 1..100 = 0.01..1.00)."""
    return np.clip(arr_u8, 0, 100).astype(np.uint8)


def convert_amp_mosaic_to_u8_tif(src_tif: pathlib.Path, dst_tif: pathlib.Path) -> None:
    """Convert a global UInt16 AMP GeoTIFF into a quantized u8 dB GeoTIFF in strip chunks."""
    # Use gdal_translate to raw ENVI bil, convert in chunks with numpy, and wrap back with georeference.
    meta = info(src_tif)
    w, h = meta['size']
    gt = meta['geoTransform']
    with tempfile.TemporaryDirectory(prefix='.amp-conv-', dir=dst_tif.parent) as tmp:
        tmp_p = pathlib.Path(tmp)
        raw_in = tmp_p / 'in.bil'
        raw_out = tmp_p / 'out.bil'
        run('gdal_translate', '-q', '-of', 'EHdr', '-ot', 'UInt16', src_tif, raw_in)
        rows_per_chunk = 512
        with raw_in.open('rb') as fin, raw_out.open('wb') as fout:
            remaining = h
            while remaining > 0:
                chunk_h = min(rows_per_chunk, remaining)
                buf = fin.read(w * chunk_h * 2)
                arr = np.frombuffer(buf, dtype='<u2').reshape((chunk_h, w))
                fout.write(quantize_amp_u16_to_u8(arr).tobytes())
                remaining -= chunk_h
        # Write matching EHdr header for u8 output
        hdr = (
            f'BYTEORDER      I\n'
            f'LAYOUT         BIL\n'
            f'NROWS          {h}\n'
            f'NCOLS          {w}\n'
            f'NBANDS         1\n'
            f'NBITS          8\n'
            f'BANDROWBYTES   {w}\n'
            f'TOTALROWBYTES  {w}\n'
            f'PIXELTYPE      UNSIGNEDINT\n'
            f'ULXMAP         {gt[0] + gt[1] * 0.5:.12f}\n'
            f'ULYMAP         {gt[3] + gt[5] * 0.5:.12f}\n'
            f'XDIM           {abs(gt[1]):.12f}\n'
            f'YDIM           {abs(gt[5]):.12f}\n'
            f'NODATA         0\n'
        )
        raw_out.with_suffix('.hdr').write_text(hdr)
        run(
            'gdal_translate', '-q', '-of', 'GTiff', '-a_srs', 'EPSG:4326',
            '-a_nodata', '0', '-co', 'COMPRESS=LZW', '-co', 'TILED=YES',
            raw_out, dst_tif,
        )


def check_u8_grid(path: pathlib.Path, size: tuple[int, int]) -> None:
    meta = info(path)
    if meta['size'] != list(size) or path.stat().st_size != size[0] * size[1]:
        raise ValueError(f'Incomplete prepared SAR grid: {path}')
    if meta['bands'][0]['type'] != 'Byte' or meta['bands'][0].get('noDataValue') != 0:
        raise ValueError(f'Invalid SAR grid type/nodata: {path}')
    expected = [-180.0, 360.0 / size[0], 0.0, 90.0, 0.0, -180.0 / size[1]]
    if not all(math.isclose(a, b, abs_tol=1e-7) for a, b in zip(meta['geoTransform'], expected)):
        raise ValueError(f'Invalid prepared SAR registration: {path}')


def prepare_global_product(
    product: str,
    source_tif: pathlib.Path,
    out_dir: pathlib.Path,
    native: tuple[int, int] = NATIVE,
    overview: tuple[int, int] = OVERVIEW,
) -> pathlib.Path:
    """Prepare Tier 0 (overview) and Tier 1 (global 100 ppd) grids atomically."""
    spec = PRODUCTS[product]
    full_target = out_dir / f'global_{native[0]}x{native[1]}.bil'
    small_target = out_dir / f'overview_{overview[0]}x{overview[1]}.bil'
    manifest_target = out_dir / 'manifest.json'
    if full_target.exists() and small_target.exists() and manifest_target.exists():
        print(f'[{product}] Global Tier 0 + Tier 1 already prepared at {out_dir}', flush=True)
        return out_dir

    meta = info(source_tif)
    if meta['size'] != [36000, 13900] or meta['bands'][0]['type'] != spec['source_dtype']:
        raise ValueError(f'Unexpected {product} source metadata: {meta["size"]} {meta["bands"][0]["type"]}')

    out_dir.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=f'.sar-{product}-', dir=out_dir.parent) as scratch_str:
        scratch = pathlib.Path(scratch_str)
        work_tif = source_tif
        if product == 'amp':
            print(f'[{product}] Quantizing global 36000x13900 UInt16 backscatter -> u8 dB…', flush=True)
            work_tif = scratch / 'amp_u8.tif'
            convert_amp_mosaic_to_u8_tif(source_tif, work_tif)

        staging = scratch / product
        staging.mkdir()
        full = staging / f'global_{native[0]}x{native[1]}.bil'
        print(f'[{product}] Warping global 100 ppd grid ({native[0]}x{native[1]})…', flush=True)
        run(
            'gdalwarp', '-q', '-overwrite', '-of', 'EHdr', '-ot', 'Byte',
            '-s_srs', 'EPSG:4326', '-t_srs', 'EPSG:4326',
            '-te', '-180', '-90', '180', '90', '-ts', *native, '-r', 'near',
            '-srcnodata', '0', '-dstnodata', '0', work_tif, full,
        )
        small = staging / f'overview_{overview[0]}x{overview[1]}.bil'
        print(f'[{product}] Building {overview[0]}x{overview[1]} global overview…', flush=True)
        run(
            'gdal_translate', '-q', '-of', 'EHdr', '-ot', 'Byte',
            '-outsize', *overview, '-r', 'average', '-a_nodata', '0', full, small,
        )
        check_u8_grid(full, native)
        check_u8_grid(small, overview)

        manifest = {
            'schema': 1,
            'product': product,
            'label': spec['label'],
            'season': SEASON,
            'retrieved_utc': datetime.datetime.now(datetime.timezone.utc).isoformat(),
            'source_url': f'{S3_BASE}/{spec["mosaic_key"]}',
            'source_sha256': digest(source_tif),
            'units': spec['units'],
            'scale': spec['scale'],
            'offset': spec['offset'],
            'nodata': 0,
            'byte_order': 'little',
            'bounds': [-180, -90, 180, 90],
            'source_latitude_coverage': [-58, 81],
            'tile_size': TILE_SIZE,
            'citations': ['https://doi.org/10.1038/s41597-022-01227-3'],
            'grids': [
                {'file': p.name, 'size': list(sz), 'sha256': digest(p)}
                for p, sz in [(full, native), (small, overview)]
            ],
        }
        (staging / 'manifest.json').write_text(json.dumps(manifest, indent=2) + '\n')

        if out_dir.exists():
            # Preserve existing tiles/ directory if present
            for p in staging.iterdir():
                dest = out_dir / p.name
                if dest.exists():
                    dest.unlink()
                p.rename(dest)
        else:
            staging.rename(out_dir)
    print(f'[{product}] Prepared global Tier 0 + Tier 1 at {out_dir}', flush=True)
    return out_dir


def land_cells_from_overview(
    overview_bil: pathlib.Path,
    bboxes: Iterable[tuple[int, int, int, int]],
) -> list[tuple[int, int]]:
    """Return unique (lat_south, lon_west) 1x1 deg cells that contain non-zero SAR land pixels."""
    arr = np.fromfile(overview_bil, dtype=np.uint8).reshape((OVERVIEW[1], OVERVIEW[0]))
    seen: set[tuple[int, int]] = set()
    cells: list[tuple[int, int]] = []
    for west, south, east, north in bboxes:
        for lat_s in range(max(-58, south), min(80, north)):
            y0 = int(math.floor((90.0 - (lat_s + 1)) * OVERVIEW[1] / 180.0))
            y1 = max(y0 + 1, int(math.ceil((90.0 - lat_s) * OVERVIEW[1] / 180.0)))
            y0, y1 = max(0, y0), min(OVERVIEW[1], y1)
            for lon_w in range(max(-180, west), min(180, east)):
                if (lat_s, lon_w) in seen:
                    continue
                x0 = int(math.floor((lon_w + 180.0) * OVERVIEW[0] / 360.0))
                x1 = max(x0 + 1, int(math.ceil((lon_w + 181.0) * OVERVIEW[0] / 360.0)))
                x0, x1 = max(0, x0), min(OVERVIEW[0], x1)
                if np.any(arr[y0:y1, x0:x1] > 0):
                    seen.add((lat_s, lon_w))
                    cells.append((lat_s, lon_w))
    return sorted(cells)


def prepare_one_tile(
    product: str,
    lat_south: int,
    lon_west: int,
    tiles_dir: pathlib.Path,
) -> tuple[str, str]:
    """Download one native 3-arcsec (~90 m) 1200x1200 tile from S3 and write canonical u8 .bil."""
    stem = canonical_tile_stem(lat_south, lon_west)
    out_bil = tiles_dir / f'{stem}.bil'
    if out_bil.exists() and out_bil.stat().st_size == TILE_SIZE * TILE_SIZE:
        return (stem, 'cached')

    s3_name = s3_tile_name(lat_south, lon_west)
    url = f'{S3_BASE}/data/tiles/{s3_name}/{s3_name}_{PRODUCTS[product]["tile_suffix"]}'

    with tempfile.TemporaryDirectory(prefix='.tile-', dir=tiles_dir) as tmp:
        tmp_p = pathlib.Path(tmp)
        tif_p = tmp_p / 'tile.tif'
        try:
            req = urllib.request.Request(url, headers={'User-Agent': '1kEE-SAR-Fetcher/1.0'})
            with urllib.request.urlopen(req, timeout=30) as resp:
                tif_p.write_bytes(resp.read())
        except urllib.error.HTTPError as e:
            if e.code in (403, 404):
                return (stem, 'missing')
            return (stem, f'http_{e.code}')
        except Exception as e:
            return (stem, f'err:{e}')

        raw_p = tmp_p / 'tile.bil'
        try:
            if product == 'coh12':
                run(
                    'gdalwarp', '-q', '-overwrite', '-of', 'EHdr', '-ot', 'Byte',
                    '-te', str(lon_west), str(lat_south), str(lon_west + 1), str(lat_south + 1),
                    '-ts', str(TILE_SIZE), str(TILE_SIZE), '-r', 'near',
                    '-srcnodata', '0', '-dstnodata', '0', tif_p, raw_p,
                )
                arr = np.fromfile(raw_p, dtype=np.uint8)
                if arr.size != TILE_SIZE * TILE_SIZE:
                    return (stem, 'bad_size')
                arr = quantize_coh_u8(arr)
            else:
                run(
                    'gdalwarp', '-q', '-overwrite', '-of', 'EHdr', '-ot', 'UInt16',
                    '-te', str(lon_west), str(lat_south), str(lon_west + 1), str(lat_south + 1),
                    '-ts', str(TILE_SIZE), str(TILE_SIZE), '-r', 'near',
                    '-srcnodata', '0', '-dstnodata', '0', tif_p, raw_p,
                )
                arr_u16 = np.fromfile(raw_p, dtype='<u2')
                if arr_u16.size != TILE_SIZE * TILE_SIZE:
                    return (stem, 'bad_size')
                arr = quantize_amp_u16_to_u8(arr_u16)
        except Exception as e:
            return (stem, f'gdal_err:{e}')

        if not np.any(arr > 0):
            return (stem, 'empty')
        part = tiles_dir / f'.{stem}.bil.part'
        part.write_bytes(arr.tobytes())
        part.replace(out_bil)
        return (stem, 'ok')


def populate_tiles(
    product: str,
    out_dir: pathlib.Path,
    bboxes: list[tuple[int, int, int, int]],
    workers: int = 8,
    max_tiles: int | None = None,
) -> dict[str, int]:
    tiles_dir = out_dir / 'tiles'
    tiles_dir.mkdir(parents=True, exist_ok=True)
    overview_bil = out_dir / f'overview_{OVERVIEW[0]}x{OVERVIEW[1]}.bil'
    cells = land_cells_from_overview(overview_bil, bboxes)
    if max_tiles is not None:
        cells = cells[:max_tiles]
    print(f'[{product}] Populating up to {len(cells)} native ~90 m (1200x1200) tiles ({workers} workers)…', flush=True)
    stats = {'ok': 0, 'cached': 0, 'missing': 0, 'empty': 0, 'other': 0}
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
        futs = [ex.submit(prepare_one_tile, product, lat_s, lon_w, tiles_dir) for lat_s, lon_w in cells]
        done = 0
        for fut in concurrent.futures.as_completed(futs):
            _, status = fut.result()
            stats[status if status in stats else 'other'] += 1
            done += 1
            if done % 100 == 0 or done == len(futs):
                print(
                    f'[{product}] tiles {done}/{len(futs)}: ok={stats["ok"]} cached={stats["cached"]} '
                    f'missing={stats["missing"]} other={stats["other"]}',
                    flush=True,
                )
    return stats


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        '--asset-root', required=True, type=pathlib.Path,
        help='Existing data drive/root containing Data and Derived (e.g. /run/media/m/Minkowski)',
    )
    parser.add_argument(
        '--products', nargs='+', default=['coh12', 'amp'], choices=list(PRODUCTS.keys()),
        help='SAR products to prepare (default: coh12 amp)',
    )
    parser.add_argument(
        '--tile-pack', default='core', choices=list(TILE_PACKS.keys()) + ['global'],
        help='Native ~90 m 1x1 deg tile pack to populate (default: core)',
    )
    parser.add_argument(
        '--bbox', nargs=4, type=int, action='append', metavar=('W', 'S', 'E', 'N'),
        help='Additional integer degree bbox [W S E N] to fetch at native ~90 m',
    )
    parser.add_argument('--workers', type=int, default=8)
    parser.add_argument('--max-tiles', type=int, default=None)
    args = parser.parse_args()

    if not args.asset_root.is_dir():
        parser.error(f'Asset root not available: {args.asset_root}')
    for tool in ['curl', 'gdalinfo', 'gdal_translate', 'gdalwarp']:
        if not shutil.which(tool):
            parser.error(f'Required tool missing: {tool}')

    source_dir = args.asset_root / 'Data/SAR/Sentinel1_Global_Coherence'
    derived_root = args.asset_root / 'Derived/sar'
    source_dir.mkdir(parents=True, exist_ok=True)

    bboxes: list[tuple[int, int, int, int]] = []
    if args.tile_pack == 'global':
        bboxes.append((-180, -58, 180, 80))
    else:
        bboxes.extend(TILE_PACKS[args.tile_pack])
    if args.bbox:
        bboxes.extend(tuple(b) for b in args.bbox)

    for product in args.products:
        spec = PRODUCTS[product]
        src_tif = source_dir / pathlib.Path(spec['mosaic_key']).name
        print(f'[{product}] Ensuring global source mosaic {src_tif.name}…', flush=True)
        fetch_url(f'{S3_BASE}/{spec["mosaic_key"]}', src_tif)
        out_dir = prepare_global_product(product, src_tif, derived_root / product)
        if bboxes:
            populate_tiles(product, out_dir, bboxes, workers=args.workers, max_tiles=args.max_tiles)

    print(f'Prepared Sentinel-1 SAR dataset under {derived_root.resolve()}.', flush=True)


if __name__ == '__main__':
    main()
