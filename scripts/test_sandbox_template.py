"""Offline checks for the sandbox template image build and its workflow.

Nothing here builds an image, reaches a registry or needs Docker: the one
script that is executed is the workflow's build step, with a stand-in for
`docker` that only records how it was called.
"""
import json
import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORKFLOW = ROOT / ".github/workflows/sandbox-template.yml"
RELEASE = ROOT / ".github/workflows/release.yml"
CONTEXT = ROOT / "packaging/sandbox-playwright"
DIGEST = "sha256:" + "a" * 64
USES = re.compile(r"^\s*(?:- )?uses:\s*(\S+)(.*)$")
PINNED = re.compile(r"^[\w.-]+/[\w.-]+(?:/[\w./-]+)?@[0-9a-f]{40}$")


def uses(text):
    return [match.groups() for match in map(USES.match, text.splitlines()) if match]


def top_level(text, key):
    """The lines of one top-level mapping, without the key's own line."""
    lines = text.splitlines()
    start = [n for n, line in enumerate(lines) if re.match(rf"^['\"]?{key}['\"]?\s*:", line)]
    assert len(start) == 1, f"expected one top-level {key}"
    assert lines[start[0]].split(":", 1)[1].strip() == "", f"{key} must be a block"
    body = []
    for line in lines[start[0] + 1:]:
        if line and not line[0].isspace() and not line.startswith("#"):
            break
        body.append(line)
    return body


def keys(block, indent):
    return [line.strip().split(":")[0] for line in block
            if re.match(rf"^ {{{indent}}}[^\s#-]", line)]


def run_scripts(text):
    """Every `run: |` script, keyed by the name of its step."""
    scripts, name, lines = {}, None, text.splitlines()
    for n, line in enumerate(lines):
        named = re.match(r"^\s*- name:\s*(.+)$", line)
        if named:
            name = named.group(1)
        if re.match(r"^\s*run:\s*\S", line):
            assert line.strip() == "run: |", f"unexpected run form: {line.strip()}"
            indent = len(line) - len(line.lstrip()) + 2
            body = []
            for following in lines[n + 1:]:
                if following.strip() and len(following) - len(following.lstrip()) < indent:
                    break
                body.append(following[indent:])
            scripts[name] = "\n".join(body) + "\n"
    return scripts


class WorkflowTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = WORKFLOW.read_text()
        cls.scripts = run_scripts(cls.text)

    def test_only_a_person_starts_it(self):
        self.assertEqual(keys(top_level(self.text, "on"), 2), ["workflow_dispatch"])
        for trigger in ("push", "pull_request", "pull_request_target", "schedule", "release",
                        "workflow_run", "workflow_call", "repository_dispatch", "create",
                        "registry_package", "merge_group", "tags", "cron"):
            self.assertIsNone(re.search(rf"^\s*-?\s*{trigger}\s*:", self.text, re.M), trigger)

    def test_every_action_is_pinned_as_the_release_pins_it(self):
        release = set(uses(RELEASE.read_text()))
        found = uses(self.text)
        self.assertGreaterEqual(len(found), 5)
        for action, comment in found:
            self.assertRegex(action, PINNED)
            self.assertIn((action, comment), release)
        self.assertNotIn("docker://", self.text)

    def test_only_the_publishing_jobs_can_write(self):
        self.assertEqual([line.strip() for line in top_level(self.text, "permissions")
                          if line.strip()], ["contents: read"])
        self.assertNotIn("write-all", self.text)
        granted = re.findall(r"^\s+([a-z-]+): write$", self.text, re.M)
        self.assertEqual(sorted(set(granted)), ["attestations", "id-token", "packages"])
        jobs = re.split(r"^  (?=[a-z-]+:$)", "\n".join(top_level(self.text, "jobs")), flags=re.M)[1:]
        self.assertEqual(len(jobs), 2)
        for job in jobs:
            self.assertIn("contents: read", job)
            self.assertIn("docker push" if job.startswith("image:") else "imagetools create", job)
            self.assertIn("actions/attest@", job)
            self.assertIn("if: github.ref == 'refs/heads/main'", job)
            self.assertIn("environment: sandbox-template", job)

    def test_nothing_makes_the_package_public_or_uses_a_secret(self):
        for word in ("visibility", "public", "gh api", "curl", "secrets."):
            self.assertNotIn(word, self.text)
        self.assertEqual(set(re.findall(r"\$\{\{\s*(github\.token|secrets\.\w+)", self.text)),
                         {"github.token"})

    def test_scripts_take_inputs_from_the_environment_only(self):
        self.assertEqual(len(self.scripts), 4)
        for name, script in self.scripts.items():
            self.assertNotIn("${{", script, name)
            self.assertIn("set -euo pipefail", script, name)

    def test_the_registry_login_comes_after_the_build_and_the_scans(self):
        order = [self.text.index(step) for step in (
            "name: Build the image and prove Chromium starts",
            "name: Report all container vulnerabilities",
            "name: Block fixable high-severity vulnerabilities",
            "docker login ghcr.io")]
        self.assertEqual(order, sorted(order))
        self.assertNotIn("docker login", self.scripts["Build the image and prove Chromium starts"])

    def test_the_scan_steps_are_the_release_container_job_s(self):
        def scans(text):
            return re.findall(r"uses: anchore/scan-action@\S+ # \S+\n\s+with:\n\s+image: .+\n((?:\s+[a-z-]+: .+\n)+)", text)
        ours, theirs = scans(self.text), scans(RELEASE.read_text())
        self.assertEqual(len(theirs), 2)
        self.assertEqual([re.sub(r"\s+", " ", scan) for scan in ours],
                         [re.sub(r"\s+", " ", scan) for scan in theirs])
        self.assertIn("fail-build: true", ours[1])

    def test_both_guest_platforms_are_built_and_named_per_digest(self):
        self.assertEqual(re.findall(r"- platform: (\S+)", self.text), ["linux/amd64", "linux/arm64"])
        build = self.scripts["Build the image and prove Chromium starts"]
        self.assertIn('test "$(label com.rustgrid.sandbox.platform)" = "${PLATFORM}"', build)
        self.assertIn("'.platform == $platform'", build)
        printed = self.scripts["Print the template and the worker mapping"]
        for arch in ("amd64", "arm64"):
            self.assertIn(f"guest linux/{arch}: \\`${{NAME}}@${{{arch.upper()}}}\\`", printed)
            self.assertIn(f"mapping linux/{arch}\n", printed)
        self.assertIn("platform: $platform", printed)

    def test_the_default_base_is_the_worker_s_default_template(self):
        config = (ROOT / "src/config.rs").read_text()
        default = re.search(r'fn default_sandbox_template\(\) -> String \{\s*"([^"]+)"', config).group(1)
        repository, digest = default.split("@")
        self.assertRegex(digest, r"^sha256:[0-9a-f]{64}$")
        self.assertIn(f"BASE_REPOSITORY: {repository}\n", self.text)
        self.assertEqual(re.findall(r'default: "(sha256:[^"]*)"', self.text), [digest])

    def build(self, version, digest):
        """Run the build step with a stand-in docker: (status, docker's arguments, stderr)."""
        with tempfile.TemporaryDirectory() as scratch:
            docker = Path(scratch, "bin/docker")
            docker.parent.mkdir()
            docker.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$CALLED"\nexit 97\n')
            docker.chmod(0o755)
            step = Path(scratch, "step")
            step.write_text(self.scripts["Build the image and prove Chromium starts"])
            called = Path(scratch, "called")
            env = {"PATH": f"{docker.parent}:{os.environ['PATH']}", "CALLED": str(called),
                   "PLAYWRIGHT_VERSION": version, "BASE_TEMPLATE_DIGEST": digest,
                   "PLATFORM": "linux/arm64", "ARCH": "arm64",
                   "BASE_REPOSITORY": "docker.io/docker/sandbox-templates",
                   "IMAGE_NAME": "rustgrid-agent-sandbox-playwright",
                   "GITHUB_REPOSITORY_OWNER": "Example", "GITHUB_RUN_ID": "7",
                   "GITHUB_RUN_ATTEMPT": "1", "GITHUB_SHA": "0" * 40,
                   "GITHUB_OUTPUT": str(Path(scratch, "out"))}
            done = subprocess.run(["bash", str(step)], cwd=ROOT, env=env, capture_output=True, text=True)
            self.assertFalse(Path(scratch, "out").exists())
            return (done.returncode, called.read_text().split("\n") if called.exists() else None,
                    done.stderr)

    def test_the_build_is_called_with_a_digest_pinned_base(self):
        status, called, stderr = self.build("1.61.1", DIGEST)
        self.assertEqual((status, stderr), (97, ""))
        self.assertEqual(called[:2], ["buildx", "build"])
        self.assertIn(f"SANDBOX_TEMPLATE=docker.io/docker/sandbox-templates@{DIGEST}", called)
        self.assertIn("PLAYWRIGHT_VERSION=1.61.1", called)
        self.assertIn("CHROMIUM_REVISION_DIR=chromium-1228", called)
        self.assertIn("BASE_OS=ubuntu26.04", called)
        self.assertIn("ghcr.io/example/rustgrid-agent-sandbox-playwright:pw1.61.1-aaaaaaaaaaaa-7-1-arm64", called)
        self.assertEqual(called[-2], "packaging/sandbox-playwright")
        self.assertNotIn("--push", called)

    def test_an_unpinned_base_or_an_unsupported_version_builds_nothing(self):
        base, exact, supported = "base_template_digest must be", "playwright_version must be", "not a supported version"
        for version, digest, reason in (
                ("1.61.1", "latest", base), ("1.61.1", "", base), ("1.61.1", "sha256:" + "a" * 63, base),
                ("1.61.1", "sha256:" + "A" * 64, base), ("1.61.1", DIGEST + "0", base),
                ("1.61.1", "codex-docker@" + DIGEST, base), ("1.61.1", "md5:" + "a" * 64, base),
                ("1.61.1", DIGEST + "\n" + DIGEST, base),
                ("1.61.0", DIGEST, supported), ("1.65.0", DIGEST, supported),
                ("latest", DIGEST, exact), ("", DIGEST, exact), ("^1.61.1", DIGEST, exact),
                ("1.61", DIGEST, exact), ("../1.61.1", DIGEST, exact), ("1.61.1/..", DIGEST, exact)):
            with self.subTest(version=version, digest=digest):
                status, called, stderr = self.build(version, digest)
                self.assertEqual(status, 1)
                self.assertIn(reason, stderr)
                self.assertIsNone(called)


class ImageTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = (CONTEXT / "Dockerfile").read_text()
        cls.lines = [line for line in cls.text.splitlines() if not line.startswith("#")]

    def test_the_base_is_an_argument_with_no_default_checked_for_a_digest(self):
        self.assertEqual([line for line in self.lines if line.startswith("FROM")],
                         ["FROM ${SANDBOX_TEMPLATE}"])
        for required in ("SANDBOX_TEMPLATE", "PLAYWRIGHT_VERSION", "CHROMIUM_REVISION_DIR", "BASE_OS"):
            self.assertIn(f"ARG {required}", self.lines)
        self.assertEqual(self.lines.index("ARG SANDBOX_TEMPLATE") + 1,
                         self.lines.index("FROM ${SANDBOX_TEMPLATE}"))
        pattern = re.search(r"\"\$\{SANDBOX_TEMPLATE\}\" \| grep -Eq '([^']+)'", self.text).group(1)
        self.assertTrue(pattern.startswith("^") and pattern.endswith("@sha256:[0-9a-f]{64}$"))
        for accepted in ("docker.io/docker/sandbox-templates@" + DIGEST,):
            self.assertRegex(accepted, pattern)
        for refused in ("docker.io/docker/sandbox-templates:codex-docker", "ubuntu",
                        "docker.io/docker/sandbox-templates@sha256:" + "a" * 63,
                        "docker.io/docker/sandbox-templates:tag@" + DIGEST + "0", "@" + DIGEST):
            self.assertNotRegex(refused, pattern)

    def test_the_image_takes_nothing_but_its_own_directory(self):
        copies = [line for line in self.lines if line.startswith(("COPY", "ADD"))]
        self.assertEqual(len(copies), 1)
        self.assertIn("versions/${PLAYWRIGHT_VERSION}/package-lock.json", copies[0])
        self.assertNotIn("..", copies[0])
        for word in ("--mount=type=secret", "--mount=type=ssh", "TOKEN", "PASSWORD", "curl ", "wget "):
            self.assertNotIn(word, self.text)
        self.assertEqual(sorted(path.name for path in CONTEXT.iterdir()),
                         ["Dockerfile", "smoke.cjs", "versions"])

    def test_chromium_is_installed_by_the_agent_user_and_must_start_offline(self):
        users = [line for line in self.lines if line.startswith("USER")]
        self.assertEqual(users, ["USER root", "USER agent"])
        install = self.text.index("playwright install --with-deps chromium")
        smoke = self.text.index("RUN --network=none")
        self.assertLess(self.text.index("USER agent"), install)
        self.assertLess(self.text.index("npm ci --ignore-scripts"), install)
        self.assertLess(install, smoke)
        self.assertIn("node smoke.cjs", self.text[smoke:])
        self.assertNotIn("ENV ", self.text)
        self.assertNotIn("|| true", self.text)
        script = (CONTEXT / "smoke.cjs").read_text()
        self.assertIn("chromium.launch({ headless: true", script)
        self.assertIn("process.exit(1)", script)

    def test_the_labels_record_what_was_built(self):
        labels = self.text[self.text.index("\nLABEL "):]
        self.assertIn('com.rustgrid.sandbox.platform="${TARGETOS}/${TARGETARCH}"', labels)
        self.assertIn('GUEST_PLATFORM="${TARGETOS}/${TARGETARCH}"', self.text)
        self.assertIn('test "$(dpkg --print-architecture)" = "${TARGETARCH}"', self.text)
        self.assertIn("running !== env.GUEST_PLATFORM", (CONTEXT / "smoke.cjs").read_text())
        for label, value in (("base-template", "SANDBOX_TEMPLATE"),
                             ("playwright-version", "PLAYWRIGHT_VERSION"),
                             ("chromium-revision-dir", "CHROMIUM_REVISION_DIR"),
                             ("browsers-path", "BROWSERS_PATH")):
            self.assertIn(f'com.rustgrid.sandbox.{label}="${{{value}}}"', labels)

    def test_each_supported_version_pins_its_installer_by_integrity(self):
        versions = sorted(path.name for path in (CONTEXT / "versions").iterdir())
        self.assertEqual(versions, ["1.61.1"])
        for version in versions:
            folder = CONTEXT / "versions" / version
            self.assertEqual(sorted(path.name for path in folder.iterdir()),
                             ["image.json", "package-lock.json", "package.json"])
            image = json.loads((folder / "image.json").read_text())
            self.assertEqual(image["playwright_version"], version)
            self.assertRegex(image["chromium_revision_dir"], r"^chromium-\d+$")
            self.assertRegex(image["base_os"], r"^ubuntu\d+\.\d+$")
            package = json.loads((folder / "package.json").read_text())
            self.assertEqual(package["dependencies"], {"playwright": version})
            self.assertTrue(package["private"])
            self.assertNotIn("scripts", package)
            locked = json.loads((folder / "package-lock.json").read_text())["packages"]
            self.assertEqual(locked[""]["dependencies"], {"playwright": version})
            for name in ("playwright", "playwright-core"):
                self.assertEqual(locked[f"node_modules/{name}"]["version"], version)
            for location, entry in locked.items():
                if location:
                    self.assertRegex(entry["integrity"], r"^sha512-[A-Za-z0-9+/]{86}==$")
                    self.assertTrue(entry["resolved"].startswith("https://registry.npmjs.org/"))
                    self.assertTrue(location in ("node_modules/playwright", "node_modules/playwright-core")
                                    or entry.get("optional"), location)


if __name__ == "__main__":
    unittest.main()
