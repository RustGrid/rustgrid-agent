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


def jobs(text):
    """Each job's text, keyed by its id."""
    parts = re.split(r"^  (?=[a-z-]+:$)", "\n".join(top_level(text, "jobs")), flags=re.M)[1:]
    return {part.split(":", 1)[0]: part for part in parts}


def run_scripts(text):
    """Every `run: |` script, keyed by its job and the name of its step."""
    scripts, name, job, lines = {}, None, None, text.splitlines()
    for n, line in enumerate(lines):
        in_job = re.match(r"^  ([a-z-]+):$", line)
        if in_job:
            job = in_job.group(1)
        named = re.match(r"^\s*- name:\s*(.+)$", line)
        if named:
            name = (job, named.group(1))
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
        self.assertEqual(sorted({action.split("@")[0] for action, _ in found}),
                         ["actions/attest", "actions/checkout", "actions/upload-artifact", "anchore/scan-action"])
        for action, comment in found:
            self.assertRegex(action, PINNED)
            self.assertIn((action, comment), release)
        self.assertNotIn("docker://", self.text)

    def test_only_the_publish_job_can_write(self):
        self.assertEqual([line.strip() for line in top_level(self.text, "permissions")
                          if line.strip()], ["contents: read"])
        self.assertNotIn("write-all", self.text)
        found = jobs(self.text)
        self.assertEqual(list(found), ["validate", "gate", "publish"])

        def permissions(job):
            block = re.search(r"^    permissions:\n((?:      .+\n)+)", found[job], re.M).group(1)
            return [line.strip() for line in block.splitlines()]
        self.assertEqual(permissions("validate"), ["contents: read"])
        self.assertEqual(permissions("gate"), ["contents: read", "actions: read"])
        self.assertEqual(permissions("publish"), ["contents: read", "actions: read", "packages: write",
                                                   "id-token: write", "attestations: write"])
        self.assertEqual(len(re.findall(r"^ +permissions:", self.text, re.M)), 3)

    def test_validation_cannot_reach_the_registry_or_the_environment(self):
        found = jobs(self.text)
        for job in ("validate", "gate"):
            for word in ("docker login", "docker push", "imagetools", "actions/attest", "environment:",
                         "ghcr.io", "GITHUB_ACTOR", "packages:", "id-token", "attestations"):
                self.assertNotIn(word, found[job], (job, word))
        self.assertNotIn("github.token", found["validate"])
        self.assertNotIn("GH_TOKEN", found["validate"])
        self.assertNotIn("needs:", found["validate"])
        self.assertNotIn("\n    if:", found["validate"])
        self.assertIn("fail-fast: false", found["validate"])

    def test_publishing_is_off_by_default_and_needs_both_validations_and_the_gate(self):
        inputs = "\n".join(top_level(self.text, "on"))
        self.assertRegex(inputs, r"      publish:\n(?:        .+\n)*        default: false\n(?:        .+\n)*        type: boolean")
        found = jobs(self.text)
        condition = "    if: ${{ inputs.publish && github.ref == 'refs/heads/main' }}\n"
        for job in ("gate", "publish"):
            self.assertIn(condition, found[job])
            self.assertEqual(found[job].count("\n    if:"), 1)
        self.assertIn("    needs: [validate, gate]\n", found["publish"])
        self.assertNotIn("continue-on-error", self.text)
        self.assertNotIn("always()", found["validate"] + found["gate"])
        self.assertEqual(self.text.count("    environment: sandbox-template\n"), 1)
        self.assertIn("    environment: sandbox-template\n", found["publish"])
        # Nothing is saved or uploaded unless the run was started to publish.
        for step in ("Save the scanned image", "Hand the scanned image to the publish job"):
            self.assertRegex(found["validate"], rf"- name: {step}\n(?:        id: save\n)?        if: \$\{{\{{ inputs\.publish \}}\}}\n")

    def test_the_environment_is_checked_before_and_inside_the_publish_job(self):
        found = jobs(self.text)
        check = 'bash scripts/check-sandbox-template-environment.sh "${GITHUB_REPOSITORY}" sandbox-template\n'
        self.assertIn(check, self.scripts[("gate", "Refuse an unprotected environment")])
        self.assertIn(check, self.scripts[("publish", "Refuse an unprotected environment")])
        steps = re.findall(r"      - name: (.+)", found["publish"])
        self.assertEqual(steps[:2], ["Check out the reviewed check", "Refuse an unprotected environment"])
        self.assertNotIn("environment: sandbox-template", found["gate"])

    def test_the_pushed_image_is_the_scanned_image(self):
        found = jobs(self.text)
        self.assertNotIn("docker buildx build", found["publish"])
        self.assertNotIn("docker build ", found["publish"])
        save = self.scripts[("validate", "Save the scanned image")]
        self.assertIn('docker save "${IMAGE}"', save)
        self.assertIn('echo "sha256-${ARCH}=${sha256}" >> "${GITHUB_OUTPUT}"', save)
        load = self.scripts[("publish", "Load the scanned images")]
        self.assertLess(load.index('= "${sha256}"'), load.index("docker load"))
        self.assertLess(load.index("docker load"), load.index('= "${id}"'))
        self.assertLess(load.index('= "${id}"'), load.index("docker tag"))
        for arch in ("amd64", "arm64"):
            upper = arch.upper()
            self.assertIn(f'load {arch} "${{SHA256_{upper}}}" "${{ID_{upper}}}"', load)
            self.assertIn(f"SHA256_{upper}: ${{{{ needs.validate.outputs.sha256-{arch} }}}}", found["publish"])
            self.assertIn(f"ID_{upper}: ${{{{ needs.validate.outputs.id-{arch} }}}}", found["publish"])

    def test_each_loaded_image_must_agree_with_what_the_report_prints(self):
        load = self.scripts[("publish", "Load the scanned images")]
        for line in ('test "$(label platform)" = "linux/${arch}"',
                     'test "$(label playwright-version)" = "${PLAYWRIGHT_VERSION}"',
                     'test "$(label base-template)" = "${BASE_REPOSITORY}@${BASE_TEMPLATE_DIGEST}"',
                     'test -n "${CHROMIUM}"', 'test "$(label chromium-revision-dir)" = "${CHROMIUM}"',
                     'test -n "${BROWSERS_PATH}"', 'test "$(label browsers-path)" = "${BROWSERS_PATH}"'):
            self.assertIn(f"  {line}\n", load)
        self.assertNotIn("&& test", load)

    def push(self, amd64, arm64):
        """Run the push step with a stand-in docker that reports the given registry digests."""
        with tempfile.TemporaryDirectory() as scratch:
            docker = Path(scratch, "bin/docker")
            docker.parent.mkdir()
            docker.write_text('#!/bin/sh\necho "$*" >> "$CALLS"\ncase "$1" in\n'
                              '  login) cat > /dev/null ;;\n  push) ;;\n'
                              '  image) case "$5" in *-amd64) cat "$ANSWERS/amd64" ;; *) cat "$ANSWERS/arm64" ;; esac ;;\n'
                              '  *) exit 9 ;;\nesac\n')
            docker.chmod(0o755)
            Path(scratch, "amd64").write_text(json.dumps(amd64))
            Path(scratch, "arm64").write_text(json.dumps(arm64))
            step = Path(scratch, "step")
            step.write_text(self.scripts[("publish", "Push both platform images and resolve their digests")])
            out = Path(scratch, "out")
            env = {"PATH": f"{docker.parent}:{os.environ['PATH']}", "ANSWERS": scratch,
                   "CALLS": str(Path(scratch, "calls")), "GH_TOKEN": "stand-in", "GITHUB_ACTOR": "someone",
                   "NAME": "ghcr.io/example/image", "TAG": "t", "GITHUB_OUTPUT": str(out)}
            done = subprocess.run(["bash", str(step)], cwd=scratch, env=env, capture_output=True, text=True)
            return done.returncode, out.read_text() if out.exists() else ""

    def test_a_pushed_image_has_exactly_one_digest_in_this_package(self):
        one, two = "sha256:" + "b" * 64, "sha256:" + "c" * 64
        name = "ghcr.io/example/image"
        self.assertEqual(self.push([f"{name}@{one}"], [f"{name}@{two}"]),
                         (0, f"digest-amd64={one}\ndigest-arm64={two}\n"))
        for case, answer in {
                "two digests": [f"{name}@{one}", f"{name}@{two}"],
                "another package first": [f"ghcr.io/example/other@{two}", f"{name}@{one}"],
                "another package only": [f"ghcr.io/example/other@{one}"],
                "a longer package name": [f"{name}-other@{one}"],
                "none": [], "a tag": [f"{name}:t"], "a short digest": [f"{name}@sha256:abc"]}.items():
            with self.subTest(case=case):
                status, out = self.push(answer, [f"{name}@{two}"])
                self.assertEqual((status, out), (1, ""))

    def test_a_template_is_approved_only_after_digests_and_attestations_verify(self):
        found = jobs(self.text)
        steps = re.findall(r"      - name: (.+)", found["publish"])
        self.assertEqual(steps[2:], [
            "Load the scanned images", "Push both platform images and resolve their digests",
            "Attest linux/amd64 provenance", "Attest linux/arm64 provenance",
            "Join both platforms and resolve the template digest", "Attest template provenance",
            "Verify the published digests and their attestations",
            "Report whether the template is approved"])
        self.assertEqual(found["publish"].count("actions/attest@"), 3)
        verify = self.scripts[("publish", "Verify the published digests and their attestations")]
        self.assertIn('docker buildx imagetools inspect --raw "${NAME}@${DIGEST}" > index.json\n'
                      'bash scripts/sandbox-template-verify.sh index "${AMD64}" "${ARM64}" < index.json\n', verify)
        for digest in ("AMD64", "ARM64", "DIGEST"):
            self.assertIn(f'bash scripts/sandbox-template-verify.sh attestation "${{NAME}}@${{{digest}}}" '
                          '"${GITHUB_REPOSITORY}"\n', verify)
        # The attestation check is written once, in the script; the workflow
        # neither repeats nor rewrites it.
        self.assertNotIn("gh attestation", self.text)
        self.assertNotIn("--repo ", self.text.replace('--repo "${GITHUB_REPOSITORY}" --name', ""))
        self.assertNotIn("|| true", self.text)
        self.assertIn("VERIFIED: ${{ steps.verify.outcome }}", found["publish"])
        self.assertEqual(found["publish"].count("always()"), 1)

    def report(self, **values):
        with tempfile.TemporaryDirectory() as scratch:
            step = Path(scratch, "step")
            step.write_text(self.scripts[("publish", "Report whether the template is approved")])
            env = {"PATH": os.environ["PATH"], "GITHUB_STEP_SUMMARY": str(Path(scratch, "summary")),
                   "GITHUB_REPOSITORY": "Example/agent", "BASE_REPOSITORY": "docker.io/docker/sandbox-templates",
                   "NAME": "ghcr.io/example/rustgrid-agent-sandbox-playwright", "DIGEST": DIGEST,
                   "AMD64": "sha256:" + "b" * 64, "ARM64": "sha256:" + "c" * 64,
                   "SIZE_AMD64": "1", "SIZE_ARM64": "2", "PLAYWRIGHT_VERSION": "1.61.1",
                   "BASE_TEMPLATE_DIGEST": DIGEST, "CHROMIUM": "chromium-1228",
                   "BROWSERS_PATH": "/opt/rustgrid/ms-playwright", **values}
            done = subprocess.run(["bash", str(step)], cwd=ROOT, env=env, capture_output=True, text=True)
            return done.returncode, Path(scratch, "summary").read_text()

    def test_the_report_says_not_approved_unless_verification_succeeded(self):
        status, summary = self.report(VERIFIED="success")
        self.assertEqual(status, 0)
        self.assertIn("### Sandbox template: approved", summary)
        self.assertIn(f"`ghcr.io/example/rustgrid-agent-sandbox-playwright@{DIGEST}`", summary)
        self.assertIn(f"guest linux/arm64: `ghcr.io/example/rustgrid-agent-sandbox-playwright@sha256:{'c' * 64}`", summary)
        commands = [line for line in summary.splitlines() if "attestation verify" in line]
        # One command per digest the job verified, each the script's own.
        name = "ghcr.io/example/rustgrid-agent-sandbox-playwright"
        self.assertEqual(commands, [verify_command(f"{name}@{digest}", "Example/agent")
                                    for digest in (DIGEST, "sha256:" + "b" * 64, "sha256:" + "c" * 64)])
        for command in commands:
            self.assertIn(" --signer-workflow Example/agent/.github/workflows/sandbox-template.yml ", command)
            self.assertTrue(command.endswith(" --source-ref refs/heads/main"), command)
        lines = [json.loads(line) for line in summary.splitlines() if line.startswith("{")]
        self.assertEqual([line["platform"] for line in lines], ["linux/amd64", "linux/arm64"])
        for line in lines:
            self.assertEqual(line, {"template": f"ghcr.io/example/rustgrid-agent-sandbox-playwright@{DIGEST}",
                                    "playwright_version": "1.61.1", "platform": line["platform"],
                                    "browsers_path": "/opt/rustgrid/ms-playwright"})
        for outcome in ("failure", "skipped", "cancelled", ""):
            with self.subTest(outcome=outcome):
                status, summary = self.report(VERIFIED=outcome)
                self.assertEqual(status, 1)
                self.assertIn("NOT APPROVED", summary)
                self.assertNotIn("approved\n", summary)
                self.assertNotIn('"template"', summary)
        status, summary = self.report(VERIFIED="failure", DIGEST="", ARM64="")
        self.assertEqual(status, 1)
        self.assertIn("arm64 `not pushed`, template `not created`", summary)

    def test_nothing_makes_the_package_public_or_uses_a_secret(self):
        for word in ("visibility", "gh api", "curl", "secrets.", "gh auth", "git push"):
            self.assertNotIn(word, self.text)
        self.assertNotIn("public", self.text.replace("publish", ""))
        self.assertEqual(set(re.findall(r"\$\{\{\s*(github\.token|secrets\.\w+)", self.text)),
                         {"github.token"})

    def test_scripts_take_inputs_from_the_environment_only(self):
        self.assertEqual(len(self.scripts), 9)
        for name, script in self.scripts.items():
            self.assertNotIn("${{", script, name)
            self.assertIn("set -euo pipefail", script, name)

    def test_the_registry_login_comes_after_the_build_and_the_scans(self):
        order = [self.text.index(step) for step in (
            "name: Build the image and prove Chromium starts",
            "name: Report all container vulnerabilities",
            "name: Block fixable high-severity vulnerabilities",
            "name: Save the scanned image",
            "\n  publish:\n",
            "name: Load the scanned images",
            "docker login ghcr.io")]
        self.assertEqual(order, sorted(order))
        self.assertEqual(self.text.count("docker login"), 1)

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
        build = self.scripts[("validate", "Build the image and prove Chromium starts")]
        self.assertIn('test "$(label com.rustgrid.sandbox.platform)" = "${PLATFORM}"', build)
        self.assertIn("'.platform == $platform'", build)
        printed = self.scripts[("publish", "Report whether the template is approved")]
        for arch in ("amd64", "arm64"):
            self.assertIn(f"guest linux/{arch}: \\`${{NAME}}@${{{arch.upper()}}}\\`", printed)
            self.assertIn(f"mapping linux/{arch}\n", printed)
        self.assertIn("platform: $platform", printed)

    def test_the_default_base_is_a_digest_of_the_worker_s_template_repository(self):
        # The same repository as the worker's default template, at the digest
        # docs/operations.md records; the digest itself may be newer than the
        # worker's default so the image can take the base's security fixes.
        config = (ROOT / "src/config.rs").read_text()
        default = re.search(r'fn default_sandbox_template\(\) -> String \{\s*"([^"]+)"', config).group(1)
        repository = default.split("@")[0]
        self.assertIn(f"BASE_REPOSITORY: {repository}\n", self.text)
        digests = re.findall(r'default: "(sha256:[^"]*)"', self.text)
        self.assertEqual(len(digests), 1)
        self.assertRegex(digests[0], r"^sha256:[0-9a-f]{64}$")
        self.assertIn(f"`{repository}@{digests[0]}`", (ROOT / "docs/operations.md").read_text())

    def test_the_default_version_is_the_supported_one(self):
        versions = sorted(path.name for path in (CONTEXT / "versions").iterdir())
        self.assertEqual(re.findall(r'default: "(\d+\.\d+\.\d+)"', self.text), versions)

    def build(self, version, digest):
        """Run the build step with a stand-in docker: (status, docker's arguments, stderr)."""
        with tempfile.TemporaryDirectory() as scratch:
            docker = Path(scratch, "bin/docker")
            docker.parent.mkdir()
            docker.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$CALLED"\nexit 97\n')
            docker.chmod(0o755)
            step = Path(scratch, "step")
            step.write_text(self.scripts[("validate", "Build the image and prove Chromium starts")])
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
        status, called, stderr = self.build("1.66.1", DIGEST)
        self.assertEqual((status, stderr), (97, ""))
        self.assertEqual(called[:2], ["buildx", "build"])
        self.assertIn(f"SANDBOX_TEMPLATE=docker.io/docker/sandbox-templates@{DIGEST}", called)
        self.assertIn("PLAYWRIGHT_VERSION=1.66.1", called)
        self.assertIn("CHROMIUM_REVISION_DIR=chromium-1260", called)
        self.assertIn("BASE_OS=ubuntu26.04", called)
        self.assertIn("rustgrid-agent-sandbox-playwright:validated-arm64", called)
        self.assertEqual(called[-2], "packaging/sandbox-playwright")
        self.assertNotIn("--push", called)

    def test_an_unpinned_base_or_an_unsupported_version_builds_nothing(self):
        base, exact, supported = "base_template_digest must be", "playwright_version must be", "not a supported version"
        for version, digest, reason in (
                ("1.66.1", "latest", base), ("1.66.1", "", base), ("1.66.1", "sha256:" + "a" * 63, base),
                ("1.66.1", "sha256:" + "A" * 64, base), ("1.66.1", DIGEST + "0", base),
                ("1.66.1", "codex-docker@" + DIGEST, base), ("1.66.1", "md5:" + "a" * 64, base),
                ("1.66.1", DIGEST + "\n" + DIGEST, base),
                ("1.61.1", DIGEST, supported), ("1.66.0", DIGEST, supported),
                ("latest", DIGEST, exact), ("", DIGEST, exact), ("^1.66.1", DIGEST, exact),
                ("1.66", DIGEST, exact), ("../1.66.1", DIGEST, exact), ("1.66.1/..", DIGEST, exact)):
            with self.subTest(version=version, digest=digest):
                status, called, stderr = self.build(version, digest)
                self.assertEqual(status, 1)
                self.assertIn(reason, stderr)
                self.assertIsNone(called)


