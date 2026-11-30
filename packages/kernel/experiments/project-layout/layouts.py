"""E550/E551: ingest each top-level folder of a layout as its own store
(`ikam ingest`, which repacks, fscks and reads every file back), and sum
the stored bytes.

    python3 -I layouts.py IKAM STORES_DIR LAYOUT_DIR [LAYOUT_DIR ...]

Prints one JSON line per layout: stores, files, input bytes (distinct per
store, summed), stored bytes (every object of every store), times."""
import json, os, re, shutil, subprocess, sys, time

ikam, stores = sys.argv[1], sys.argv[2]
for layout in sys.argv[3:]:
    name = os.path.basename(layout.rstrip("/"))
    tot = {"stores": 0, "files": 0, "input_bytes": 0, "stored_bytes": 0,
           "ingest_ms": 0, "repack_ms": 0, "fsck_failures": 0, "mismatched": 0}
    per = []
    t = time.time()
    for sub in sorted(os.listdir(layout)):
        src = os.path.join(layout, sub)
        if not os.path.isdir(src):
            continue
        store = os.path.join(stores, name, sub)
        shutil.rmtree(store, ignore_errors=True)
        os.makedirs(store)
        out = subprocess.run([ikam, "--store", store, "ingest", src, "-m", sub],
                             capture_output=True, text=True)
        if out.returncode != 0:
            sys.exit(f"{src}: {out.stderr[-2000:]}")
        kv = dict(re.findall(r"(\w+)=(\S+)", out.stdout.splitlines()[-1]))
        tot["stores"] += 1
        for k in ("files", "input_bytes", "stored_bytes", "ingest_ms", "repack_ms",
                  "fsck_failures", "mismatched"):
            tot[k] += int(kv[k])
        per.append((sub, int(kv["stored_bytes"])))
    tot["wall_s"] = round(time.time() - t, 1)
    tot["layout"] = name
    tot["largest"] = sorted(per, key=lambda x: -x[1])[:3]
    print(json.dumps(tot), flush=True)
