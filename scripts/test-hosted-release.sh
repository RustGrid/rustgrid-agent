#!/usr/bin/env bash
# Execute the actual file generation step without network access.
set -euo pipefail
fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
workflow=.github/workflows/release.yml
if grep -Eq 'DIGITALOCEAN_ACCESS_TOKEN|api.digitalocean.com|DO_APP_ID' "$workflow"; then
  echo 'Agent publication must not access the production app' >&2
  exit 1
fi
grep -Fq -- '--source-digest "${GITHUB_SHA}"' "$workflow"
sed -n '/^      - name: Prepare reviewed backend release file/,/^      - name: Upload verified release file/p' "$workflow" |
  sed '1,/^        run: |$/d;$d;s/^          //' > "$fixture/step"
cd "$fixture"
export GITHUB_OUTPUT=out GITHUB_STEP_SUMMARY=summary GITHUB_REF_NAME=v1.20.1
export SHA256
SHA256=$(printf 'a%.0s' {1..64})
bash step
grep -qx 'ready=true' out
jq -e --arg sha "$SHA256" '. == {version:"1.20.1",sha256:$sha}' agent-release.json >/dev/null
mv agent-release.json expected
bash step
cmp agent-release.json expected
rm agent-release.json out
for tag in v1.21.0-rc.1 v1.0 v01.2.3; do
  GITHUB_REF_NAME="$tag" bash step
  test ! -f agent-release.json
  test ! -f out
done
if SHA256=invalid bash step; then exit 1; fi
test ! -f agent-release.json
test ! -f out
echo 'Hosted release tests passed'
