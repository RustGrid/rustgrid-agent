# RustGrid sandbox template with one Playwright version's Chromium installed.
#
# Docker's sandbox template plus the Chromium that PLAYWRIGHT_VERSION pins
# and the OS packages it needs, so a Docker Sandbox created from this image
# does not download a browser. It also carries the C toolchain and pkg-config
# that Rust builds link through (Ubuntu's build-essential and pkg-config),
# because the worker installs no system packages when it prepares a Rust
# toolchain. The base may be Docker's Codex template or its Claude template. The base's own apt packages are brought up to
# date from its configured apt sources, so the image does not carry security
# fixes that were published after the base was built. Two things the base
# copied in outside apt change as well: its Go toolchain, its
# clipboard-bridge and (on the Claude template) its pebble are removed, its
# Node.js is replaced by a checksum-pinned official release (on the Claude
# template, Ubuntu's nodejs and npm packages are purged first), and that
# release's npm by a newer, integrity-pinned npm.
# Nothing else in the base changes. Built and published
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

# The base's Go toolchain goes: /usr/local/go and the two links the base puts
# on PATH for it. Nothing in a sandbox from this image needs it, and Docker
# built it outside apt, so the upgrade below cannot bring it up to date. The
# Docker, containerd and GitHub CLI programs the base installs as apt packages
# are Go programs too; they stay, and the apt upgrade below updates them.
RUN set -eu; \
    test "$(readlink /usr/local/bin/go)" = /usr/local/go/bin/go; \
    test "$(readlink /usr/local/bin/gofmt)" = /usr/local/go/bin/gofmt; \
    rm -f /usr/local/bin/go /usr/local/bin/gofmt; \
    rm -rf /usr/local/go; \
    for tool in go gofmt; do \
      if command -v "${tool}"; then echo "${tool} is still on PATH" >&2; exit 1; fi; \
    done

# The base's clipboard-bridge goes as well. Docker installs it outside apt as
# one Go binary, /usr/local/bin/clipboard-bridge, built with a Go release
# that has fixable vulnerabilities. The base wires it into nothing (no link,
# no environment variable, no start-up file; the entrypoint is `tini --` and
# the command `codex`), and neither the worker, its agent runs nor this
# image's smoke test call it. The build stops if a shell start-up file names it.
RUN set -eu; \
    test -f /usr/local/bin/clipboard-bridge; \
    rm -f /usr/local/bin/clipboard-bridge; \
    if command -v clipboard-bridge; then echo "clipboard-bridge is still on PATH" >&2; exit 1; fi; \
    if grep -rlsF clipboard-bridge /etc/sandbox-persistent.sh /etc/profile /etc/profile.d /etc/bash.bashrc \
         /etc/environment /home/agent/.bashrc /home/agent/.profile; then \
      echo "a shell start-up file above still names clipboard-bridge" >&2; exit 1; \
    fi

# Docker's Claude template also carries /usr/bin/pebble, Canonical's Pebble
# service manager, installed outside apt as one Go binary built with a Go
# release that has fixable vulnerabilities. Nothing in that base starts it or
# names it (its first process is a plain `sh -c ... sleep infinity`), so it
# goes the same way. The Codex template has no pebble.
RUN set -eu; \
    if [ -e /usr/bin/pebble ]; then \
      if dpkg -S /usr/bin/pebble > /dev/null 2>&1; then echo "/usr/bin/pebble belongs to an apt package" >&2; exit 1; fi; \
      rm -f /usr/bin/pebble; \
    fi; \
    if command -v pebble; then echo "pebble is still on PATH" >&2; exit 1; fi; \
    if grep -rlsF pebble /etc/sandbox-persistent.sh /etc/profile /etc/profile.d /etc/bash.bashrc \
         /etc/environment /home/agent/.bashrc /home/agent/.profile; then \
      echo "a shell start-up file above still names pebble" >&2; exit 1; \
    fi

