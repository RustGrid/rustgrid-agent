#!/usr/bin/env bash
# Refuse to publish a sandbox template unless the deployment environment is
# protected: required reviewers, and deployments limited to the branch `main`
# and nothing else. Reads the environment through the GitHub API with `gh`
# (GH_TOKEN with "Actions: read") and fails closed: an environment that does
# not exist, cannot be read or answers in an unexpected shape is unprotected.
#
# usage: check-sandbox-template-environment.sh <owner/repository> <environment>
set -euo pipefail

refuse() {
  echo "Not publishing: $*" >&2
  exit 1
}

test "$#" -eq 2 || refuse "usage: $0 <owner/repository> <environment>"
repository="$1"
name="$2"
must="An owner must create it with required reviewers and deployments limited to the branch main before publishing."

environment="$(gh api "repos/${repository}/environments/${name}" 2> /dev/null)" \
  || refuse "the ${name} environment does not exist or cannot be read. ${must}"
jq -e --arg name "${name}" 'type == "object" and .name == $name' <<< "${environment}" > /dev/null 2>&1 \
  || refuse "the answer for the ${name} environment could not be understood."

reviewers="$(jq -r '[.protection_rules[]? | select(.type == "required_reviewers") | .reviewers[]?] | length' \
  <<< "${environment}" 2> /dev/null)" || refuse "the reviewers of ${name} could not be read."
[[ "${reviewers}" =~ ^[1-9][0-9]*$ ]] \
  || refuse "the ${name} environment has no required reviewers. ${must}"

jq -e '.deployment_branch_policy | type == "object"
       and .custom_branch_policies == true and .protected_branches == false' \
  <<< "${environment}" > /dev/null 2>&1 \
  || refuse "the ${name} environment is not limited to selected branches. ${must}"

policies="$(gh api "repos/${repository}/environments/${name}/deployment-branch-policies" 2> /dev/null)" \
  || refuse "the deployment branches of ${name} cannot be read. ${must}"
jq -e '.total_count == 1 and (.branch_policies | type == "array" and length == 1)
       and .branch_policies[0].name == "main" and .branch_policies[0].type == "branch"' \
  <<< "${policies}" > /dev/null 2>&1 \
  || refuse "the ${name} environment must allow deployments from the branch main and nothing else. ${must}"

echo "The ${name} environment has ${reviewers} required reviewer(s) and deploys from main only."
