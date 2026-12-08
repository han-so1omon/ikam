#!/usr/bin/env python3
"""Best-practices review of a change, beside the privacy scan.

The rules are data in rules.yaml next to this file: each names a kind (how it
is checked, in this file) and its settings (what it looks for, where, how
severe, and the guidance it comes from). Add, tune or switch off a rule there.

  check.py --range BASE..HEAD   review what BASE..HEAD adds (CI, pre-push hook)
  check.py --all                review every tracked file as it is now (a report)
  check.py --rules FILE         use another rule set

Line findings are reported only on added lines in --range mode, so older code
does not hold up a change. Exit status 1 when a rule at level "error" fires;
"warn" findings are reported and never fail the run.
"""
import argparse
import fnmatch
import os
import pathlib
import re
import subprocess
import sys

try:
    import yaml
except ImportError:  # the local hooks run without it; CI installs it
    yaml = None

HERE = pathlib.Path(__file__).resolve().parent


class Change:
    """What is being reviewed: files at the head, the lines added, commit messages."""

    def __init__(self, base=None, head=None):
        self.base, self.head = base, head
        if head:
            diff = git("diff", "--no-color", "--unified=0", "--no-ext-diff",
                       "--diff-filter=d", f"{base}..{head}")
            self.added = added_lines(diff)
            self.removed = sum(1 for l in diff.splitlines()
                               if l.startswith("-") and not l.startswith("---"))
            self.paths = sorted(self.added)
            self.messages = [(s, git("log", "-1", "--format=%B", s))
                             for s in git("rev-list", f"{base}..{head}").split()]
        else:
            self.added, self.removed, self.messages = None, 0, []
            self.paths = [p for p in git("ls-files", "-z").split("\0")
                          if p and pathlib.Path(p).is_file()]
        self._text = {}

    def text(self, path):
        """The file's text at the head, or None when it is binary or gone."""
        if path not in self._text:
            try:
                data = (subprocess.run(["git", "show", f"{self.head}:{path}"],
                                       check=True, capture_output=True).stdout
                        if self.head else pathlib.Path(path).read_bytes())
            except (subprocess.CalledProcessError, OSError):
                data = b"\0"
            self._text[path] = None if b"\0" in data[:8192] else data.decode("utf-8", "replace")
        return self._text[path]

    def size(self, path):
        if self.head:
            out = subprocess.run(["git", "cat-file", "-s", f"{self.head}:{path}"],
                                 capture_output=True, text=True).stdout.strip()
            return int(out) if out.isdigit() else 0
        return pathlib.Path(path).stat().st_size

    def is_added(self, path, n):
        return self.added is None or n in self.added.get(path, set())

    def lines(self, path):
        """(number, text) of the lines under review in a file."""
        text = self.text(path)
        for n, line in enumerate((text or "").splitlines(), 1):
            if self.is_added(path, n):
                yield n, line


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True,
                          text=True, errors="replace").stdout


def added_lines(diff):
    """{path: set of added line numbers at the head} from a --unified=0 diff."""
    out, path = {}, None
    for line in diff.splitlines():
        if line.startswith("+++ "):
            path = line[6:] if line.startswith("+++ b/") else None
        elif line.startswith("@@") and path:
            m = re.search(r"\+(\d+)(?:,(\d+))?", line)
            start, count = int(m.group(1)), int(m.group(2) or 1)
            out.setdefault(path, set()).update(range(start, start + count))
    return out


def matches(path, globs):
    return any(fnmatch.fnmatch(path, g) for g in globs or [])


def in_scope(rule, path):
    return (matches(path, rule.get("paths", ["*"]))
            and not matches(path, rule.get("exclude")))