# The base's Node.js (22.23.4, copied in outside apt with the npm it bundles)
# is replaced, not shadowed, by an official Node.js release from
# nodejs.org/dist, checked against the SHA-256 that release's SHASUMS256.txt
# lists for each tarball. The hashes are pinned here, never fetched while
# building, so a different file fails the build. The base installs no global
# npm packages (the Codex CLI is a standalone binary in ~/.codex), so nothing
# has to be reinstalled; the build stops if that is no longer true.
# Docker's Claude template instead installs Node.js and npm as Ubuntu's
# nodejs and npm packages, whose npm 9.2.0 brings node-* packages with
# fixable vulnerabilities (handlebars, pacote, @babel/traverse, fast-uri and
# others, in /usr/share/nodejs). Those are purged first: nodejs, npm, libnode,
# the node-* packages, and the five JavaScript tools that depend on nodejs
# (eslint, handlebars, terser, webpack, libjs-util). The build stops if the
# purge removes anything else, so a new dependent in a newer base is seen.
# The same pinned release is then installed on either base.
RUN set -eu; \
    ubuntu_node=; \
    if [ "$(command -v node)" = /usr/bin/node ]; then \
      dpkg -S /usr/bin/node | grep -q '^nodejs: ' \
        || { echo "the base's /usr/bin/node is not Ubuntu's nodejs package" >&2; exit 1; }; \
      ubuntu_node=1; \
      packages="$(mktemp -d)"; \
      dpkg-query -W -f '${binary:Package}\n' | sort > "${packages}/before"; \
      grep -E '^(nodejs|npm|node-.+|libnode[0-9]+|libnode-dev|libjs-util|eslint|handlebars|terser|webpack)(:[a-z0-9]+)?$' "${packages}/before" > "${packages}/purge"; \
      DEBIAN_FRONTEND=noninteractive apt-get -y purge $(cat "${packages}/purge"); \
      dpkg-query -W -f '${binary:Package}\n' | sort > "${packages}/after"; \
      comm -23 "${packages}/before" "${packages}/after" | cmp -s - "${packages}/purge" \
        || { echo "purging Ubuntu's Node.js did not remove exactly the Node.js packages listed above" >&2; exit 1; }; \
      rm -rf "${packages}"; \
      if command -v node || command -v npm || command -v npx; then echo "Ubuntu's Node.js is still on PATH" >&2; exit 1; fi; \
      rm -rf /var/lib/apt/lists/*; \
    fi; \
    node_version=22.24.0; \
    case "${TARGETARCH}" in \
      amd64) node_arch=x64; node_sha256=041b90ba23e6cdf953295aa9eb437e4eba1e161eb492d52b63c1860ae428a463 ;; \
      arm64) node_arch=arm64; node_sha256=c43161714546e5d65752727747aa2cec49248b03429bc26d406a8c1b097cee85 ;; \
    esac; \
    node_tarball="node-v${node_version}-linux-${node_arch}.tar.gz"; \
    if [ -z "${ubuntu_node}" ]; then \
      test "$(command -v node)" = /usr/local/bin/node; \
      test "$(readlink /usr/local/bin/npm)" = ../lib/node_modules/npm/bin/npm-cli.js; \
      test "$(readlink /usr/local/bin/npx)" = ../lib/node_modules/npm/bin/npx-cli.js; \
    fi; \
    for global in /usr/local/lib/node_modules/*; do \
      [ -e "${global}" ] || continue; \
      case "${global##*/}" in npm|corepack) ;; *) echo "the base installs ${global} with npm" >&2; exit 1 ;; esac; \
    done; \
    test -z "$(find /usr/local/share/npm-global -mindepth 1 ! -type d)" \
      || { echo "the base installs global npm packages in /usr/local/share/npm-global" >&2; exit 1; }; \
    download="$(mktemp -d)"; \
    curl -fsSL --proto '=https' --tlsv1.2 -o "${download}/${node_tarball}" \
      "https://nodejs.org/dist/v${node_version}/${node_tarball}"; \
    (cd "${download}" && printf '%s  %s\n' "${node_sha256}" "${node_tarball}" | sha256sum -c -); \
    rm -rf /usr/local/bin/node /usr/local/bin/npm /usr/local/bin/npx /usr/local/bin/corepack \
      /usr/local/lib/node_modules/npm /usr/local/lib/node_modules/corepack /usr/local/include/node \
      /usr/local/share/doc/node /usr/local/share/man/man1/node.1 /usr/local/share/systemtap/tapset/node.stp \
      /usr/local/CHANGELOG.md /usr/local/LICENSE /usr/local/README.md /tmp/node-compile-cache; \
    tar -xzf "${download}/${node_tarball}" -C /usr/local --strip-components=1 --no-same-owner; \
    rm -rf "${download}"; \
    for tool in node npm npx; do \
      found="$(IFS=:; for dir in ${PATH}; do if [ -x "${dir}/${tool}" ]; then echo "${dir}/${tool}"; fi; done)"; \
      test "${found}" = "/usr/local/bin/${tool}" \
        || { echo "expected only /usr/local/bin/${tool} on PATH, found: ${found}" >&2; exit 1; }; \
    done; \
    test "$(node --version)" = "v${node_version}"; \
    [ -n "${ubuntu_node}" ] || test "$(/usr/local/bin/nodejs --version)" = "v${node_version}"; \
    test "$(node -p process.execPath)" = /usr/local/bin/node; \
    test "$(npm --version)" = "$(node -p "require('/usr/local/lib/node_modules/npm/package.json').version")"; \
    npx --version > /dev/null