def verify_script(*arguments, stdin=None, path=None):
    env = {"PATH": path or os.environ["PATH"]}
    return subprocess.run(["bash", str(ROOT / "scripts/sandbox-template-verify.sh"), *arguments],
                          input=stdin, env=env, capture_output=True, text=True)


def verify_command(subject, repository):
    done = verify_script("command", subject, repository)
    assert done.returncode == 0, done.stderr
    return done.stdout.rstrip("\n")


class VerifyTest(unittest.TestCase):
    """The one definition of what makes a published template approved."""
    SUBJECT = "ghcr.io/example/rustgrid-agent-sandbox-playwright@" + DIGEST
    AMD64, ARM64 = "sha256:" + "b" * 64, "sha256:" + "c" * 64

    def test_the_command_is_constrained_to_this_workflow_on_main(self):
        self.assertEqual(verify_command(self.SUBJECT, "Example/agent"),
                         f"gh attestation verify oci://{self.SUBJECT} --repo Example/agent "
                         "--signer-workflow Example/agent/.github/workflows/sandbox-template.yml "
                         "--source-ref refs/heads/main")

    def test_what_runs_is_what_is_printed(self):
        with tempfile.TemporaryDirectory() as scratch:
            gh = Path(scratch, "gh")
            gh.write_text(f'#!/bin/sh\necho "gh $*" > "{scratch}/called"\n')
            gh.chmod(0o755)
            done = verify_script("attestation", self.SUBJECT, "Example/agent",
                                 path=f"{scratch}:{os.environ['PATH']}")
            self.assertEqual(done.returncode, 0, done.stderr)
            self.assertEqual(Path(scratch, "called").read_text().rstrip("\n"),
                             verify_command(self.SUBJECT, "Example/agent"))
            Path(scratch, "called").unlink()
            gh.write_text("#!/bin/sh\nexit 1\n")
            self.assertEqual(verify_script("attestation", self.SUBJECT, "Example/agent",
                                           path=f"{scratch}:{os.environ['PATH']}").returncode, 1)
            for subject in ("ghcr.io/example/image:latest", "ghcr.io/example/image", "", self.SUBJECT + "0"):
                gh.write_text(f'#!/bin/sh\necho called > "{scratch}/called"\n')
                done = verify_script("attestation", subject, "Example/agent",
                                     path=f"{scratch}:{os.environ['PATH']}")
                self.assertEqual(done.returncode, 1, subject)
                self.assertFalse(Path(scratch, "called").exists(), subject)

    def test_every_written_verify_command_carries_both_constraints(self):
        """The workflow, the docs and the script: no weaker copy anywhere."""
        documented = (ROOT / "docs/operations.md").read_text()
        blocks = re.findall(r"```sh\n(gh attestation verify.*?)```", documented, re.S)
        self.assertEqual(len(blocks), 1)
        self.assertEqual(" ".join(blocks[0].replace("\\\n", " ").split()), verify_command(
            "ghcr.io/<owner>/rustgrid-agent-sandbox-playwright@sha256:<digest>", "RustGrid/rustgrid-agent"))
        self.assertEqual(documented.count("gh attestation verify"), 1)
        self.assertIn("  --signer-workflow RustGrid/rustgrid-agent/.github/workflows/sandbox-template.yml \\\n"
                      "  --source-ref refs/heads/main\n```", documented)
        script = (ROOT / "scripts/sandbox-template-verify.sh").read_text()
        self.assertEqual(script.count("gh attestation verify"), 1)
        files = [WORKFLOW, ROOT / "CHANGELOG.md", ROOT / "README.md", CONTEXT / "Dockerfile",
                 ROOT / "scripts/check-sandbox-template-environment.sh"]
        for file in files:
            self.assertNotIn("attestation verify", file.read_text().replace(
                "GitHub artifact attestation", ""), file.name)

    def index(self, manifests, amd64=None, arm64=None, media="application/vnd.oci.image.index.v1+json"):
        document = manifests if isinstance(manifests, str) else json.dumps(
            {"schemaVersion": 2, "mediaType": media, "manifests": manifests})
        return verify_script("index", self.AMD64 if amd64 is None else amd64,
                             self.ARM64 if arm64 is None else arm64, stdin=document)

    @staticmethod
    def descriptor(architecture, digest, os_name="linux", **more):
        return {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": digest, "size": 1,
                "platform": {"architecture": architecture, "os": os_name}, **more}

    def test_an_index_of_exactly_the_two_validated_images_is_accepted(self):
        amd64, arm64 = self.descriptor("amd64", self.AMD64), self.descriptor("arm64", self.ARM64)
        for manifests in ([amd64, arm64], [arm64, amd64]):
            done = self.index(manifests)
            self.assertEqual((done.returncode, done.stderr), (0, ""))
        v8 = self.descriptor("arm64", self.ARM64)
        v8["platform"]["variant"] = "v8"
        self.assertEqual(self.index([amd64, v8]).returncode, 0)
        docker = "application/vnd.docker.distribution.manifest.list.v2+json"
        self.assertEqual(self.index([amd64, arm64], media=docker).returncode, 0)

    def test_any_other_index_is_refused(self):
        amd64, arm64 = self.descriptor("amd64", self.AMD64), self.descriptor("arm64", self.ARM64)
        other = "sha256:" + "d" * 64
        attestation = {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": other, "size": 1,
                       "platform": {"architecture": "unknown", "os": "unknown"},
                       "annotations": {"vnd.docker.reference.type": "attestation-manifest",
                                       "vnd.docker.reference.digest": self.ARM64}}
        v7 = self.descriptor("arm64", self.ARM64)
        v7["platform"]["variant"] = "v7"
        versioned = self.descriptor("amd64", self.AMD64)
        versioned["platform"]["os.version"] = "10.1"
        cases = {
            "duplicate platform, second digest wins in a map": [self.descriptor("arm64", other), amd64, arm64],
            "duplicate platform, first digest wins in a map": [amd64, arm64, self.descriptor("arm64", other)],
            "duplicate platform instead of the other": [amd64, self.descriptor("amd64", self.AMD64)],
            "the same descriptor twice": [amd64, amd64],
            "duplicate digest under both platforms": [amd64, self.descriptor("arm64", self.AMD64)],
            "duplicate digest as a third entry": [amd64, arm64, self.descriptor("arm64", self.ARM64)],
            "a third platform": [amd64, arm64, self.descriptor("riscv64", other)],
            "an attestation manifest": [amd64, arm64, attestation],
            "an attestation in place of a platform": [amd64, attestation],
            "an unknown platform": [amd64, arm64, self.descriptor("unknown", other, "unknown")],
            "missing arm64": [amd64],
            "missing amd64": [arm64],
            "no descriptors": [],
            "platforms swapped": [self.descriptor("amd64", self.ARM64), self.descriptor("arm64", self.AMD64)],
            "another digest": [amd64, self.descriptor("arm64", other)],
            "another os": [amd64, self.descriptor("arm64", self.ARM64, "windows")],
            "another variant": [amd64, v7],
            "an extra platform field": [versioned, arm64],
            "an annotated descriptor": [amd64, self.descriptor("arm64", self.ARM64, annotations={"x": "y"})],
            "no platform": [amd64, {k: v for k, v in arm64.items() if k != "platform"}],
            "a nested index": [amd64, {**arm64, "mediaType": "application/vnd.oci.image.index.v1+json"}],
            "manifests is a map": {"linux/amd64": amd64, "linux/arm64": arm64},
            "not json": "<html>",
            "empty": "",
            "a single image, not an index": json.dumps({"mediaType": "application/vnd.oci.image.manifest.v1+json",
                                                        "config": {}, "layers": []}),
        }
        for case, manifests in cases.items():
            with self.subTest(case=case):
                done = self.index(manifests)
                self.assertEqual(done.returncode, 1)
                self.assertTrue(done.stderr.startswith("Not approved: "), done.stderr)
        self.assertEqual(self.index([amd64, arm64], media="application/vnd.oci.image.manifest.v1+json").returncode, 1)
        self.assertEqual(self.index([amd64, self.descriptor("arm64", self.AMD64)], arm64=self.AMD64).returncode, 1)
        self.assertEqual(self.index([amd64, arm64], arm64="").returncode, 1)