def test_lines(text, marker):
    """Line numbers inside items marked as test code (a `#[cfg(test)]` module, a
    `#[test]` function): from the marker to the brace that closes its item."""
    inside, lines = set(), text.splitlines()
    i = 0
    while i < len(lines):
        if not re.search(marker, lines[i]):
            i += 1
            continue
        depth, opened, j = 0, False, i
        while j < len(lines):
            inside.add(j + 1)
            depth += lines[j].count("{") - lines[j].count("}")
            opened = opened or "{" in lines[j]
            if (opened and depth <= 0) or (not opened and lines[j].rstrip().endswith(";")):
                break
            j += 1
        i = j + 1
    return inside


# --- kinds: how each kind of rule is checked. Each yields (path, line, note). ---

def check_line(rule, change):
    pattern, unless = re.compile(rule["pattern"]), rule.get("unless")
    above = rule.get("unless_above")
    for path in change.paths:
        if not in_scope(rule, path) or change.text(path) is None:
            continue
        lines = change.text(path).splitlines()
        tests = test_lines(change.text(path), rule["test_marker"]) if rule.get("test_marker") else set()
        for n, line in change.lines(path):
            code = line.strip()
            if n in tests or (rule.get("skip_comments") and code.startswith(("//", "/*", "*", "#"))
                              and not code.startswith("#[") and not code.startswith("#!")):
                continue
            if not pattern.search(line) or (unless and re.search(unless, line)):
                continue
            if above and any(re.search(above["pattern"], l)
                             for l in lines[max(0, n - 1 - above["lines"]):n - 1]):
                continue
            yield path, n, None


def yaml_nodes(node):
    yield node
    if isinstance(node, yaml.MappingNode):
        for k, v in node.value:
            yield from yaml_nodes(k)
            yield from yaml_nodes(v)
    elif isinstance(node, yaml.SequenceNode):
        for v in node.value:
            yield from yaml_nodes(v)


def compose(text):
    """Every document of a YAML text as nodes (keeps lines and duplicate keys)."""
    return [d for d in yaml.compose_all(text, Loader=yaml.SafeLoader) if d is not None]


def check_yaml(rule, change):
    for path in change.paths:
        if not in_scope(rule, path) or change.text(path) is None:
            continue
        try:
            docs = compose(change.text(path))
        except yaml.YAMLError as e:
            if rule["check"] == "parse":
                mark = getattr(e, "problem_mark", None)
                yield path, mark.line + 1 if mark else 1, str(getattr(e, "problem", e))
            continue
        nodes = [n for d in docs for n in yaml_nodes(d)]
        keys = {id(k) for n in nodes if isinstance(n, yaml.MappingNode) for k, _ in n.value}
        for node in nodes:
            line = node.start_mark.line + 1
            if rule["check"] == "duplicate-keys" and isinstance(node, yaml.MappingNode):
                seen = set()
                for k, _ in node.value:
                    if isinstance(k, yaml.ScalarNode) and k.value in seen and change.is_added(path, k.start_mark.line + 1):
                        yield path, k.start_mark.line + 1, f"key {k.value!r} repeats"
                    seen.add(getattr(k, "value", None))
            elif (rule["check"] == "truthy" and isinstance(node, yaml.ScalarNode)
                  and node.style is None and node.tag.endswith(":bool")
                  and node.value not in rule["allowed"] and change.is_added(path, line)
                  and (rule.get("check_keys", True) or id(node) not in keys)):
                yield path, line, f"{node.value!r} reads as a boolean"


def mapping(node):
    return {k.value: v for k, v in node.value} if isinstance(node, yaml.MappingNode) else {}


def scalars(node):
    return [n for n in yaml_nodes(node) if isinstance(n, yaml.ScalarNode)]


def check_workflow(rule, change):
    for path in change.paths:
        if not in_scope(rule, path) or change.text(path) is None:
            continue
        try:
            docs = compose(change.text(path))
        except yaml.YAMLError:
            continue  # the yaml-parse rule reports it
        for doc in docs:
            top = mapping(doc)
            jobs = mapping(top.get("jobs"))
            steps = [s for j in jobs.values() for s in getattr(mapping(j).get("steps"), "value", [])]
            yield from WORKFLOW_CHECKS[rule["check"]](rule, path, top, jobs, steps)