# Node.js 22.24.0 bundles npm 10.9.9, whose own dependencies have fixable
# vulnerabilities (cross-spawn, brace-expansion, pacote, sigstore, picomatch,
# ip-address). Its place is taken by npm 11.21.3, the newest npm 11 release,
# from the npm registry. The tarball is checked against the sha512 integrity
# the registry lists for it, pinned here and never fetched while building,
# before anything is replaced; a different file fails the build. npm 11 runs
# on Node.js 22.9.0 or newer. npm 12 also does, but turns off git and remote
# tarball dependencies by default, which repositories in a sandbox may use.
RUN set -eu; \
    npm_version=11.21.3; \
    npm_integrity=sha512-5Cf+jE+XctbhH/zjOOqXC+ity7eec/Tkk4Ql38tf6w+1htp2wYPHmE4c1R1Es3DY227Ac14+SLrlYJwkBicbTg==; \
    npm_tarball="npm-${npm_version}.tgz"; \
    npm_sha512="$(printf '%s' "${npm_integrity#sha512-}" | base64 -d | od -An -v -tx1 | tr -d ' \n')"; \
    test "${#npm_sha512}" -eq 128; \
    download="$(mktemp -d)"; \
    curl -fsSL --proto '=https' --tlsv1.2 -o "${download}/${npm_tarball}" \
      "https://registry.npmjs.org/npm/-/${npm_tarball}"; \
    (cd "${download}" && printf '%s  %s\n' "${npm_sha512}" "${npm_tarball}" | sha512sum -c -); \
    rm -rf /usr/local/lib/node_modules/npm; \
    install -d -m 0755 /usr/local/lib/node_modules/npm; \
    tar -xzf "${download}/${npm_tarball}" -C /usr/local/lib/node_modules/npm --strip-components=1 --no-same-owner; \
    rm -rf "${download}"; \
    test "$(readlink /usr/local/bin/npm)" = ../lib/node_modules/npm/bin/npm-cli.js; \
    test "$(readlink /usr/local/bin/npx)" = ../lib/node_modules/npm/bin/npx-cli.js; \
    test "$(npm --version)" = "${npm_version}"; \
    test "$(npx --version)" = "${npm_version}"; \
    test "$(node -p "require('/usr/local/lib/node_modules/npm/package.json').version")" = "${npm_version}"

# The installer, pinned by npm integrity hashes in the lockfile.
COPY --chown=agent:agent versions/${PLAYWRIGHT_VERSION}/package.json versions/${PLAYWRIGHT_VERSION}/package-lock.json smoke.cjs ${INSTALLER}/

# Installed by the image's non-root user with Playwright's own installer,
# which uses the template's passwordless sudo for the OS packages. Then
# build-essential and pkg-config are installed for Rust builds, without
# recommended packages, and the packages already installed get the fixes
# released since the base was built (`apt-get upgrade` installs and removes
# nothing, and keeps the base's configuration files); the smoke test below
# runs on the result. The base's agent CLI (codex or claude) must start.
USER agent
RUN set -eu; \
    cd "${INSTALLER}"; \
    if command -v codex > /dev/null; then codex --version; else claude --version; fi; \
    npm ci --ignore-scripts --no-audit --no-fund; \
    test "$(node -p "require('playwright/package.json').version")" = "${PLAYWRIGHT_VERSION}"; \
    test "$(node -p "require('playwright-core/package.json').version")" = "${PLAYWRIGHT_VERSION}"; \
    PLAYWRIGHT_BROWSERS_PATH="${BROWSERS_PATH}" DEBIAN_FRONTEND=noninteractive \
      ./node_modules/.bin/playwright install --with-deps chromium; \
    sudo apt-get update; \
    sudo DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      build-essential pkg-config; \
    sudo DEBIAN_FRONTEND=noninteractive apt-get -y \
      -o Dpkg::Options::=--force-confdef -o Dpkg::Options::=--force-confold upgrade; \
    test -d "${BROWSERS_PATH}/${CHROMIUM_REVISION_DIR}"; \
    found="$(find "${BROWSERS_PATH}" -mindepth 1 -maxdepth 1 -type d -name 'chromium-*' | wc -l)"; \
    test "${found}" -eq 1 \
      || { echo "expected only ${CHROMIUM_REVISION_DIR}, found ${found} Chromium directories" >&2; exit 1; }; \
    sudo apt-get clean; \
    sudo rm -rf /var/lib/apt/lists/*; \
    rm -rf "${HOME}/.npm"

# The smoke test, with the network taken away, or the image is not built:
# cc compiles and links a C program that then runs, pkg-config runs, and
# Chromium starts headless and renders a page. It leaves a record of what
# the image holds in /opt/rustgrid/sandbox-playwright.json. The installer
# goes afterwards: it was only needed to install and to prove the launch, and
# a repository's own Playwright of the same version starts these browsers.
RUN --network=none set -eu; \
    check="$(mktemp -d)"; \
    printf 'int main(void) { return 0; }\n' > "${check}/main.c"; \
    cc -o "${check}/main" "${check}/main.c"; \
    "${check}/main"; \
    rm -rf "${check}"; \
    pkg-config --version; \
    cd "${INSTALLER}"; \
    SANDBOX_TEMPLATE="${SANDBOX_TEMPLATE}" PLAYWRIGHT_VERSION="${PLAYWRIGHT_VERSION}" \
    CHROMIUM_REVISION_DIR="${CHROMIUM_REVISION_DIR}" BASE_OS="${BASE_OS}" \
    GUEST_PLATFORM="${TARGETOS}/${TARGETARCH}" \
    PLAYWRIGHT_BROWSERS_PATH="${BROWSERS_PATH}" SANDBOX_RECORD=/opt/rustgrid/sandbox-playwright.json \
      node smoke.cjs; \
    cd /; \
    rm -rf "${INSTALLER}"

LABEL org.opencontainers.image.title="rustgrid-agent-sandbox-playwright" \
      org.opencontainers.image.description="Docker sandbox template with one Playwright version's Chromium, a C toolchain and pkg-config installed" \
      com.rustgrid.sandbox.base-template="${SANDBOX_TEMPLATE}" \
      com.rustgrid.sandbox.base-os="${BASE_OS}" \
      com.rustgrid.sandbox.platform="${TARGETOS}/${TARGETARCH}" \
      com.rustgrid.sandbox.playwright-version="${PLAYWRIGHT_VERSION}" \
      com.rustgrid.sandbox.chromium-revision-dir="${CHROMIUM_REVISION_DIR}" \
      com.rustgrid.sandbox.browsers-path="${BROWSERS_PATH}"
