#!/bin/bash
set -euo pipefail
ikam --store /tmp/store commit /corpus > /dev/null
# search prints a path line per hit, then indented "  N: line" lines
ikam --store /tmp/store search Petri | grep -v '^ ' | sed 's/ (.*)$//' | xargs -n1 basename | sort -u > /app/answer.txt
