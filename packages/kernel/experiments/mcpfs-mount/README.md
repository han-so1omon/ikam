# E863: `ikam mcp` mounted through mcpfs, next to ikam's own WebDAV mount

`mount_check.py` (standard library) ingests a folder into a new store, then on
separate copies of that store: calls every read tool of `ikam mcp --skills`
directly over JSON-RPC; mounts the same server with OpenAI's mcpfs
(`mcpfs-fusefs mount stdio:// MNT -- ikam --store COPY mcp --skills`) and
runs the same calls as `MNT/tools/NAME '{json}'`, comparing output byte for
byte; and, with `--dav`, mounts `ikam live`'s `/dav/` with davfs2, reads every
file back and writes one through it. It prints one JSON line.

Needs Linux, FUSE 3 (`fusermount3`), davfs2 for `--dav` (run as root), a
release build of `ikam`, and mcpfs built at the commit the log names:

```sh
cargo build --release --bin ikam                      # in packages/kernel
git clone https://github.com/openai/mcpfs /path/to/mcpfs
git -C /path/to/mcpfs checkout 48b359f
(cd /path/to/mcpfs && cargo build --workspace --locked --release)

# the business cases, without PNGs or _ folders
mkdir -p /path/to/cases
(cd tests/fixtures/cases && find . -type f ! -name '*.png' ! -path './_*' | tar -cf - -T -) \
  | tar -xf - -C /path/to/cases
python3 -I packages/kernel/experiments/mcpfs-mount/mount_check.py \
  packages/kernel/target/release/ikam /path/to/mcpfs/target/release/mcpfs-fusefs \
  /path/to/work-cases /path/to/cases --dav

# this repository's own tree
mkdir -p /path/to/repo && git archive HEAD | tar -xf - -C /path/to/repo
python3 -I packages/kernel/experiments/mcpfs-mount/mount_check.py \
  packages/kernel/target/release/ikam /path/to/mcpfs/target/release/mcpfs-fusefs \
  /path/to/work-repo /path/to/repo --dav
```

`--reuse` keeps a store an earlier run left in the work folder (the
repository's ingest takes minutes); `--reps N` sets how many times each call
runs (5).

`dav_stub.py PORT` is a WebDAV responder with one folder and one file. E863
mounted it with davfs2 to see whether davfs2 could list any directory on the
machine (it could not: `getdents64` returned EINVAL, as for ikam's `/dav/`):

```sh
python3 -I packages/kernel/experiments/mcpfs-mount/dav_stub.py PORT &
mount -t davfs http://127.0.0.1:PORT/ /path/to/mnt    # answer the prompts with Enter
ls /path/to/mnt; cat /path/to/mnt/a.txt
```