class EnvironmentTest(unittest.TestCase):
    """The check that refuses to publish through an unprotected environment."""
    PROTECTED = {"name": "sandbox-template", "can_admins_bypass": False,
                 "protection_rules": [{"type": "branch_policy"},
                                      {"type": "required_reviewers", "reviewers": [{"type": "User"}]}],
                 "deployment_branch_policy": {"protected_branches": False, "custom_branch_policies": True}}
    MAIN = {"total_count": 1, "branch_policies": [{"name": "main", "type": "branch"}]}

    def check(self, environment, policies):
        """Run the check against stand-in API answers; None means the read fails."""
        with tempfile.TemporaryDirectory() as scratch:
            gh = Path(scratch, "bin/gh")
            gh.parent.mkdir()
            gh.write_text('#!/bin/sh\n[ "$1" = api ] || exit 9\necho "$2" >> "$CALLS"\n'
                          'case "$2" in\n'
                          '  repos/Example/agent/environments/sandbox-template) f=environment ;;\n'
                          '  repos/Example/agent/environments/sandbox-template/deployment-branch-policies) f=policies ;;\n'
                          '  *) exit 9 ;;\nesac\n[ -f "$ANSWERS/$f" ] || { echo "{\\"message\\":\\"Not Found\\"}"; exit 1; }\n'
                          'cat "$ANSWERS/$f"\n')
            gh.chmod(0o755)
            for file, answer in (("environment", environment), ("policies", policies)):
                if answer is not None:
                    Path(scratch, file).write_text(answer if isinstance(answer, str) else json.dumps(answer))
            env = {"PATH": f"{gh.parent}:{os.environ['PATH']}", "ANSWERS": scratch,
                   "CALLS": str(Path(scratch, "calls"))}
            done = subprocess.run(["bash", str(ROOT / "scripts/check-sandbox-template-environment.sh"),
                                   "Example/agent", "sandbox-template"], env=env, capture_output=True, text=True)
            return done.returncode, done.stdout + done.stderr

    def test_a_reviewed_main_only_environment_is_accepted(self):
        status, output = self.check(self.PROTECTED, self.MAIN)
        self.assertEqual((status, output),
                         (0, "The sandbox-template environment has 1 required reviewer(s) and deploys from main only.\n"))

    def test_everything_else_is_refused(self):
        def environment(**changes):
            return {**self.PROTECTED, **changes}
        cases = {
            "missing environment": (None, self.MAIN),
            "empty answer": ("", self.MAIN),
            "not json": ("<html>", self.MAIN),
            "an error body": ({"message": "Not Found"}, self.MAIN),
            "another environment": (environment(name="production-release"), self.MAIN),
            "auto-created, no rules": (environment(protection_rules=[], deployment_branch_policy=None), self.MAIN),
            "no rules key": ({"name": "sandbox-template"}, self.MAIN),
            "no reviewers rule": (environment(protection_rules=[{"type": "branch_policy"}]), self.MAIN),
            "empty reviewers": (environment(protection_rules=[{"type": "required_reviewers", "reviewers": []}]), self.MAIN),
            "wait timer only": (environment(protection_rules=[{"type": "wait_timer", "wait_timer": 5}]), self.MAIN),
            "any branch": (environment(deployment_branch_policy=None), self.MAIN),
            "no branch restriction": (environment(deployment_branch_policy={"protected_branches": False, "custom_branch_policies": False}), self.MAIN),
            "protected branches": (environment(deployment_branch_policy={"protected_branches": True, "custom_branch_policies": False}), self.MAIN),
            "both kinds": (environment(deployment_branch_policy={"protected_branches": True, "custom_branch_policies": True}), self.MAIN),
            "policies unreadable": (self.PROTECTED, None),
            "policies not json": (self.PROTECTED, "nope"),
            "no policies": (self.PROTECTED, {"total_count": 0, "branch_policies": []}),
            "another branch": (self.PROTECTED, {"total_count": 1, "branch_policies": [{"name": "release", "type": "branch"}]}),
            "a pattern": (self.PROTECTED, {"total_count": 1, "branch_policies": [{"name": "main*", "type": "branch"}]}),
            "a tag named main": (self.PROTECTED, {"total_count": 1, "branch_policies": [{"name": "main", "type": "tag"}]}),
            "main and more": (self.PROTECTED, {"total_count": 2, "branch_policies": [
                {"name": "main", "type": "branch"}, {"name": "*", "type": "branch"}]}),
            "more on a later page": (self.PROTECTED, {"total_count": 2, "branch_policies": [{"name": "main", "type": "branch"}]}),
            "untyped policy": (self.PROTECTED, {"total_count": 1, "branch_policies": [{"name": "main"}]}),
        }
        for case, (answer, policies) in cases.items():
            with self.subTest(case=case):
                status, output = self.check(answer, policies)
                self.assertEqual(status, 1)
                self.assertTrue(output.startswith("Not publishing: "), output)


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
        for word in ("--mount=type=secret", "--mount=type=ssh", "TOKEN", "PASSWORD", "wget "):
            self.assertNotIn(word, self.text)
        # The only downloads are the pinned Node.js release, from nodejs.org,
        # and the pinned npm release, from the npm registry.
        self.assertEqual(self.text.count("curl "), 2)
        self.assertIn('"https://nodejs.org/dist/v${node_version}/${node_tarball}"', self.text)
        self.assertIn('"https://registry.npmjs.org/npm/-/${npm_tarball}"', self.text)
        self.assertEqual(re.findall(r"https://[^/\"$]+", self.text),
                         ["https://nodejs.org", "https://registry.npmjs.org"])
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
        # The base's packages get the fixes released since it was built, and
        # Chromium is proven to start on the upgraded result.
        upgrade = self.text.index("apt-get -y \\\n      -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold upgrade;")
        self.assertLess(install, upgrade)
        self.assertLess(upgrade, smoke)
        self.assertNotIn("dist-upgrade", self.text)
        self.assertIn("node smoke.cjs", self.text[smoke:])
        self.assertNotIn("ENV ", self.text)
        self.assertNotIn("|| true", self.text)
        script = (CONTEXT / "smoke.cjs").read_text()
        self.assertIn("chromium.launch({ headless: true", script)
        self.assertIn("process.exit(1)", script)

    def test_the_go_toolchain_is_removed(self):
        removal = self.text[self.text.index("rm -rf /usr/local/go;"):]
        self.assertIn("rm -f /usr/local/bin/go /usr/local/bin/gofmt;", self.text)
        self.assertIn('if command -v "${tool}"; then', removal)
        self.assertLess(self.text.index("rm -rf /usr/local/go;"), self.text.index("USER agent"))

    def test_clipboard_bridge_is_removed(self):
        removal = self.text[self.text.index("rm -f /usr/local/bin/clipboard-bridge;"):]
        removal = removal[:removal.index("\n\n")]
        self.assertIn('if command -v clipboard-bridge; then', removal)
        self.assertIn("grep -rlsF clipboard-bridge /etc/sandbox-persistent.sh", removal)
        self.assertLess(self.text.index("rm -f /usr/local/bin/clipboard-bridge;"), self.text.index("USER agent"))
        # Nothing the image runs calls it.
        self.assertEqual(self.text.count("clipboard-bridge"),
                         self.text[:self.text.index("RUN --network=none")].count("clipboard-bridge"))
        self.assertNotIn("clipboard", (CONTEXT / "smoke.cjs").read_text())

    def test_npm_is_replaced_by_an_integrity_pinned_release(self):
        start = self.text.index("npm_version=")
        replace = self.text[start:self.text.index("\nCOPY ")]
        version = re.search(r"npm_version=(\d+)\.(\d+)\.(\d+);", replace)
        self.assertIsNotNone(version)
        # Newer than the npm 10.9.9 that Node.js 22.24.0 bundles, whose
        # dependencies validation run 50691574258 flagged.
        self.assertGreaterEqual(tuple(map(int, version.groups())), (11, 21, 3))
        integrity = re.search(r"npm_integrity=(sha512-[A-Za-z0-9+/]{86}==);", replace)
        self.assertIsNotNone(integrity)
        self.assertIn('"${npm_integrity#sha512-}" | base64 -d | od -An -v -tx1', replace)
        self.assertIn('test "${#npm_sha512}" -eq 128;', replace)
        # Checked against the pinned integrity before the bundled npm goes,
        # and installed from that checked file only.
        check = replace.index('| sha512sum -c -);')
        self.assertLess(replace.index("curl "), check)
        self.assertLess(check, replace.index("rm -rf /usr/local/lib/node_modules/npm;"))
        self.assertLess(replace.index("rm -rf /usr/local/lib/node_modules/npm;"),
                        replace.index('tar -xzf "${download}/${npm_tarball}"'))
        self.assertNotIn("npm install", replace)
        self.assertNotIn("npm view", replace)
        self.assertIn('test "$(npm --version)" = "${npm_version}";', replace)
        self.assertIn('test "$(npx --version)" = "${npm_version}";', replace)
        # After Node.js is replaced (which brings npm 10.9.9 back) and before
        # anything uses npm.
        self.assertLess(self.text.index('test "$(node --version)" = "v${node_version}"'), start)
        self.assertLess(start, self.text.index("USER agent"))
        self.assertIn("npm_version: execFileSync('npm', ['--version']", (CONTEXT / "smoke.cjs").read_text())

    def test_node_is_replaced_by_a_checksum_pinned_release(self):
        replace = self.text[self.text.index("node_version="):self.text.index("npm_version=")]
        version = re.search(r"node_version=(\d+)\.(\d+)\.(\d+);", replace)
        self.assertIsNotNone(version)
        # Node 22, and no older than 22.24.0: validation run 50691574258
        # reported Node CVEs fixed in 22.23.5 and others fixed only in 22.24.0.
        major, minor, patch = map(int, version.groups())
        self.assertEqual(major, 22)
        self.assertGreaterEqual((minor, patch), (24, 0))
        hashes = dict(re.findall(r"(amd64|arm64)\) node_arch=\w+; node_sha256=([0-9a-f]{64}) ;;", replace))
        self.assertEqual(sorted(hashes), ["amd64", "arm64"])
        self.assertNotEqual(hashes["amd64"], hashes["arm64"])
        self.assertIn("amd64) node_arch=x64;", replace)
        self.assertIn("arm64) node_arch=arm64;", replace)
        # Checked against the pinned hash before anything is replaced; the
        # checksum is never fetched.
        check = replace.index("| sha256sum -c -")
        self.assertLess(replace.index("curl "), check)
        self.assertLess(check, replace.index("rm -rf /usr/local/bin/node "))
        self.assertLess(replace.index("rm -rf /usr/local/bin/node "), replace.index("tar -xzf "))
        self.assertNotIn("SHASUMS", replace)
        for removed in ("/usr/local/bin/npm", "/usr/local/bin/npx", "/usr/local/lib/node_modules/npm",
                        "/usr/local/lib/node_modules/corepack"):
            self.assertIn(removed, replace[replace.index("rm -rf /usr/local/bin/node "):replace.index("tar -xzf ")])
        # Replaced, not shadowed: one node, npm and npx on PATH, the new one.
        self.assertIn('test "${found}" = "/usr/local/bin/${tool}"', replace)
        self.assertIn('test "$(node --version)" = "v${node_version}"', replace)
        # The base must not have installed global npm packages that would be lost.
        self.assertIn('npm|corepack) ;; *) echo "the base installs ${global} with npm"', replace)
        self.assertLess(self.text.index("tar -xzf "), self.text.index("USER agent"))
        self.assertLess(self.text.index("codex --version"), self.text.index("npm ci --ignore-scripts"))
        self.assertIn("node_version: process.version", (CONTEXT / "smoke.cjs").read_text())

    def test_rust_build_prerequisites_are_installed_and_proven_offline(self):
        # The worker installs no system packages when it prepares a Rust
        # toolchain (AGENT-106), so the template must carry what rustc links
        # through: Docker's Claude template ships cc but not pkg-config.
        install = self.text.index("apt-get install -y --no-install-recommends \\\n      build-essential pkg-config;")
        self.assertLess(self.text.index("USER agent"), install)
        self.assertLess(self.text.index("sudo apt-get update;"), install)
        self.assertLess(install, self.text.index("Dpkg::Options::=--force-confold upgrade;"))
        smoke = self.text[self.text.index("RUN --network=none"):]
        smoke = smoke[:smoke.index("\n\n")]
        # A C program is compiled, linked and run, and pkg-config runs, with
        # no network, before Chromium's smoke test.
        compile_ = smoke.index('cc -o "${check}/main" "${check}/main.c";')
        self.assertLess(compile_, smoke.index('"${check}/main";'))
        self.assertLess(smoke.index("pkg-config --version;"), smoke.index("node smoke.cjs"))
        script = (CONTEXT / "smoke.cjs").read_text()
        self.assertIn("cc_version: execFileSync('cc', ['--version']", script)
        self.assertIn("pkg_config_version: execFileSync('pkg-config', ['--version']", script)

    def test_ubuntu_node_is_purged_and_replaced_like_any_other(self):
        # Docker's Claude template installs Node.js and npm as Ubuntu packages;
        # Ubuntu's npm 9.2.0 brings node-* packages that validation run
        # 51646887492 flagged. They are purged, exactly the listed set, and
        # the pinned release is installed on either base.
        node = self.text[self.text.index("    ubuntu_node=; \\\n"):self.text.index("node_version=")]
        self.assertIn("dpkg -S /usr/bin/node | grep -q '^nodejs: '", node)
        purge = re.search(r"grep -E '\^\(([^)]+)\)\(:\[a-z0-9\]\+\)\?\$'", node).group(1).split("|")
        self.assertEqual(purge, ["nodejs", "npm", "node-.+", "libnode[0-9]+", "libnode-dev", "libjs-util",
                                 "eslint", "handlebars", "terser", "webpack"])
        self.assertIn('apt-get -y purge $(cat "${packages}/purge");', node)
        self.assertIn('comm -23 "${packages}/before" "${packages}/after" | cmp -s - "${packages}/purge"', node)
        self.assertNotIn("autoremove", self.text)
        self.assertIn("if command -v node || command -v npm || command -v npx; then", node)
        # Nothing keeps Ubuntu's Node.js or skips the pinned installs.
        self.assertNotIn("exit 0", self.text)
        self.assertLess(self.text.index("ubuntu_node=1;"), self.text.index('tar -xzf "${download}/${node_tarball}"'))
        # Either base's agent CLI must start before anything is installed.
        self.assertIn("if command -v codex > /dev/null; then codex --version; else claude --version; fi;", self.text)

    def test_pebble_is_removed(self):
        # Docker's Claude template carries Canonical's Pebble outside apt, a
        # Go binary the same validation run flagged, and nothing starts it.
        removal = self.text[self.text.index("if [ -e /usr/bin/pebble ]; then"):]
        removal = removal[:removal.index("\n\n")]
        self.assertIn("rm -f /usr/bin/pebble;", removal)
        self.assertIn("if dpkg -S /usr/bin/pebble > /dev/null 2>&1; then", removal)
        self.assertIn("if command -v pebble; then", removal)
        self.assertIn("grep -rlsF pebble /etc/sandbox-persistent.sh", removal)
        self.assertLess(self.text.index("rm -f /usr/bin/pebble;"), self.text.index("USER agent"))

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
        self.assertEqual(versions, ["1.66.1"])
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
