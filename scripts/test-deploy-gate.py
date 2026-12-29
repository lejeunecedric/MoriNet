#!/usr/bin/env python3
"""Check that the disabled deploy workflow opens with a failing Safety gate.

Uses PyYAML (installed by the pinned okflint dependency) and the stdlib:

* the very first entry under ``jobs.deploy.steps`` of
  ``.github/workflows/deploy.yml`` is named exactly ``Safety gate``;
* the raw text of that first step matches the expected Safety gate step
  exactly — only extra blank lines or comment lines are tolerated — so no
  ``if:``, ``continue-on-error:`` or ``env:`` key, and no conditional or
  altered shell command, can slip into the gate;
* that step holds a ``run: |`` block whose shell command is really
  extractable (strict, indent-anchored regexes) and directly executable,
  i.e. free of unrendered ``${{ ... }}`` expressions;
* no extra jobs, custom shell defaults, container or service can run before
  the gate; later conditions and continue-on-error settings are rejected;
* run locally through ``subprocess`` + ``bash``, that command exits non-zero.

Being the first step, the gate runs before any other step and before
anything touching secrets, network or SSH.

The test FAILS while any of these holds: gate absent or not first,
first-step text differing from the expected gate beyond blank/comment
lines, workflow/section/step unparseable (incomprehensible), empty
command, ``${{ ... }}`` present, or command exiting zero. The extracted command
is executed for real: never run this against a workflow whose gate has side
effects. The GitHub workflow must remain disabled until the full deployment
procedure is implemented and independently validated.

Usage: ``python3 scripts/test-deploy-gate.py``.
"""

import re
import subprocess
import sys
import tempfile
import unittest
import unittest.mock
from pathlib import Path

import yaml
from yaml.tokens import AliasToken, AnchorToken, TagToken

ROOT = Path(__file__).resolve().parent.parent
WORKFLOW = ROOT / ".github" / "workflows" / "deploy.yml"

GATE_NAME = "Safety gate"

# Strict indentation of this workflow: step items at 6 spaces, step keys
# at 8 spaces, `run: |` content indented below the `run` key.
RUN_KEY_INDENT = 8

# Exact expected text of the Safety gate step, line by line. The raw text
# of the first step is compared against this after dropping blank lines
# and comment lines (the only tolerated differences), so any added step
# key (``if:``, ``continue-on-error:``, ``env:``, ...) or any added,
# removed or altered shell command line makes the test fail.
EXPECTED_GATE_STEP_LINES = [
    '      - name: Safety gate',
    '        run: |',
    '          echo "::error::Automated deployment is disabled until safety controls are verified."',
    '          exit 1',
]


def significant_lines(block):
    """Keep only significant lines: drop blank and comment lines.

    Remaining lines are kept verbatim (right-trimmed), indentation
    included, so any structural or command change is detected.
    """
    lines = []
    for line in block.split("\n"):
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        lines.append(line.rstrip())
    return lines


class GateParseError(AssertionError):
    """The workflow cannot be parsed the strict way this test demands."""


class UniqueKeyLoader(yaml.BaseLoader):
    """Reject duplicate YAML keys instead of silently choosing one."""

    def construct_mapping(self, node, deep=False):
        result = {}
        for key_node, value_node in node.value:
            key = self.construct_object(key_node, deep=deep)
            if not isinstance(key, str) or key in result:
                raise GateParseError("non-scalar or duplicate YAML key")
            result[key] = self.construct_object(value_node, deep=deep)
        return result


def parsed_workflow(text):
    try:
        if any(isinstance(t, (AliasToken, AnchorToken, TagToken)) for t in yaml.scan(text)):
            raise GateParseError("YAML aliases, anchors and explicit tags are not supported")
        return yaml.load(text, Loader=UniqueKeyLoader)
    except yaml.YAMLError as exc:
        raise GateParseError("invalid workflow YAML") from exc


def _find(pattern, text, start=0):
    match = re.compile(pattern, re.M).search(text, start)
    if match is None:
        raise GateParseError("required pattern not found: %r" % pattern)
    return match


