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
ARG CODEX_VERSION=0.180.0
ARG CLAUDE_CODE_VERSION=2.1.251
ARG NPM_VERSION=12.0.1
ARG NPM_BRACE_EXPANSION_VERSION=5.0.11
ARG NPM_HTTP_CACHE_SEMANTICS_VERSION=4.3.0
ARG NPM_IP_ADDRESS_VERSION=10.3.1
# tar stays on 7.x: npm pipes into tar.x() as a stream, which tar 8 removed
# (AGENT-25). The smoke install below fails the build if a patch breaks npm.
ARG NPM_TAR_VERSION=7.5.24
ARG NPM_UNDICI_VERSION=6.29.1
RUN test -n "${CODEX_VERSION}" \
    && test -n "${CLAUDE_CODE_VERSION}" \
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
    && npm install --global "@openai/codex@${CODEX_VERSION}" \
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

COPY --from=builder /source/target/release/rustgrid-agent /usr/local/bin/rustgrid-agent

USER 65532:65532
WORKDIR /var/lib/rustgrid-agent
ENV RUSTGRID_AGENT_LOG=json
VOLUME ["/var/lib/rustgrid-agent/workspaces"]
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/rustgrid-agent"]
CMD ["--config", "/etc/rustgrid-agent/agent.json", "watch", "--once"]
HEALTHCHECK --interval=30s --timeout=10s --start-period=20s --retries=3 \
  CMD ["/usr/local/bin/rustgrid-agent", "--config", "/etc/rustgrid-agent/agent.json", "status", "--json"]
