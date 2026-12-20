# RustGrid sandbox template with one Playwright version's Chromium installed.
#
# Docker's sandbox template plus the Chromium that PLAYWRIGHT_VERSION pins
# and the OS packages it needs, so a Docker Sandbox created from this image
# does not download a browser. The base's own apt packages are brought up to
# date from its configured apt sources, so the image does not carry security
# fixes that were published after the base was built; nothing else in the
# base changes. Built and published
# only by .github/workflows/sandbox-template.yml; see docs/operations.md.
#
# The build context is this directory alone: no repository code, no secret.
# Every argument is required and none has a default, so nothing is built from
# a tag or from an unreviewed version by accident.

# The base, pinned by digest: `<repository>@sha256:<64 hex>`.
ARG SANDBOX_TEMPLATE
FROM ${SANDBOX_TEMPLATE}

ARG SANDBOX_TEMPLATE
# The exact Playwright version; versions/<version>/ must exist.
ARG PLAYWRIGHT_VERSION
# The directory Playwright installs that version's Chromium into, such as
# `chromium-1228`. The build fails if the installer creates another one.
ARG CHROMIUM_REVISION_DIR
# The base's operating system as Playwright names it, such as `ubuntu26.04`.
ARG BASE_OS

# Where the browsers live. Not exported as PLAYWRIGHT_BROWSERS_PATH: a
# sandbox uses it only when the worker points a matching repository at it.
ARG BROWSERS_PATH=/opt/rustgrid/ms-playwright
ARG INSTALLER=/opt/rustgrid/playwright-installer
# Set by the builder: the platform of this image, which is the platform of
# the sandbox's Linux guest, never that of the worker's host.
ARG TARGETOS
ARG TARGETARCH

USER root
RUN set -eu; \
    printf '%s\n' "${SANDBOX_TEMPLATE}" | grep -Eq '^[a-z0-9][a-z0-9._/:-]*@sha256:[0-9a-f]{64}$' \
      || { echo "SANDBOX_TEMPLATE must be pinned as <repository>@sha256:<64 hex digits>" >&2; exit 1; }; \
    printf '%s\n' "${PLAYWRIGHT_VERSION}" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' \
      || { echo "PLAYWRIGHT_VERSION must be an exact version such as 1.61.1" >&2; exit 1; }; \
    printf '%s\n' "${CHROMIUM_REVISION_DIR}" | grep -Eq '^chromium-[0-9]+$' \
      || { echo "CHROMIUM_REVISION_DIR must name Playwright's Chromium directory, such as chromium-1228" >&2; exit 1; }; \
    test "${BROWSERS_PATH}" = /opt/rustgrid/ms-playwright; \
    . /etc/os-release; \
    test "${ID}${VERSION_ID}" = "${BASE_OS}" \
      || { echo "the base is ${ID}${VERSION_ID}, not ${BASE_OS}" >&2; exit 1; }; \
    test "${TARGETOS}" = linux; \
    case "${TARGETARCH}" in amd64|arm64) ;; *) echo "unsupported platform ${TARGETOS}/${TARGETARCH}" >&2; exit 1 ;; esac; \
    test "$(dpkg --print-architecture)" = "${TARGETARCH}" \
      || { echo "the base is $(dpkg --print-architecture), not ${TARGETARCH}" >&2; exit 1; }; \
    test "$(id -u agent)" -ne 0; \
    install -d -o agent -g agent -m 0755 /opt/rustgrid "${BROWSERS_PATH}" "${INSTALLER}"

# The installer, pinned by npm integrity hashes in the lockfile.
COPY --chown=agent:agent versions/${PLAYWRIGHT_VERSION}/package.json versions/${PLAYWRIGHT_VERSION}/package-lock.json smoke.cjs ${INSTALLER}/

# Installed by the image's non-root user with Playwright's own installer,
# which uses the template's passwordless sudo for the OS packages. Then the
# packages already installed get the fixes released since the base was built
# (`apt-get upgrade` installs and removes nothing, and keeps the base's
# configuration files); the smoke test below runs on the result.
USER agent
RUN set -eu; \
    cd "${INSTALLER}"; \
    npm ci --ignore-scripts --no-audit --no-fund; \
    test "$(node -p "require('playwright/package.json').version")" = "${PLAYWRIGHT_VERSION}"; \
    test "$(node -p "require('playwright-core/package.json').version")" = "${PLAYWRIGHT_VERSION}"; \
    PLAYWRIGHT_BROWSERS_PATH="${BROWSERS_PATH}" DEBIAN_FRONTEND=noninteractive \
      ./node_modules/.bin/playwright install --with-deps chromium; \
    sudo apt-get update; \
    sudo DEBIAN_FRONTEND=noninteractive apt-get -y \
      -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold upgrade; \
    test -d "${BROWSERS_PATH}/${CHROMIUM_REVISION_DIR}"; \
    found="$(find "${BROWSERS_PATH}" -mindepth 1 -maxdepth 1 -type d -name 'chromium-*' | wc -l)"; \
    test "${found}" -eq 1 \
      || { echo "expected only ${CHROMIUM_REVISION_DIR}, found ${found} Chromium directories" >&2; exit 1; }; \
    sudo apt-get clean; \
    sudo rm -rf /var/lib/apt/lists/*; \
    rm -rf "${HOME}/.npm"

# The smoke test: Chromium starts headless and renders a page, with the
# network taken away, or the image is not built. It leaves a record of what
# the image holds in /opt/rustgrid/sandbox-playwright.json. The installer
# goes afterwards: it was only needed to install and to prove the launch, and
# a repository's own Playwright of the same version starts these browsers.
RUN --network=none set -eu; \
    cd "${INSTALLER}"; \
    SANDBOX_TEMPLATE="${SANDBOX_TEMPLATE}" PLAYWRIGHT_VERSION="${PLAYWRIGHT_VERSION}" \
    CHROMIUM_REVISION_DIR="${CHROMIUM_REVISION_DIR}" BASE_OS="${BASE_OS}" \
    GUEST_PLATFORM="${TARGETOS}/${TARGETARCH}" \
    PLAYWRIGHT_BROWSERS_PATH="${BROWSERS_PATH}" SANDBOX_RECORD=/opt/rustgrid/sandbox-playwright.json \
      node smoke.cjs; \
    cd /; \
    rm -rf "${INSTALLER}"

LABEL org.opencontainers.image.title="rustgrid-agent-sandbox-playwright" \
      org.opencontainers.image.description="Docker sandbox template with one Playwright version's Chromium installed" \
      com.rustgrid.sandbox.base-template="${SANDBOX_TEMPLATE}" \
      com.rustgrid.sandbox.base-os="${BASE_OS}" \
      com.rustgrid.sandbox.platform="${TARGETOS}/${TARGETARCH}" \
      com.rustgrid.sandbox.playwright-version="${PLAYWRIGHT_VERSION}" \
      com.rustgrid.sandbox.chromium-revision-dir="${CHROMIUM_REVISION_DIR}" \
      com.rustgrid.sandbox.browsers-path="${BROWSERS_PATH}"
