# Release checklist

## Before artifact publication

- [ ] Version and `CHANGELOG.md` are updated.
- [ ] CI, dependency policy, secret scan, and container build pass.
- [ ] The `production-release` environment accepts only `v*` tags, requires an
      independent reviewer, disables self-approval and admin bypass, and contains
      the reviewed release variables.
- [ ] `HOMEBREW_TAP_TOKEN` is a fine-grained token limited to
      `RustGrid/homebrew-tap` with Contents read/write access.
- [ ] `production-release` has the secret `DIGITALOCEAN_ACCESS_TOKEN` (a
      DigitalOcean token with custom scopes limited to App Platform read and
      update) and the variable `DO_APP_ID` (the backend's App Platform app id).
- [ ] Sandbox template is pinned by verified digest and effective network policy is reviewed.
- [ ] Security and compatibility impacts are documented.
- [ ] Release notes include known limitations and rollback instructions.

## After artifact publication

- [ ] Source package and release binaries install and report the tagged version.
- [ ] Checksums, SPDX SBOM, signatures/attestations, and Homebrew formula are attached.
- [ ] Container image is pinned by digest, scanned, signed/attested, and runs as non-root.
- [ ] The formula passes audit, source install, and test in the public tap.
- [ ] The "Roll out hosted agent to App Platform" job summary shows the new
      agent URL and SHA-256 and an `ACTIVE` deployment.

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

Approving a release in `production-release` also approves the hosted agent
rollout. After "Package and publish", the native binaries, and "Update Homebrew
tap" succeed, the "Roll out hosted agent to App Platform" job:

1. Downloads the published `rustgrid-agent-<version>-linux-x86_64.tar.gz` and
   its `.sha256`, and stops if the checksum is missing, is not a SHA-256, does
   not match the archive, or the archive does not match the attestation this
   workflow made for the tag (the digest the build produced).
2. Reads the live app spec (as `doctl apps spec get "$DO_APP_ID"` would) and
   finds the one component that already has
   `HOSTED_AGENTS_AGENT_DOWNLOAD_URL`. It sets
   `HOSTED_AGENTS_AGENT_DOWNLOAD_URL` and `HOSTED_AGENTS_AGENT_SHA256` there.
   Stable releases also set `AGENT_LATEST_VERSION` to the same version.
   Every other value, including encrypted `EV[...]` values, is sent back
   unchanged. `GITHUB_ACTIONS_AGENT_*` is not touched.
3. Updates the app (as `doctl apps update --spec` would) and waits up to 30
   minutes for the new deployment to reach `ACTIVE`.
4. Writes the previous and new URL and SHA-256, the component, and the
   deployment id to the job summary.

The job uses the DigitalOcean API with `curl` and `jq`, which are already on the
runner, instead of installing unpinned `doctl` or `yq` binaries. If the
settings are already current it does not redeploy.

If the deployment fails, is cancelled or superseded, or times out, the job fails
with the deployment id. App Platform keeps the previous deployment serving, and
the job puts the previous spec back; the summary says whether that worked.

The SHA-256 stays pinned in the settings. The backend does not resolve "latest"
itself, because a hash fetched from the same place as the archive protects far
less.

### Rollback

Set `HOSTED_AGENTS_AGENT_DOWNLOAD_URL` and `HOSTED_AGENTS_AGENT_SHA256` on the
backend component back to the "Previous" values from the job summary (or from
the previous release's Linux archive and `.sha256`) in the App Platform console
and deploy. Do the same if the summary says restoring the previous settings
failed. Never type the hash by hand; copy it from the published `.sha256`.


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
