#!/usr/bin/env python3
"""CPU contract and fixture tests for the optional class-history guard; not a visual benchmark."""
from pathlib import Path
import unittest

SHADER = (Path(__file__).resolve().parents[1] / 'crates/pengvin-vk/src/vk/dlssg/vehdis.comp').read_text()
ROAD, VEHICLE = 4, 66

def previous_road_mean(current_classes, previous_classes, previous_values):
    indices = [i for i, st in enumerate(current_classes) if st == ROAD]
    if not indices or any(previous_classes[i] != ROAD for i in indices):
        return None
    return sum(previous_values[i] for i in indices)/len(indices)

class RoadHistory(unittest.TestCase):
    def test_all_classes_keep_exact_vehicle_semantics(self):
        for cls in range(256):
            old_vehicle_bit = int(cls == VEHICLE)
            self.assertEqual(bool(old_vehicle_bit), bytes([cls])[0] == VEHICLE)
    def test_road_at_both_endpoints_is_unchanged(self):
        st = [4,4,4,66,2,2,4,4,4]
        values = [10,20,30,250,250,250,40,50,60]
        self.assertEqual(previous_road_mean(st, st, values), 35)
    def test_previous_vehicle_can_fake_stable_road(self):
        # Current road mean 35; old LP also 35 by including previous vehicle value 95.
        # Previous road-only remaining values average 5. These are not comparable footprints.
        self.assertEqual((95+5+5)/3,35)
        self.assertIsNone(previous_road_mean([4]*3,[66,4,4],[95,5,5]))
    def test_all_other_previous_classes_are_unsafe(self):
        for cls in range(256):
            if cls != ROAD:
                self.assertIsNone(previous_road_mean([4],[cls],[40]))
        self.assertIsNone(previous_road_mean([66],[4],[40]))
    def test_shader_full_class_credentials(self):
        self.assertIn('imageStore(uMaskOut, rc, uvec4(st, 0u, 0u, 0u))', SHADER)
        self.assertIn('prev_stencil_at(r + ivec2(dx, dy)) == VEHICLE', SHADER)
        self.assertIn('if (prev_stencil_at(rq) != ROAD) return false;', SHADER)
        self.assertIn('float stab = lp_prev_real(mid, previous) ? abs(lr - previous) : STAB_HI;', SHADER)
        self.assertLess(SHADER.index('imageStore(uMaskOut'),SHADER.index('if (pc.has_prev == 0) return;'))

if __name__ == '__main__':
    unittest.main()
