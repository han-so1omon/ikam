"""Tests for check.py: python3 -m unittest discover -s .github/review"""
import contextlib
import io
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import check  # noqa: E402

RULES = check.yaml.safe_load((check.HERE / "rules.yaml").read_text())


class Repo:
    """A throwaway git repository with a base commit and a head commit."""

    def __init__(self, base_files, head_files, subject="Add a change"):
        self.dir = tempfile.TemporaryDirectory()
        self.cwd = os.getcwd()
        os.chdir(self.dir.name)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.email", "test@example.com")
        self.git("config", "user.name", "test")
        self.base = self.commit(base_files, "Base")
        self.head = self.commit(head_files, subject)

    def git(self, *args):
        return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout.strip()

    def commit(self, files, message):
        for path, text in files.items():
            p = pathlib.Path(path)
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(text)
        self.git("add", "-A")
        self.git("commit", "-q", "--allow-empty", "-m", message)
        return self.git("rev-parse", "HEAD")

    def review(self, rule_ids=None):
        doc = dict(RULES, rules=[r for r in RULES["rules"] if rule_ids is None or r["id"] in rule_ids])
        return [(r["id"], p, n) for r, p, n, _ in check.review(doc, check.Change(self.base, self.head))]

    def close(self):
        os.chdir(self.cwd)
        self.dir.cleanup()


@contextlib.contextmanager
def repo(base, head, **kw):
    r = Repo(base, head, **kw)
    try:
        yield r
    finally:
        r.close()


LIB = "packages/kernel/src/lib.rs"


class RuleSet(unittest.TestCase):
    def test_every_rule_is_well_formed(self):
        ids = [r["id"] for r in RULES["rules"]]
        self.assertEqual(len(ids), len(set(ids)))
        for r in RULES["rules"]:
            self.assertIn(r["kind"], check.KINDS, r["id"])
            self.assertIn(r["level"], ("warn", "error"), r["id"])
            self.assertTrue(r.get("sources"), f"{r['id']} names no source")
            if r["kind"] == "workflow":
                self.assertIn(r["check"], check.WORKFLOW_CHECKS, r["id"])


class LineRules(unittest.TestCase):
    def test_only_added_library_lines_outside_tests_and_comments(self):
        old = "fn a() { x.unwrap(); }\n"
        new = old + ("fn b() { y.unwrap(); }\n"
                     "// z.unwrap() in a comment\n"
                     "#[cfg(test)]\nmod tests {\n    fn t() { w.unwrap(); }\n}\n"
                     "fn c() { v.unwrap(); } // review-ok: rust-unwrap\n")
        with repo({LIB: old}, {LIB: new}) as r:
            self.assertEqual(r.review({"rust-unwrap"}), [("rust-unwrap", LIB, 2)])

    def test_unsafe_needs_a_safety_comment_nearby(self):
        new = ("fn a() {\n    // SAFETY: the pointer is valid.\n    unsafe { f() };\n}\n"
               "fn b() {\n    unsafe { g() };\n}\n")
        with repo({LIB: ""}, {LIB: new}) as r:
            self.assertEqual(r.review({"rust-unsafe-without-safety"}),
                             [("rust-unsafe-without-safety", LIB, 6)])

    def test_allow_needs_a_reason(self):
        new = '#[allow(dead_code)]\nfn a() {}\n#[allow(dead_code, reason = "kept for E1")]\nfn b() {}\n'
        with repo({LIB: ""}, {LIB: new}) as r:
            self.assertEqual(r.review({"rust-allow-without-reason"}), [("rust-allow-without-reason", LIB, 1)])

    def test_cargo_git_dependencies_are_pinned(self):
        toml = ('[dependencies]\n'
                'a = { git = "https://example.com/a" }\n'
                'b = { git = "https://example.com/b", rev = "abc123" }\n'
                'c = "*"\n')
        with repo({"Cargo.toml": ""}, {"packages/x/Cargo.toml": toml}) as r:
            got = r.review({"cargo-git-dependency-unpinned", "cargo-wildcard-version"})
        self.assertEqual(got, [("cargo-git-dependency-unpinned", "packages/x/Cargo.toml", 2),
                               ("cargo-wildcard-version", "packages/x/Cargo.toml", 4)])