def first_deploy_step_block(text):
    """Return the raw text of the first entry under jobs.deploy.steps."""
    jobs = _find(r"^jobs:[ \t]*$", text)
    deploy = _find(r"^  deploy:[ \t]*$", text, jobs.end())
    steps = _find(r"^    steps:[ \t]*$", text, deploy.end())
    next_job = re.compile(r"^  \S", re.M).search(text, deploy.end())
    if next_job is not None and steps.start() > next_job.start():
        raise GateParseError("`jobs.deploy` has no `steps:` section of its own")
    first = _find(r"^      -(?:[ \t]|$)", text, steps.end())
    end = re.compile(r"^(?:      -|    \S|  \S|\S)", re.M).search(text, first.end())
    stop = end.start() if end is not None else len(text)
    return text[first.start():stop]


def step_name(block):
    match = re.search(
        r"^(?:      -[ \t]*|        )name:[ \t]*(.+?)[ \t]*$", block, re.M
    )
    if match is None:
        raise GateParseError("first step has no `name:` key at the expected indent")
    return match.group(1).strip().strip("\"'")


def step_run_command(block):
    match = re.search(r"^        run:[ \t]*\|[ \t]*$", block, re.M)
    if match is None:
        raise GateParseError("first step has no `run: |` block at the expected indent")
    lines = block[match.end():].split("\n")[1:]
    content = []
    for line in lines:
        if not line.strip():
            content.append("")
            continue
        indent = len(line) - len(line.lstrip(" "))
        if indent <= RUN_KEY_INDENT:
            break
        content.append(line)
    indents = [len(line) - len(line.lstrip(" ")) for line in content if line.strip()]
    if not indents:
        raise GateParseError("`run: |` block contains no shell command")
    dedent = min(indents)
    command = "\n".join(line[dedent:] if line.strip() else "" for line in content)
    return command.strip("\n")


