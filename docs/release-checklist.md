# Release checklist

## Before artifact publication

- [ ] Version and `CHANGELOG.md` are updated.
- [ ] CI, dependency policy, secret scan, and container build pass.
- [ ] The `production-release` environment accepts only `v*` tags, requires an
      independent reviewer, disables self-approval and admin bypass, and contains
      the reviewed release variables.
- [ ] `HOMEBREW_TAP_TOKEN` is a fine-grained token limited to
      `RustGrid/homebrew-tap` with Contents read/write access.
- [ ] Sandbox template is pinned by verified digest and effective network policy is reviewed.
- [ ] Security and compatibility impacts are documented.
- [ ] Release notes include known limitations and rollback instructions.

## After artifact publication

- [ ] Source package and release binaries install and report the tagged version.
- [ ] Checksums, SPDX SBOM, signatures/attestations, and Homebrew formula are attached.
- [ ] Container image is pinned by digest, scanned, signed/attested, and runs as non-root.
- [ ] The formula passes audit, source install, and test in the public tap.
- [ ] For stable releases, download `agent-release.json` from the reviewed
      workflow and submit the backend change described below.

## Before production deployment

- [ ] `docs/staging-certification.md` is completed against the exact image digest.
- [ ] Evidence includes run IDs, PR URLs, ordered events, sanitized logs, and resource-limit results.
- [ ] Evidence includes concurrent isolation, orphan cleanup, secret-argv inspection, and workspace-quota termination.
- [ ] The release candidate has operated in staging for the agreed soak period without unresolved P0/P1 findings.
- [ ] Rollback to the previous image has been exercised.
- [ ] An operator and security reviewer approve promotion.

The protected GitHub workflow publishes immutable artifacts but does not deploy
a worker. A maintainer may approve artifact publication after the first section
is complete. The production section is evaluated later against the published
image digest and must be complete before that image is deployed.

## Hosted agent rollout

After the approved release products pass, the hosted job verifies the Linux
archive checksum and signed provenance against the tag, source commit and
release workflow. Stable releases produce a workflow artifact containing
`agent-release.json`. Publication alone does not deploy the hosted agent.

1. Copy the file to `crates/ticket-app/src/config/agent-release.json` in
   RustGrid/rustgrid. If unchanged, confirm the active deployment already
   contains that revision. Do not trigger an empty rollout.
2. Run `bash scripts/verify-agent-release.sh` there and submit the file for
   independent review. Confirm the previous and proposed versions and digest.
3. Merge after backend CI passes. App Platform deploys main automatically.
   Verify the ACTIVE source commit and the version and checksum in the
   startup log named `using reviewed hosted agent release`.
4. To roll back, revert the release file through the same review process.

This avoids rewriting the full app spec, including its managed database
binding. The separate diagnostic uses the existing production environment
credential and app ID only when explicitly dispatched and approved.

### Verify hosted update access after a 403

A retry that finds the current settings exercises only read access. To check
the update path, use the **Verify hosted update access** workflow. It can
redeploy the current backend. It never requests a source refresh.

1. Point a new `v-check-hosted-<short-commit>` tag at the reviewed merge on
   main. These tags are excluded from artifact publication and match the
   existing production environment's tag restriction.
2. Confirm the app is idle and the configured and active specs agree. Run
   the workflow manually on that tag with the current active deployment UUID.
3. Have the independent production reviewer check the tag and UUID before
   approval. The check submits the unchanged spec once, then verifies the
   active configuration. A GET failure and a PUT failure are reported separately.
4. If the check fails, inspect the app before any retry. Keep API credentials
   and app specs out of logs. Do not retry by changing the release tag.
