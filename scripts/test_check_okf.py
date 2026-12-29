#!/usr/bin/env python3
"""Regression tests for scripts/check-okf.sh — stdlib unittest only.

Each test executes the REAL script (`bash scripts/check-okf.sh`) via
subprocess, inside an isolated temporary copy:

    tmp/
      scripts/check-okf.sh      copy of the repo script (this is what runs)
      docs/morinet-docs/        stub target tree + okf-base.yaml
      bin/                      the ONLY directory on the child PATH
        bash, python3, dirname  symlinks to the real tools (the script needs
                                dirname for its own `cd "$(dirname "$0")/.."`,
                                python3 for the JSON check, bash for the
                                subprocess lookup and the fakes' env shebang)
        okflint, okforest       fake validators, written per test

The fakes append one tab-separated line per invocation to $OKF_TEST_LOG and
take their behaviour from env vars (exit code, JSON payload), so tests can
assert which commands really ran, with which arguments, in which order.

Expected contract under test:
  - okflint absent from PATH     -> non-zero exit, even when okforest exists
  - okforest absent from PATH    -> non-zero exit, even when okflint exists
  - both present, clean run      -> zero exit
  - okforest JSON with a warning -> non-zero exit (D-04: 0 errors/0 warnings)
  - a failing validator aborts the verification (set -e: nothing else runs)

"""

import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / "scripts" / "check-okf.sh"

CLEAN_JSON = json.dumps({"findings": [], "summary": {"errors": 0, "warnings": 0}})
WARNING_JSON = json.dumps({
    "findings": [{
        "severity": "warning",
        "ruleId": "OKF-MOCK-1",
        "file": "index.md",
        "message": "mock warning finding",
    }],
    "summary": {"errors": 0, "warnings": 1},
})

# Fake validators. They only use bash builtins: the child PATH contains
# nothing but the test bin directory.
OKFLINT_FAKE = r"""#!/usr/bin/env bash
set -u
{
  printf 'okflint'
  for arg in "$@"; do printf '\t%s' "$arg"; done
  printf '\n'
} >> "$OKF_TEST_LOG"
printf '%s\n' "$OKF_TEST_OKFLINT_JSON"
exit "$OKF_TEST_OKFLINT_EXIT"
"""

OKFOREST_FAKE = r"""#!/usr/bin/env bash
set -u
{
  printf 'okforest'
  for arg in "$@"; do printf '\t%s' "$arg"; done
  printf '\n'
} >> "$OKF_TEST_LOG"
printf '%s\n' "$OKF_TEST_OKFOREST_JSON"
exit "$OKF_TEST_OKFOREST_EXIT"
"""


