#!/usr/bin/env python3
"""E660: each Harbor trial's phase times and rewards, from a job directory.

    python3 -I harbor_times.py JOBS_DIR/JOB_NAME

Prints one JSON line a trial: environment setup, agent, verifier, the rest
(after the verifier: collecting artifacts and stopping the environment) and
the total, in seconds, with the verifier's rewards.
"""
import glob, json, os, sys
from datetime import datetime


def t(x):
    return datetime.fromisoformat(x.replace("Z", "+00:00"))


for f in sorted(glob.glob(os.path.join(sys.argv[1], "*", "result.json"))):
    r = json.load(open(f))
    ph = {k: (t(r[k]["finished_at"]) - t(r[k]["started_at"])).total_seconds()
          for k in ("environment_setup", "agent_execution", "verifier")
          if isinstance(r.get(k), dict) and r[k].get("started_at")}
    total = (t(r["finished_at"]) - t(r["started_at"])).total_seconds()
    end = t(r["verifier"]["finished_at"]) if r.get("verifier") else None
    rest = (t(r["finished_at"]) - end).total_seconds() if end else None
    print(json.dumps({"trial": r.get("trial_name"), **{k: round(v, 2) for k, v in ph.items()},
                      "after_verifier": round(rest, 2) if rest is not None else None,
                      "total": round(total, 2), "rewards": (r.get("verifier_result") or {}).get("rewards")}))
