# CLAUDE.md

See AGENTS.md for the engineering rules.

## Public repository: no private details

This repository is public. Never commit:

- machine hostnames or tailnet names
- local folder paths
- user names
- service or LaunchAgent names
- ports of private deployments
- IP addresses
- credentials, keys or tokens
- personal data
- data or numbers from private projects

Use placeholders such as `example-host` and `/path/to`, or environment variables, instead.

Before every commit and push, scan the diff (including commit messages) for these and remove them.

### The privacy check

`.github/privacy/scan.py` looks for home-folder paths, tailnet names, IPv4 addresses and common key or token shapes. The `privacy` workflow runs it on every push and pull request, over the added lines and commit messages, and over the whole tree.

Run the same check locally before each commit, commit message and push:

```
git config core.hooksPath .github/privacy/hooks
```

Scan by hand with `python3 .github/privacy/scan.py --all` (whole tree) or `--range main..HEAD`. A false positive gets a narrow line in `.github/privacy/allowlist.txt`, with a comment saying why. Never put a real private value there.

## The best-practices check

`.github/review/check.py` reviews each push and pull request beside the privacy check (workflow `review`, and the pre-push hook), against rules kept as data in `.github/review/rules.yaml`: Rust (unwrap in library code, unsafe without a `SAFETY:` comment, `allow` without a reason, leftover `dbg!`/`todo!`), Cargo pins, YAML specs (parse errors, duplicate keys, yes/no/on/off), GitHub Actions hardening, change size, tests with code, commit subjects, large files, and the experiments format (E930, E931). It looks only at added lines, so older code never holds a change up. Most rules warn; a rule at level `error` fails the check.

Run it by hand with `python3 .github/review/check.py --range main..HEAD`, or `--all` for a report on the whole tree. Change a rule, its level or its paths in `rules.yaml`; accept one finding on purpose with a `review-ok: <rule-id>` comment on that line or the line above.
