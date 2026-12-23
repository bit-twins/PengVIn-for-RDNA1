#!/usr/bin/env python3
"""CPU/compiled-module checks for the v2.2 same-dispatch feedback fix. No game or GPU."""
from pathlib import Path
import re
import subprocess
import sys
import unittest

ROOT = Path(__file__).resolve().parents[1]
P = ROOT / "crates/pengvin-vk/src/vk/dlssg"
SHADER = (P / "vehdis.comp").read_text()
HOST = (P / "vehdis.rs").read_text()
def sample_pipeline(src, order, in_place=False):
    """1-D model, not a surrogate for picture quality. LP mask uses immutable endpoints."""
    output = list(src)
    stock = output if in_place else list(src)
    # Near a sharp brightness step, correcting the left neighbour can cross the right pixel's threshold.
    for i in order:
        lp = sum(stock[max(0, min(j, len(stock)-1))] for j in (i-1, i, i+1))/3
        if lp > 10:
            output[i] = 0
    return output

class Snapshot(unittest.TestCase):
    def test_feedback_changes_schedule(self):
        vals = [0, 20, 20, 0]
        forward = [1, 2]
        self.assertNotEqual(sample_pipeline(vals, forward, True), sample_pipeline(vals, reversed(forward), True))
        self.assertEqual(sample_pipeline(vals, forward), sample_pipeline(vals, reversed(forward)))
    def test_written_shader_does_not_sample_output(self):
        self.assertRegex(SHADER, r'writeonly\s+image2D\s+uGen')
        self.assertNotRegex(SHADER, r'imageLoad\s*\(\s*uGen')
        self.assertIn('texelFetch(uStock, q, 0)', SHADER)
        self.assertIn('texelFetch(uStock, p, 0)', SHADER)
    def test_host_read_write_lifetimes_are_separate(self):
        body = HOST.split('fn run(&mut self',1)[1].split('impl Drop for VehDis',1)[0]
        self.assertIn('let prev = 1 - self.next;', body)
        self.assertIn('let cur = self.next;', body)
        self.assertIn('img(cur_real.view, self.sampler)', body)
        self.assertRegex(body, r'barrier\(self.ctx, cmd, &\[\]\);\s*if repair\s*\{[^}]+copy\(self.ctx, cmd, out.image, cur_real.image,[^;]+;\s*barrier\(self.ctx, cmd, &\[\]\);')
        self.assertRegex(body, r'cmd_dispatch\)[^;]+;\s*\}\s*barrier\(self.ctx, cmd, &\[\]\);[^;]+copy\(self.ctx, cmd, back.image, cur_real.image,')
    def test_shipped_spirv_output_is_non_readable(self):
        subprocess.run(['spirv-val', '--target-env', 'vulkan1.2', str(P/'vehdis.comp.spv')], check=True)
        asm = subprocess.check_output(['spirv-dis', str(P/'vehdis.comp.spv')], text=True)
        self.assertRegex(asm, r'OpDecorate %uGen NonReadable')
        self.assertRegex(asm, r'OpDecorate %uStock Binding 7')
        self.assertNotRegex(asm, r'\bOpImageRead\b')
        self.assertGreaterEqual(asm.count('OpImageWrite'), 2)

if __name__ == '__main__':
    unittest.main()