class TestDeploySafetyGate(unittest.TestCase):
    """The deploy workflow must start with a Safety gate that fails."""

    maxDiff = None

    def _gate_command(self):
        if not WORKFLOW.is_file():
            self.fail("workflow file not found: %s" % WORKFLOW)
        text = WORKFLOW.read_text(encoding="utf-8").replace("\r\n", "\n")
        document = parsed_workflow(text)
        self.assertIsInstance(document, dict)
        self.assertNotIn("defaults", document, "workflow shell defaults are not allowed")
        self.assertNotIn("env", document, "workflow environment may execute before the gate")
        jobs = document.get("jobs")
        self.assertIsInstance(jobs, dict)
        self.assertEqual({"deploy"}, set(jobs), "no ungated jobs are allowed")
        job = jobs["deploy"]
        self.assertIsInstance(job, dict)
        for key in ("defaults", "continue-on-error", "if", "container", "services"):
            self.assertNotIn(key, job, "job gate bypass key: " + key)
        self.assertEqual("ubuntu-latest", job.get("runs-on"), "unexpected runner")
        self.assertEqual({
            "TARGET": "x86_64-unknown-linux-gnu",
            "GH_TOKEN": "${{ github.token }}",
            "REPO": "${{ github.repository }}",
        }, job.get("env"), "job environment must match the reviewed allowlist")
        steps = job.get("steps")
        self.assertIsInstance(steps, list)
        self.assertTrue(steps)
        self.assertEqual({"name", "run"}, set(steps[0]))
        self.assertEqual(GATE_NAME, steps[0]["name"])
        for step in steps:
            self.assertIsInstance(step, dict)
            self.assertNotIn("if", step, "conditional steps can bypass the gate")
            self.assertNotIn("continue-on-error", step, "steps must not ignore gate failure")
        self.assertNotRegex(
            text, r"(?m)^ {8}if\s*:",
            "later step conditions can override the failed gate",
        )
        self.assertNotRegex(
            text, r"(?m)^ {4,8}continue-on-error\s*:",
            "continue-on-error can bypass the failed gate",
        )
        block = first_deploy_step_block(text)
        self.assertEqual(EXPECTED_GATE_STEP_LINES, significant_lines(block),
                         "the first step must be the exact unconditional safety gate")
        name = step_name(block)
        self.assertEqual(
            GATE_NAME,
            name,
            "first step under jobs.deploy.steps must be the Safety gate, "
            "ahead of any other step / secrets / network / SSH",
        )
        command = step_run_command(block)
        if not command.strip():
            self.fail("Safety gate `run: |` command is empty")
        if "${{" in command:
            self.fail(
                "Safety gate command contains an unrendered ${{ ... }} "
                "expression: not directly executable, counts as incomprehensible"
            )
        return command

    def test_first_deploy_step_is_safety_gate_with_run_block(self):
        self._gate_command()

    def test_later_always_cannot_bypass_gate(self):
        text = WORKFLOW.read_text(encoding="utf-8")
        needle = "      - name: Verify deploy secrets are configured"
        self.assertEqual(text.count(needle), 1)
        mutated = text.replace(needle, needle + "\n        if: ${{ always() }}", 1)
        with tempfile.TemporaryDirectory() as tmp:
            workflow = Path(tmp) / "deploy.yml"
            workflow.write_text(mutated, encoding="utf-8")
            with unittest.mock.patch.object(sys.modules[__name__], "WORKFLOW", workflow):
                with self.assertRaises(AssertionError):
                    self._gate_command()

    def test_gate_mutations_are_rejected(self):
        text = WORKFLOW.read_text(encoding="utf-8")
        step = "      - name: Verify deploy secrets are configured"
        job = "  deploy:\n"
        gate = "      - name: Safety gate"
        self.assertEqual(text.count(step), 1)
        self.assertEqual(text.count(job), 1)
        self.assertEqual(text.count(gate), 1)
        mutations = [
            text.replace(step, step + "\n        if: ${{ failure() }}", 1),
            text.replace(job, job + "    continue-on-error: true\n", 1),
            text.replace(gate, "      - name: Unsafe earlier step\n        run: echo unsafe\n" + gate, 1),
            text.replace(step, "      - if: ${{ always() }}\n        name: Verify deploy secrets are configured", 1),
            text.replace(step, step + "\n        'if': ${{ always() }}", 1),
            text.replace(step, "      - {name: Unsafe, if: '${{ always() }}', run: 'echo unsafe'}", 1),
            text + "  bypass:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo unsafe\n",
            text.replace("  deploy:\n", "  deploy:\n    defaults:\n      run:\n        shell: /bin/true {0}\n", 1),
            text.replace("  deploy:\n", "  deploy:\n    runs-on: ubuntu-latest\n", 1),
            text.replace(job, job + "    container: example/image\n", 1),
            text.replace(job, job + "    services:\n      extra:\n        image: example/image\n", 1),
            text.replace("    runs-on: ubuntu-latest", "    runs-on: self-hosted", 1),
            text.replace("jobs:\n", "env:\n  BASH_ENV: /tmp/untrusted\njobs:\n", 1),
            text.replace("    env:\n", "    env:\n      BASH_ENV: /tmp/untrusted\n", 1),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            workflow = Path(tmp) / "deploy.yml"
            for idx, mutated in enumerate(mutations):
                with self.subTest(mutation=idx):
                    workflow.write_text(mutated, encoding="utf-8")
                    with unittest.mock.patch.object(sys.modules[__name__], "WORKFLOW", workflow):
                        with self.assertRaises(AssertionError):
                            self._gate_command()

    def test_safety_gate_command_exits_nonzero(self):
        command = self._gate_command()
        try:
            proc = subprocess.run(
                ["bash", "-c", command],
                cwd=str(ROOT),
                capture_output=True,
                text=True,
                timeout=120,
                env={"PATH": "/usr/bin:/bin", "HOME": "/nonexistent"},
            )
        except FileNotFoundError:
            self.fail("`bash` executable not found")
        except subprocess.TimeoutExpired:
            self.fail("Safety gate command timed out after 120s")
        self.assertNotEqual(
            0,
            proc.returncode,
            "Safety gate command succeeded (exit 0); it must fail non-zero.\n"
            "--- command ---\n%s\n--- stdout ---\n%s\n--- stderr ---\n%s"
            % (command, proc.stdout, proc.stderr),
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