def wf_untrusted_in_run(rule, path, top, jobs, steps):
    exprs = re.compile(r"\$\{\{(.*?)\}\}")
    for step in steps:
        run = mapping(step).get("run")
        for n in scalars(run) if run is not None else []:
            for e in exprs.findall(n.value):
                if re.search(rule["contexts"], e):
                    yield path, n.start_mark.line + 1, e.strip()


def wf_permissions(rule, path, top, jobs, steps):
    if "permissions" in top:
        return
    for name, job in jobs.items():
        if "permissions" not in mapping(job):
            yield path, job.start_mark.line + 1, f"job {name}"


def wf_checkout_credentials(rule, path, top, jobs, steps):
    for step in steps:
        m = mapping(step)
        uses = getattr(m.get("uses"), "value", "")
        if re.match(rule["action"], uses):
            persist = mapping(m.get("with")).get("persist-credentials")
            if getattr(persist, "value", "true") != "false":
                yield path, step.start_mark.line + 1, None


def wf_pr_target_checkout(rule, path, top, jobs, steps):
    on = top.get("on")
    triggers = {n.value for n in scalars(on)} if on is not None else set()
    if not triggers & set(rule["triggers"]):
        return
    for step in steps:
        m = mapping(step)
        ref = getattr(mapping(m.get("with")).get("ref"), "value", "")
        if re.match(rule["action"], getattr(m.get("uses"), "value", "")) and re.search(rule["head_ref"], ref):
            yield path, step.start_mark.line + 1, ref


WORKFLOW_CHECKS = {"untrusted-in-run": wf_untrusted_in_run, "permissions": wf_permissions,
                   "checkout-credentials": wf_checkout_credentials,
                   "pr-target-checkout": wf_pr_target_checkout}


def check_change_size(rule, change):
    if change.added is None:
        return
    added = sum(len(v) for p, v in change.added.items() if not matches(p, rule.get("exclude")))
    if added + change.removed > rule["max_lines"]:
        yield None, None, f"{added} lines added, {change.removed} removed"


def check_tests_with_code(rule, change):
    if change.added is None:
        return
    code = sum(len(v) for p, v in change.added.items() if in_scope(rule, p))
    tested = any(matches(p, rule["tests"]) for p in change.added) or any(
        re.search(rule["test_marker"], l)
        for p in change.added if p.endswith(".rs") for _, l in change.lines(p))
    if code >= rule["min_lines"] and not tested:
        yield None, None, f"{code} lines of code added"


def check_commit_subject(rule, change):
    for sha, message in change.messages:
        subject = message.splitlines()[0] if message else ""
        if len(subject) > rule["max_length"]:
            yield f"commit {sha[:9]}", 1, f"{len(subject)} characters"


def check_file_size(rule, change):
    for path in change.paths:
        if in_scope(rule, path) and change.size(path) > rule["max_bytes"]:
            yield path, None, f"{change.size(path) / 1e6:.1f} MB"


