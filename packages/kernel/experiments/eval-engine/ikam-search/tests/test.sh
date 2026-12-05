#!/bin/bash
# Gold: a scan of the original bytes (ikam's own gate: search equals a scan).
mkdir -p /logs/verifier
grep -rli 'petri' /corpus | xargs -n1 basename | sort -u > /tmp/gold.txt
touch /app/answer.txt
sort -u /app/answer.txt > /tmp/got.txt
gold=$(wc -l < /tmp/gold.txt); got=$(wc -l < /tmp/got.txt)
hit=$(comm -12 /tmp/gold.txt /tmp/got.txt | wc -l)
awk -v h="$hit" -v g="$gold" -v n="$got" 'BEGIN{r=(g>0)?h/g:0; p=(n>0)?h/n:0; f=(r+p>0)?2*r*p/(r+p):0;
  printf "{\"recall\": %.4f, \"precision\": %.4f, \"f1\": %.4f, \"gold\": %d, \"answered\": %d}\n", r, p, f, g, n}' > /logs/verifier/reward.json
cat /logs/verifier/reward.json
