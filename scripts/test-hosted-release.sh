#!/usr/bin/env bash
# Execute the actual release step against a fake App Platform API.
set -euo pipefail
fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
export fixture
export DO_API=https://example.invalid DO_APP_ID=example DIGITALOCEAN_ACCESS_TOKEN=fixture
export NEW_URL=https://example.invalid/archive NEW_SHA256=fixture-digest
export GITHUB_REF_NAME=v1.20.1 GITHUB_STEP_SUMMARY="$fixture/summary"
sed -n '/^      - name: Update backend settings and wait for deployment/,$p' .github/workflows/release.yml |
  sed '1,/^        run: |$/d;s/^          //' > "$fixture/step"
grep -q 'old_version=' "$fixture/step"
cat > "$fixture/curl" <<'STUB'
#!/usr/bin/env bash
set -eu
case " $* " in
  *" -X PUT "*)
    if [[ -f "$fixture/deny" ]]; then
      echo 'curl: (22) HTTP 403' >&2
      exit 22
    fi
    body="${!#}"
    jq '.spec' "${body#@}" > "$fixture/submitted"
    echo '{"app":{"pending_deployment":{"id":"new"}}}' ;;
  *"/deployments/new "*) echo '{"deployment":{"phase":"ACTIVE"}}' ;;
  *) jq '{app:{spec:.}}' "$fixture/spec" ;;
esac
STUB
chmod +x "$fixture/curl"
export PATH="$fixture:$PATH"
cat > "$fixture/spec" <<'SPEC'
{"services":[{"name":"backend","envs":[
  {"key":"HOSTED_AGENTS_AGENT_DOWNLOAD_URL","value":"https://example.invalid/archive","scope":"RUN_AND_BUILD_TIME","type":"GENERAL"},
  {"key":"HOSTED_AGENTS_AGENT_SHA256","value":"fixture-digest","scope":"RUN_AND_BUILD_TIME","type":"GENERAL"},
  {"key":"AGENT_LATEST_VERSION","value":"1.19.4","scope":"RUN_AND_BUILD_TIME","type":"GENERAL"},
  {"key":"OTHER","type":"SECRET","value":"EV[fixture]"}
]}]}
SPEC
bash "$fixture/step"
jq '.services[0].envs[2].value = "1.20.1"' "$fixture/spec" | cmp - "$fixture/submitted"
mv "$fixture/submitted" "$fixture/spec"
bash "$fixture/step"
test ! -e "$fixture/submitted"
export GITHUB_REF_NAME=v1.21.0-rc.1 NEW_URL=https://example.invalid/rc
bash "$fixture/step"
jq '.services[0].envs[0].value = "https://example.invalid/rc"' "$fixture/spec" | cmp - "$fixture/submitted"
touch "$fixture/deny"
if bash "$fixture/step" >"$fixture/log" 2>&1; then exit 1; fi
grep -q '403' "$fixture/log"
grep -q 'failed to update app settings' "$fixture/log"
if grep -Fq 'EV[fixture]' "$fixture/log"; then exit 1; fi
rm "$fixture/deny" "$fixture/submitted"
jq '.services += .services' "$fixture/spec" > "$fixture/duplicate"
mv "$fixture/duplicate" "$fixture/spec"
if bash "$fixture/step" >"$fixture/log" 2>&1; then exit 1; fi
grep -q 'Expected exactly one component' "$fixture/log"
test ! -e "$fixture/submitted"
echo 'Hosted release tests passed'
