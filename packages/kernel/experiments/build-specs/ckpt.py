"""E512: synthetic checkpoint versions (4 x 8 MiB of float32 each).

partial: 5% of the 4 KiB rows re-drawn between versions; finetune: noise of
2e-4 added to every value. `python3 -I ckpt.py OUT` writes
OUT/ckpt-{partial,finetune}/v{0..3}/model.bin (seed 512)."""
import os
import sys

import numpy as np

out = sys.argv[1]
rng = np.random.default_rng(512)
n = 2 * 1024 * 1024
base = rng.standard_normal(n).astype(np.float32) * 0.02
rows = n // 1024
for kind in ("partial", "finetune"):
    w = base.copy()
    for v in range(4):
        d = os.path.join(out, f"ckpt-{kind}", f"v{v}")
        os.makedirs(d, exist_ok=True)
        w.tofile(os.path.join(d, "model.bin"))
        if kind == "partial":
            for r in rng.choice(rows, rows // 20, replace=False):
                w[r * 1024 : (r + 1) * 1024] = rng.standard_normal(1024).astype(np.float32) * 0.02
        else:
            w = (w + rng.standard_normal(n).astype(np.float32) * 2e-4).astype(np.float32)
