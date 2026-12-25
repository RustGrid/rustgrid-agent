ARG RUST_BUILDER_IMAGE=rust:1.94-bookworm
ARG NODE_RUNTIME_IMAGE=node:24.24.0-trixie-slim
FROM ${RUST_BUILDER_IMAGE} AS builder
WORKDIR /source
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY src ./src
# install.rs embeds the Claude Code command and settings templates.
COPY packaging/claude-code ./packaging/claude-code
COPY README.md LICENSE ./
RUN cargo build --locked --release

FROM ${NODE_RUNTIME_IMAGE} AS runtime
# The Codex CLI for Codex on the OpenAI key (AGENT-108), installed off PATH
# under /opt/codex-openai: a run whose signed policy pins this version runs it.
ARG CODEX_VERSION=0.180.0
# The Codex CLI on PATH, which every other Codex run uses. Codex 0.180.0
# sends tools xAI refuses (`namespace` tools `goals` and `message_user`), so
# PATH keeps the CLI that runs on both the OpenAI and the xAI route.
ARG CODEX_PATH_VERSION=0.144.4
ARG CLAUDE_CODE_VERSION=2.1.251
ARG NPM_VERSION=12.0.1
ARG NPM_BRACE_EXPANSION_VERSION=5.0.11
ARG NPM_HTTP_CACHE_SEMANTICS_VERSION=4.3.0
ARG NPM_IP_ADDRESS_VERSION=10.3.1
# tar stays on 7.x: npm pipes into tar.x() as a stream, which tar 8 removed
# (AGENT-25). The smoke install below fails the build if a patch breaks npm.
ARG NPM_TAR_VERSION=7.5.24
ARG NPM_UNDICI_VERSION=6.29.1
RUN test -n "${CLAUDE_CODE_VERSION}" \
    && test -n "${NPM_VERSION}" \
    && test -n "${NPM_BRACE_EXPANSION_VERSION}" \
    && test -n "${NPM_HTTP_CACHE_SEMANTICS_VERSION}" \
    && test -n "${NPM_IP_ADDRESS_VERSION}" \
    && test -n "${NPM_TAR_VERSION}" \
    && test -n "${NPM_UNDICI_VERSION}" \
    && apt-get update \
    && apt-get upgrade --no-install-recommends -y \
    && apt-get install --no-install-recommends -y ca-certificates git tini \
    && npm install --global "npm@${NPM_VERSION}" \
    && npm install --global "@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}" \
    && npm install --prefix /tmp/npm-security-patches --ignore-scripts --no-audit --no-fund \
      "brace-expansion@${NPM_BRACE_EXPANSION_VERSION}" \
      "http-cache-semantics@${NPM_HTTP_CACHE_SEMANTICS_VERSION}" \
      "ip-address@${NPM_IP_ADDRESS_VERSION}" \
      "tar@${NPM_TAR_VERSION}" \
      "undici@${NPM_UNDICI_VERSION}" \
    && rm -rf \
      /usr/local/lib/node_modules/npm/node_modules/brace-expansion \
      /usr/local/lib/node_modules/npm/node_modules/http-cache-semantics \
      /usr/local/lib/node_modules/npm/node_modules/ip-address \
      /usr/local/lib/node_modules/npm/node_modules/tar \
      /usr/local/lib/node_modules/npm/node_modules/undici \
    && cp -a \
      /tmp/npm-security-patches/node_modules/brace-expansion \
      /usr/local/lib/node_modules/npm/node_modules/brace-expansion \
    && cp -a \
      /tmp/npm-security-patches/node_modules/http-cache-semantics \
      /usr/local/lib/node_modules/npm/node_modules/http-cache-semantics \
    && cp -a \
      /tmp/npm-security-patches/node_modules/ip-address \
      /usr/local/lib/node_modules/npm/node_modules/ip-address \
    && cp -a \
      /tmp/npm-security-patches/node_modules/tar \
      /usr/local/lib/node_modules/npm/node_modules/tar \
    && cp -a \
      /tmp/npm-security-patches/node_modules/undici \
      /usr/local/lib/node_modules/npm/node_modules/undici \
    && test "$(node -p "require('/usr/local/lib/node_modules/npm/node_modules/brace-expansion/package.json').version")" = "${NPM_BRACE_EXPANSION_VERSION}" \
    && test "$(node -p "require('/usr/local/lib/node_modules/npm/node_modules/http-cache-semantics/package.json').version")" = "${NPM_HTTP_CACHE_SEMANTICS_VERSION}" \
    && test "$(node -p "require('/usr/local/lib/node_modules/npm/node_modules/ip-address/package.json').version")" = "${NPM_IP_ADDRESS_VERSION}" \
    && test "$(node -p "require('/usr/local/lib/node_modules/npm/node_modules/tar/package.json').version")" = "${NPM_TAR_VERSION}" \
    && test "$(node -p "require('/usr/local/lib/node_modules/npm/node_modules/undici/package.json').version")" = "${NPM_UNDICI_VERSION}" \
    && npm install --prefix /tmp/npm-smoke --ignore-scripts --no-audit --no-fund "is-number@7.0.0" \
    && test "$(node -p "require('/tmp/npm-smoke/node_modules/is-number/package.json').version")" = "7.0.0" \
    && rm -rf /tmp/npm-smoke /tmp/npm-security-patches \
    && npm cache clean --force \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 65532 rustgrid-agent \
    && useradd --uid 65532 --gid 65532 --home-dir /var/lib/rustgrid-agent --create-home --shell /usr/sbin/nologin rustgrid-agent \
    && install -d -o rustgrid-agent -g rustgrid-agent /var/lib/rustgrid-agent/workspaces /etc/rustgrid-agent

