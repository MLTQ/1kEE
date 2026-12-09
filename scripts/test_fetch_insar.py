#!/usr/bin/env python3
"""Unit tests for scripts/fetch_insar.py."""
import json
import pathlib
import sys
import tempfile
import unittest

import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import fetch_insar


class FetchInsarTests(unittest.TestCase):
    def test_quantize_mm_yr_roundtrip_and_nodata(self):
        arr = np.array([np.nan, -15.4, 0.0, 22.7, 5000.0], dtype=np.float32)
        q = fetch_insar.quantize_mm_yr_to_i16(arr)
        self.assertEqual(int(q[0]), fetch_insar.NODATA)
        self.assertEqual(int(q[1]), -154)
        self.assertEqual(int(q[2]), 0)
        self.assertEqual(int(q[3]), 227)
        self.assertEqual(int(q[4]), fetch_insar.NODATA)

    def test_priority_merge_and_overview_generation(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            tiles = root / 'tiles'
            tiles.mkdir()
            manifest_tiles: dict[str, dict] = {}

            # Coarse low-priority source writes +10.0 mm/yr across whole tile (20x20)
            coarse = np.full((20, 20), 100, dtype='<i2')
            fetch_insar.merge_tile_i16(tiles, manifest_tiles, 33, -119, coarse, 'global_coastal')

            # High-priority fine source writes -20.0 mm/yr on left half, nodata on right half (40x40)
            fine = np.full((40, 40), fetch_insar.NODATA, dtype='<i2')
            fine[:, :20] = -200
            fetch_insar.merge_tile_i16(tiles, manifest_tiles, 33, -119, fine, 'ca_vlm')

            self.assertEqual(manifest_tiles['lat+33_lon-119']['size'], [40, 40])
            self.assertEqual(manifest_tiles['lat+33_lon-119']['source'], 'ca_vlm')
            merged = np.fromfile(tiles / 'lat+33_lon-119.bil', dtype='<i2').reshape((40, 40))
            self.assertEqual(int(merged[20, 5]), -200)
            self.assertEqual(int(merged[20, 35]), 100)

            fetch_insar.build_overview_and_manifest(root, manifest_tiles)
            mf = json.loads((root / 'manifest.json').read_text())
            self.assertEqual(mf['tile_count'], 1)
            ov = np.fromfile(root / 'overview_4096x2048.bil', dtype='<i2').reshape((2048, 4096))
            self.assertTrue(np.any(ov != fetch_insar.NODATA))

    def test_point_table_binning_converts_cm_yr_to_mm_yr(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            tiles = root / 'tiles'
            tiles.mkdir()
            txt = root / 'RI.txt'
            # -1.2 cm/yr -> -12.0 mm/yr -> raw -120
            txt.write_text('-71.40 41.70 -1.20 0.05\n-71.40 41.70 -1.40 0.05\n')
            manifest_tiles: dict[str, dict] = {}
            n = fetch_insar.ingest_point_table_to_tiles(
                txt, tiles, manifest_tiles, 'us_atlantic',
                unit_scale_to_mm_yr=10.0, tile_ppd=100, is_csv=False,
            )
            self.assertEqual(n, 1)
            arr = np.fromfile(tiles / 'lat+41_lon-072.bil', dtype='<i2').reshape((100, 100))
            valid = arr[arr != fetch_insar.NODATA]
            self.assertEqual(valid.tolist(), [-130])


if __name__ == '__main__':
    unittest.main()