def check_experiments(rule, change):
    """New log entries carry the fields the format asks for, and each has a
    well-formed registry row."""
    if change.added is None or rule["log"] not in change.added:
        return
    log = change.text(rule["log"]).splitlines()
    heads = [i for i, l in enumerate(log) if re.match(rule["heading"], l)]
    rows = {}
    for n, row in enumerate((change.text(rule["registry"]) or "").splitlines(), 1):
        if row and not row.startswith("#"):
            rows[row.split("\t")[0]] = (n, row.split("\t"))
    for k, i in enumerate(heads):
        if not change.is_added(rule["log"], i + 1):
            continue
        ident = re.match(rule["heading"], log[i]).group("id")
        body = "\n".join(log[i + 1:heads[k + 1] if k + 1 < len(heads) else len(log)])
        for alternatives in rule["fields"]:
            if not any(re.search(rf"^- \**{re.escape(a)}\**:", body, re.M) for a in alternatives):
                yield rule["log"], i + 1, f"{ident} has no {' or '.join(alternatives)}"
        if ident not in rows and rule["require_row"]:
            yield rule["log"], i + 1, f"{ident} has no row in {rule['registry']}"
    for ident, (n, cols) in rows.items():
        if change.is_added(rule["registry"], n) and (
                len(cols) != rule["columns"] or cols[3] not in rule["verdicts"]):
            yield rule["registry"], n, f"{ident}: {len(cols)} columns, verdict {cols[3] if len(cols) > 3 else '?'!r}"


KINDS = {"line": check_line, "yaml": check_yaml, "workflow": check_workflow,
         "change-size": check_change_size, "tests-with-code": check_tests_with_code,
         "commit-subject": check_commit_subject, "file-size": check_file_size,
         "experiments": check_experiments}


def suppressed(change, settings, rule_id, path, n):
    """A `review-ok: <rule-id>[, <rule-id>...]` note on the line or the line above."""
    if not path or not n or path.startswith("commit ") or change.text(path) is None:
        return False
    lines = change.text(path).splitlines()
    for l in lines[max(0, n - 2):n]:
        m = re.search(settings["suppress"], l)
        if m and rule_id in re.split(r"[,\s]+", m.group("ids")):
            return True
    return False


def review(rules_doc, change):
    settings, found = rules_doc.get("settings", {}), []
    for rule in rules_doc["rules"]:
        if not rule.get("enabled", True):
            continue
        for path, n, note in KINDS[rule["kind"]](rule, change):
            if not suppressed(change, settings, rule["id"], path, n):
                found.append((rule, path, n, note))
    return found


def report(found):
    out, github = [], os.environ.get("GITHUB_ACTIONS") == "true"
    for rule, path, n, note in found:
        where = f"{path}:{n}" if path and n else (path or "change")
        text = rule["message"] + (f" ({note})" if note else "")
        out.append(f"{where}: {rule['level']}: {rule['id']}: {text}")
        if github:
            kind = "error" if rule["level"] == "error" else "warning"
            loc = f" file={path}" + (f",line={n}" if n else "") if path and not path.startswith("commit ") else ""
            print(f"::{kind}{loc},title={rule['id']}::{text}" if loc else f"::{kind} title={rule['id']}::{text}")
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary and found:
        with open(summary, "a") as f:
            f.write("### Best-practices review\n\n| where | level | rule | finding | guidance |\n|---|---|---|---|---|\n")
            for (rule, *_), line in zip(found, out):
                where, level, rid, text = line.split(": ", 3)
                src = " ".join(f"[{i + 1}]({u})" for i, u in enumerate(rule.get("sources", [])))
                f.write(f"| `{where}` | {level} | {rid} | {text} | {src} |\n")
    if out:
        print("Best-practices review (rules: .github/review/rules.yaml):", file=sys.stderr)
        print("\n".join(out), file=sys.stderr)
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    g = ap.add_mutually_exclusive_group(required=True)
    g.add_argument("--range")
    g.add_argument("--all", action="store_true")
    ap.add_argument("--rules", default=str(HERE / "rules.yaml"))
    a = ap.parse_args(argv)
    if yaml is None:
        print("best-practices review skipped: PyYAML is not installed (pip install pyyaml)", file=sys.stderr)
        return 0
    rules_doc = yaml.safe_load(pathlib.Path(a.rules).read_text())
    base, _, head = (a.range or "").partition("..")
    found = review(rules_doc, Change(base, head or "HEAD") if a.range else Change())
    report(found)
    return 1 if any(r["level"] == "error" for r, *_ in found) else 0


if __name__ == "__main__":
    sys.exit(main())
