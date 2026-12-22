"""E955: what sealed secrets cost. One store with N synthetic secrets of 32
random bytes each; times are medians of R runs of the whole command,
process start included, so they are what a person or a supervisor waits:

  put        `ikam secret put NAME` (seal, one config commit)
  check      `ikam secret check` (open all N)
  rekey      `ikam secret rekey` (open and seal all N, one commit), after a
             second recipient is added
  run_plain  `sh -c true` started directly (the floor)
  run_env    `ikam secret exec --env V=s0 -- sh -c true` (open one, mask)
  run_file   the same with --file
  run_broker the same through a running `ikam secret serve`
  node_bytes the length of one sealed node's text (`config get secret s0`)

Synthetic values only.
  python3 -I cost_probe.py IKAM_BIN WORK [N] [R]"""
import json, os, secrets as rnd, shutil, statistics, subprocess, sys, time

binary, work = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
N = int(sys.argv[3]) if len(sys.argv) > 3 else 100
R = int(sys.argv[4]) if len(sys.argv) > 4 else 15


def ikam(store, *args, **kw):
    return subprocess.run([binary, "--store", store] + list(args), capture_output=True, check=True, **kw)


def timed(cmd, **kw):
    t = time.perf_counter()
    subprocess.run(cmd, capture_output=True, check=True, **kw)
    return (time.perf_counter() - t) * 1000


def median(cmd, **kw):
    return round(statistics.median(timed(cmd, **kw) for _ in range(R)), 2)


shutil.rmtree(work, ignore_errors=True)
os.makedirs(work)
store = os.path.join(work, "store")
ikam(store, "fsck")
rec = subprocess.run([binary, "secret", "keygen", os.path.join(work, "id.txt")],
                     capture_output=True, check=True).stdout.decode().strip()
spec = os.path.join(work, "s.yaml")


def settings(recipients):
    open(spec, "w").write('apiVersion: ikam/v1\nkind: Build\nspec:\n  secrets.recipients: "%s"\n'
                          '  secrets.identity.file: "%s"\n' % (recipients, os.path.join(work, "id.txt")))
    ikam(store, "config", "put", "secrets", "default", spec)


settings(rec)
puts = []
for i in range(N):
    v = rnd.token_bytes(32).hex()[:32].encode()
    puts.append(timed([binary, "--store", store, "secret", "put", "s%d" % i], input=v))
node = ikam(store, "config", "get", "secret", "s0").stdout
check = median([binary, "--store", store, "secret", "check"])
other = subprocess.run([binary, "secret", "keygen", os.path.join(work, "id2.txt")],
                       capture_output=True, check=True).stdout.decode().strip()
settings(rec + "," + other)
rekey = round(timed([binary, "--store", store, "secret", "rekey"]), 2)
plain = median(["sh", "-c", "true"])
env = median([binary, "--store", store, "secret", "exec", "--env", "V=s0", "--", "sh", "-c", "true"])
fil = median([binary, "--store", store, "secret", "exec", "--file", "V=s0", "--", "sh", "-c", "true"])
os.makedirs(os.path.join(work, "run"), mode=0o700)
sock = os.path.join(work, "run", "s.sock")
broker = subprocess.Popen([binary, "--store", store, "secret", "serve", "--socket", sock],
                          stderr=subprocess.DEVNULL)
time.sleep(0.3)
brk = median([binary, "--store", store, "secret", "exec", "--env", "V=s0", "--broker", sock,
              "--", "sh", "-c", "true"])
broker.terminate()
broker.wait()
print(json.dumps({
    "secrets": N, "runs": R,
    "put_ms_median": round(statistics.median(puts), 2),
    "check_all_ms": check, "rekey_all_ms": rekey,
    "run_plain_ms": plain, "run_env_ms": env, "run_file_ms": fil, "run_broker_ms": brk,
    "node_bytes": len(node),
}))