@unittest.skipUnless(os.name == "posix", "requires POSIX (bash, symlinks)")
class CheckOkfScriptTest(unittest.TestCase):
    """Runs the real check-okf.sh in an isolated copy with a fake PATH."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="check-okf-test-"))
        self.addCleanup(shutil.rmtree, str(self.tmp), True)

        # Isolated copy of the script under test + the target tree it uses.
        (self.tmp / "scripts").mkdir()
        shutil.copy2(SCRIPT, self.tmp / "scripts" / "check-okf.sh")
        target = self.tmp / "docs" / "morinet-docs"
        target.mkdir(parents=True)
        (target / "okf-base.yaml").write_text("version: 1\n", encoding="utf-8")

        # Test bin: the only entry on the child PATH. Symlinks provide the
        # real tools the script relies on; the fakes are added per test.
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        for tool in ("bash", "python3", "dirname"):
            real = shutil.which(tool)
            if real is None:
                self.skipTest("required tool not found on PATH: %s" % tool)
            os.symlink(real, self.bin / tool)

        self.log = self.tmp / "calls.log"

        # Hermetic child env: scrubbed copy of os.environ, PATH replaced by
        # the test bin alone, plus the fake validators' control variables.
        env = dict(os.environ)
        for var in ("BASH_ENV", "ENV", "CDPATH", "SHELLOPTS", "BASHOPTS",
                    "GLOBIGNORE"):
            env.pop(var, None)
        for var in [k for k in env if k.startswith("PYTHON")]:
            del env[var]
        env["PATH"] = str(self.bin)
        env["OKF_TEST_LOG"] = str(self.log)
        env["OKF_TEST_OKFLINT_EXIT"] = "0"
        env["OKF_TEST_OKFLINT_JSON"] = "[]"
        env["OKF_TEST_OKFOREST_EXIT"] = "0"
        env["OKF_TEST_OKFOREST_JSON"] = CLEAN_JSON
        self.env = env

    # -- helpers --------------------------------------------------------------

    def install_okflint(self):
        self._write_exe("okflint", OKFLINT_FAKE)

    def install_okforest(self):
        self._write_exe("okforest", OKFOREST_FAKE)

    def _write_exe(self, name, content):
        path = self.bin / name
        path.write_text(content, encoding="utf-8")
        path.chmod(0o755)

    def run_gate(self, extra_env=None):
        """Execute `bash scripts/check-okf.sh` in the isolated copy."""
        env = dict(self.env)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            ["bash", "scripts/check-okf.sh"],
            cwd=str(self.tmp),
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )

    def read_calls(self):
        """Return [(tool, [arg, ...]), ...] in execution order."""
        if not self.log.exists():
            return []
        calls = []
        for line in self.log.read_text(encoding="utf-8").splitlines():
            parts = line.split("\t")
            calls.append((parts[0], parts[1:]))
        return calls

    def called_tools(self):
        return [name for name, _ in self.read_calls()]

    def assertGateFails(self, proc):
        self.assertNotEqual(
            proc.returncode, 0,
            "expected a non-zero exit\nstdout:\n%s\nstderr:\n%s"
            % (proc.stdout, proc.stderr))

    # -- contract tests -------------------------------------------------------

    def test_missing_okflint_fails_even_when_okforest_present(self):
        # okforest is present and succeeds; only okflint is absent from PATH.
        self.install_okforest()
        self.assertGateFails(self.run_gate())

    def test_missing_okforest_fails_even_when_okflint_present(self):
        # okflint is present and succeeds; only okforest is absent from PATH.
        self.install_okflint()
        self.assertGateFails(self.run_gate())

    def test_both_present_clean_run_passes(self):
        self.install_okflint()
        self.install_okforest()
        proc = self.run_gate()
        self.assertEqual(
            proc.returncode, 0,
            "expected a zero exit\nstdout:\n%s\nstderr:\n%s"
            % (proc.stdout, proc.stderr))
        self.assertIn("okf-check: OK", proc.stdout)
        # Proof of execution: both fakes really ran, in order, with the exact
        # arguments the script must pass them.
        self.assertEqual(
            self.read_calls(),
            [
                ("okflint", ["validate", "--json", "--manifest",
                             "docs/morinet-docs/okf-base.yaml",
                             "docs/morinet-docs"]),
                ("okforest", ["validate", "docs/morinet-docs",
                              "--format", "json"]),
            ])

    def test_okforest_json_with_warning_fails(self):
        self.install_okflint()
        self.install_okforest()
        proc = self.run_gate({"OKF_TEST_OKFOREST_JSON": WARNING_JSON})
        self.assertGateFails(proc)
        # Both validators ran: the failure comes from the JSON warning check,
        # not from a missing or crashing validator.
        self.assertEqual(self.called_tools(), ["okflint", "okforest"])
        self.assertIn("warning", (proc.stdout + proc.stderr).lower())

    def test_okflint_warning_with_zero_exit_fails(self):
        self.install_okflint()
        self.install_okforest()
        warning = json.dumps([{"severity": "warning", "code": "L002"}])
        proc = self.run_gate({"OKF_TEST_OKFLINT_JSON": warning})
        self.assertGateFails(proc)
        self.assertEqual(self.called_tools(), ["okflint"])

    def test_okflint_unrecognized_json_fails(self):
        self.install_okflint()
        self.install_okforest()
        proc = self.run_gate({"OKF_TEST_OKFLINT_JSON": '{"unexpected": []}'})
        self.assertGateFails(proc)
        self.assertEqual(self.called_tools(), ["okflint"])

    def test_okforest_unrecognized_json_fails(self):
        self.install_okflint()
        self.install_okforest()
        proc = self.run_gate({"OKF_TEST_OKFOREST_JSON": '{"unexpected": []}'})
        self.assertGateFails(proc)
        self.assertEqual(self.called_tools(), ["okflint", "okforest"])

    def test_okforest_missing_counters_fails(self):
        self.install_okflint()
        self.install_okforest()
        proc = self.run_gate({"OKF_TEST_OKFOREST_JSON": '{"summary": {}}'})
        self.assertGateFails(proc)
        self.assertEqual(self.called_tools(), ["okflint", "okforest"])

    def test_failing_okflint_stops_the_verification(self):
        self.install_okflint()
        self.install_okforest()
        proc = self.run_gate({"OKF_TEST_OKFLINT_EXIT": "1"})
        self.assertGateFails(proc)
        # set -e aborts immediately: okforest must never have been invoked.
        self.assertEqual(self.called_tools(), ["okflint"])
        self.assertNotIn("okf-check: OK", proc.stdout)

    def test_failing_okforest_fails_the_gate(self):
        self.install_okflint()
        self.install_okforest()
        proc = self.run_gate({"OKF_TEST_OKFOREST_EXIT": "1"})
        self.assertGateFails(proc)
        self.assertEqual(self.called_tools(), ["okflint", "okforest"])
        self.assertNotIn("okf-check: OK", proc.stdout)


if __name__ == "__main__":
    unittest.main()
