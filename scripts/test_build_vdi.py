#!/usr/bin/env python3
"""Unit tests for scripts/build_vdi.py."""
import pathlib
import sys
import unittest

import numpy as np

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import build_vdi


class BuildVdiTests(unittest.TestCase):
    def test_five_modality_concordant_void_gives_positive_high_concordance_vdi(self):
        # Concordant cavity/void: slow speed (-2), amplified deflection (+2), negative gravity (-2),
        # subsiding InSAR (-24 mm/yr = -2 sigma), elevated tidal residual (+1.5)
        shape = (10, 10)
        vdi, conc, nmod = build_vdi.compute_fused_vdi_tile(
            z_speed=np.full(shape, -2.0, dtype=np.float32),
            z_amp=np.full(shape, 2.0, dtype=np.float32),
            z_tide=np.full(shape, 1.5, dtype=np.float32),
            z_scatter=np.full(shape, 1.0, dtype=np.float32),
            z_grav=np.full(shape, -2.0, dtype=np.float32),
            reg_valid=np.ones(shape, dtype=bool),
            insar_mm_yr=np.full(shape, -24.0, dtype=np.float32),
        )
        self.assertGreater(float(vdi[5, 5]), 1.8)
        self.assertGreaterEqual(int(conc[5, 5]), 95)
        self.assertEqual(int(nmod[5, 5]), 5)

    def test_rigid_dense_intrusion_gives_negative_vdi(self):
        shape = (10, 10)
        vdi, conc, nmod = build_vdi.compute_fused_vdi_tile(
            z_speed=np.full(shape, 2.2, dtype=np.float32),
            z_amp=np.full(shape, -1.8, dtype=np.float32),
            z_tide=np.full(shape, 0.5, dtype=np.float32),
            z_scatter=np.zeros(shape, dtype=np.float32),
            z_grav=np.full(shape, 2.0, dtype=np.float32),
            reg_valid=np.ones(shape, dtype=bool),
            insar_mm_yr=np.full(shape, 18.0, dtype=np.float32),
        )
        self.assertLess(float(vdi[5, 5]), -1.5)
        self.assertGreaterEqual(int(conc[5, 5]), 90)
        self.assertEqual(int(nmod[5, 5]), 5)

    def test_encode_packs_4_bytes_per_pixel_and_preserves_nodata(self):
        vdi = np.array([[np.nan, 1.75], [-2.10, 0.0]], dtype=np.float32)
        conc = np.array([[0, 88], [92, 50]], dtype=np.uint8)
        nmod = np.array([[0, 5], [4, 2]], dtype=np.uint8)
        packed = build_vdi.encode_vdi_tile(vdi, conc, nmod)
        self.assertEqual(packed.tobytes().__len__(), 16)
        self.assertEqual(int(packed['vdi'][0, 0]), build_vdi.NODATA_I16)
        self.assertEqual(int(packed['vdi'][0, 1]), 175)
        self.assertEqual(int(packed['conc'][0, 1]), 88)
        self.assertEqual(int(packed['nmod'][0, 1]), 5)
        self.assertEqual(int(packed['vdi'][1, 0]), -210)


if __name__ == '__main__':
    unittest.main()
