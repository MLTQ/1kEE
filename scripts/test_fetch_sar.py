#!/usr/bin/env python3
"""Unit tests for scripts/fetch_sar.py."""
import pathlib
import sys
import tempfile
import unittest

import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import fetch_sar


class FetchSarTests(unittest.TestCase):
    def test_s3_and_canonical_tile_names_across_four_hemispheres(self):
        # Verified against Earth Big Data S3 GeoTIFF geoTransforms:
        # N34W119 -> origin (-119, 34) -> lat [33, 34], lon [-119, -118]
        self.assertEqual(fetch_sar.s3_tile_name(33, -119), 'N34W119')
        self.assertEqual(fetch_sar.canonical_tile_stem(33, -119), 'lat+33_lon-119')
        # Berlin: N52E013 -> lat [51, 52], lon [13, 14]
        self.assertEqual(fetch_sar.s3_tile_name(51, 13), 'N52E013')
        self.assertEqual(fetch_sar.canonical_tile_stem(51, 13), 'lat+51_lon+013')
        # Sydney: S34E151 -> origin (151, -34) -> lat [-35, -34], lon [151, 152]
        self.assertEqual(fetch_sar.s3_tile_name(-35, 151), 'S34E151')
        self.assertEqual(fetch_sar.canonical_tile_stem(-35, 151), 'lat-35_lon+151')
        # Santiago: S34W071 -> origin (-71, -34) -> lat [-35, -34], lon [-71, -70]
        self.assertEqual(fetch_sar.s3_tile_name(-35, -71), 'S34W071')
        self.assertEqual(fetch_sar.canonical_tile_stem(-35, -71), 'lat-35_lon-071')

    def test_amp_u16_quantization_preserves_nodata_and_monotonicity(self):
        # DN = 0 -> nodata (0)
        # DN = 1000 -> 20*log10(1000) - 83 = -23 dB
        # DN = 10000 -> 20*log10(10000) - 83 = -3 dB
        # DN = 30000 -> ~+6.54 dB
        arr = np.array([0, 1000, 10000, 30000], dtype=np.uint16)
        q = fetch_sar.quantize_amp_u16_to_u8(arr)
        self.assertEqual(int(q[0]), 0)
        self.assertGreater(int(q[1]), 1)
        self.assertGreater(int(q[2]), int(q[1]))
        self.assertGreater(int(q[3]), int(q[2]))
        # Check physical dB roundtrip accuracy within 0.2 dB
        spec = fetch_sar.PRODUCTS['amp']
        db_10000 = q[2] * spec['scale'] + spec['offset']
        self.assertAlmostEqual(db_10000, -3.0, delta=0.2)

    def test_coh_quantization_clamps_valid_range(self):
        arr = np.array([0, 1, 55, 100, 255], dtype=np.uint8)
        q = fetch_sar.quantize_coh_u8(arr)
        self.assertEqual(q.tolist(), [0, 1, 55, 100, 100])

    def test_land_cells_from_overview_selects_only_nonzero_cells(self):
        with tempfile.TemporaryDirectory() as tmp:
            ov = pathlib.Path(tmp) / 'overview.bil'
            grid = np.zeros((fetch_sar.OVERVIEW[1], fetch_sar.OVERVIEW[0]), dtype=np.uint8)
            # Mark Los Angeles cell lat [33, 34], lon [-119, -118]
            y = int((90.0 - 33.5) * fetch_sar.OVERVIEW[1] / 180.0)
            x = int((-118.5 + 180.0) * fetch_sar.OVERVIEW[0] / 360.0)
            grid[y, x] = 75
            grid.tofile(ov)
            cells = fetch_sar.land_cells_from_overview(ov, [(-120, 32, -117, 35)])
            self.assertIn((33, -119), cells)
            self.assertNotIn((32, -120), cells)


if __name__ == '__main__':
    unittest.main()