class YamlRules(unittest.TestCase):
    def test_a_duplicate_key_and_a_parse_error_fail(self):
        head = {"specs/a.yaml": "name: a\nsteps: 3\nname: b\n", "specs/b.yaml": "a: [1, 2\n"}
        with repo({"README": ""}, head) as r:
            got = r.review({"yaml-parse", "yaml-duplicate-key"})
        self.assertIn(("yaml-duplicate-key", "specs/a.yaml", 3), got)
        self.assertEqual([g[:2] for g in got if g[0] == "yaml-parse"], [("yaml-parse", "specs/b.yaml")])

    def test_truthy_values_but_not_keys(self):
        head = {"specs/a.yaml": "on: push\nframes: off\nquoted: 'off'\nflag: true\n"}
        with repo({"README": ""}, head) as r:
            self.assertEqual(r.review({"yaml-truthy"}), [("yaml-truthy", "specs/a.yaml", 2)])


WORKFLOW = """on:
  pull_request_target:
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          ref: ${{ github.event.pull_request.head.sha }}
      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262 # v4.4.0
        with:
          persist-credentials: false
      - env:
          TITLE: ${{ github.event.pull_request.title }}
        run: echo "$TITLE"
      - run: echo "${{ github.event.pull_request.title }}"
"""


class WorkflowRules(unittest.TestCase):
    def test_workflow_checks(self):
        path = ".github/workflows/ci.yml"
        with repo({"README": ""}, {path: WORKFLOW}) as r:
            got = r.review({"actions-untrusted-in-run", "actions-pr-target-checkout", "actions-unpinned",
                            "actions-permissions", "actions-checkout-credentials"})
        self.assertEqual(sorted(got), sorted([
            ("actions-untrusted-in-run", path, 16),
            ("actions-pr-target-checkout", path, 7),
            ("actions-unpinned", path, 7),
            ("actions-permissions", path, 5),
            ("actions-checkout-credentials", path, 7),
        ]))

    def test_an_error_fails_the_run_and_a_warning_does_not(self):
        path = ".github/workflows/ci.yml"
        with repo({"README": ""}, {path: WORKFLOW}) as r:
            with contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(check.main(["--range", f"{r.base}..{r.head}"]), 1)
        with repo({"README": ""}, {LIB: "fn a() { x.unwrap(); }\n"}) as r:
            with contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(check.main(["--range", f"{r.base}..{r.head}"]), 0)


class ChangeRules(unittest.TestCase):
    def test_size_tests_and_subject(self):
        code = "".join(f"fn f{i}() {{}}\n" for i in range(1100))
        with repo({"README": ""}, {LIB: code}, subject="x" * 80) as r:
            got = {g[0] for g in r.review({"review-change-size", "review-tests-with-code", "review-commit-subject"})}
        self.assertEqual(got, {"review-change-size", "review-tests-with-code", "review-commit-subject"})

    def test_tests_in_the_change_satisfy_the_rule(self):
        code = "".join(f"fn f{i}() {{}}\n" for i in range(50)) + "#[cfg(test)]\nmod t { #[test] fn a() {} }\n"
        with repo({"README": ""}, {LIB: code}) as r:
            self.assertEqual(r.review({"review-tests-with-code"}), [])


LOG = "docs/experiments/log.md"
REG = "docs/experiments/registry.tsv"
ROW = "E001\tok\tcapability\tkept\tmain\tprocess\treview\tno\tnote\n"


class ExperimentRules(unittest.TestCase):
    def test_new_entries_need_their_fields_and_a_registry_row(self):
        base = {LOG: "# Log\n", REG: "# id\n"}
        head = {LOG: "# Log\n### E001 ok\n- Branch / parent: b / E000\n- Question: q?\n- Verdict: kept\n"
                     "### E002 missing\n- Branch / parent: b / E001\n- Change: c\n",
                REG: "# id\n" + ROW + "E003\tbad\tcapability\tmaybe\tmain\n"}
        with repo(base, head) as r:
            got = r.review({"experiments-entry"})
        self.assertEqual(got, [("experiments-entry", LOG, 6), ("experiments-entry", LOG, 6),
                               ("experiments-entry", LOG, 6), ("experiments-entry", REG, 3)])


class WholeTree(unittest.TestCase):
    def test_all_reads_the_working_tree(self):
        with repo({"README": ""}, {LIB: "fn a() { x.unwrap(); }\n"}) as r:
            found = check.review(RULES, check.Change())
            self.assertEqual([(f[0]["id"], f[1], f[2]) for f in found], [("rust-unwrap", LIB, 1)])


if __name__ == "__main__":
    unittest.main()