# Each Codex CLI is the npm registry's tarball for this platform, checked
# against the sha512 integrity the registry lists for it, pinned here, and
# unpacked directly: no npm install or install script runs. A version with
# no pinned integrity fails the build.
RUN set -eu; \
    case "$(dpkg --print-architecture)" in \
      amd64) codex_arch=x64; codex_target=x86_64-unknown-linux-musl ;; \
      arm64) codex_arch=arm64; codex_target=aarch64-unknown-linux-musl ;; \
      *) echo "no Codex CLI for $(dpkg --print-architecture)" >&2; exit 1 ;; \
    esac; \
    codex_integrity() { \
      case "$1-linux-${codex_arch}" in \
        0.144.4-linux-x64) echo sha512-2jxrmV6+/7eBNdg5uhhmOEPFu2o28eYY/ClLzWhSBHH8uo3f2KA1z9JQcVtwlbToW03nEPlEzYNYfCF1UBqsVQ== ;; \
        0.144.4-linux-arm64) echo sha512-OlKx65579OwIzech9Tt3OUH9+hFZfFrCBP1hL2MudnMIoNr1+cFZjB5YIj5MWMRoBD+K5W3wdBIpQSH855b5Sg== ;; \
        0.180.0-linux-x64) echo sha512-J4NDVus5omTCK+onN+a8KFUcXmP2ddc3FB/FPikrGQfIU5eJyMZ/5gu5bvp49+9pbbvx2YwO6VDMqmT+arcyQg== ;; \
        0.180.0-linux-arm64) echo sha512-8biBqj5XLrjfB1PKB5/WlZjKUGhQ8koRBVi5CIRwg97ZXlcd039vizJ3gOfr/3z/0sUaI+9Rx8GVEtS+fsQ5sA== ;; \
        *) echo "no pinned npm integrity for Codex $1 on linux-${codex_arch}" >&2; return 1 ;; \
      esac; \
    }; \
    install_codex() { \
      integrity="$(codex_integrity "$1")"; \
      sha512="$(printf '%s' "${integrity#sha512-}" | base64 -d | od -An -v -tx1 | tr -d ' \n')"; \
      test "${#sha512}" -eq 128; \
      download="$(mktemp -d)"; \
      (cd "${download}" && npm pack --ignore-scripts --silent "@openai/codex@$1-linux-${codex_arch}" >/dev/null); \
      tarball="openai-codex-$1-linux-${codex_arch}.tgz"; \
      (cd "${download}" && printf '%s  %s\n' "${sha512}" "${tarball}" | sha512sum -c -); \
      install -d -m 0755 "$2"; \
      tar -xzf "${download}/${tarball}" -C "$2" --strip-components=3 --no-same-owner \
        "package/vendor/${codex_target}"; \
      rm -rf "${download}"; \
      test "$("$2/bin/codex" --version)" = "codex-cli $1"; \
    }; \
    install_codex "${CODEX_PATH_VERSION}" /opt/codex; \
    ln -s /opt/codex/bin/codex /usr/local/bin/codex; \
    if [ "${CODEX_VERSION}" != "${CODEX_PATH_VERSION}" ]; then \
      install_codex "${CODEX_VERSION}" /opt/codex-openai; \
    fi; \
    npm cache clean --force; \
    test "$(codex --version)" = "codex-cli ${CODEX_PATH_VERSION}"

COPY --from=builder /source/target/release/rustgrid-agent /usr/local/bin/rustgrid-agent

USER 65532:65532
WORKDIR /var/lib/rustgrid-agent
ENV RUSTGRID_AGENT_LOG=json
# Codex CLIs besides the one on PATH, for runs whose policy names their version.
ENV RUSTGRID_CODEX_EXECUTABLES=/opt/codex-openai/bin/codex
VOLUME ["/var/lib/rustgrid-agent/workspaces"]
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/rustgrid-agent"]
CMD ["--config", "/etc/rustgrid-agent/agent.json", "watch", "--once"]
HEALTHCHECK --interval=30s --timeout=10s --start-period=20s --retries=3 \
  CMD ["/usr/local/bin/rustgrid-agent", "--config", "/etc/rustgrid-agent/agent.json", "status", "--json"]
