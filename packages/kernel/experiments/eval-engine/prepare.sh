#!/bin/bash
# E660: fill the task's build context: the ikam binary and a corpus of this
# repository's own notes (public). Neither is committed.
#   experiments/eval-engine/prepare.sh IKAM_BIN
# Run from packages/kernel. The binary must run on the image's libc
# (ubuntu:24.04, glibc 2.39): build it on a machine with that glibc or older.
set -euo pipefail
bin=${1:?usage: prepare.sh IKAM_BIN}
task=experiments/eval-engine/ikam-search/environment
rm -rf "$task/corpus" && mkdir -p "$task/corpus"
cp ../../docs/research/*.md ../../docs/plans/*.md "$task/corpus/"
cp "$bin" "$task/ikam"
echo "$(ls "$task/corpus" | wc -l) notes, $(grep -rli petri "$task/corpus" | wc -l) mention Petri"
