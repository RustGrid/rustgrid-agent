#!/usr/bin/env bash
# The checks that decide whether a published sandbox template is approved,
# kept in one place so that what the workflow runs, what it prints and what
# docs/operations.md tells an operator to run cannot drift apart.
#
#   command <image@sha256:digest> <owner/repository>
#       Print the one attestation check, as a command an operator can paste.
#   attestation <image@sha256:digest> <owner/repository>
#       Run exactly that command.
#   index <amd64 digest> <arm64 digest>
#       Read an image index (the raw manifest) on standard input and succeed
#       only if it holds exactly those two images, one per platform.
set -euo pipefail

WORKFLOW=.github/workflows/sandbox-template.yml
SOURCE_REF=refs/heads/main

refuse() {
  echo "Not approved: $*" >&2
  exit 1
}

# The single definition of the attestation check: the artifact must have been
# attested by this workflow, run from main, in this repository.
attestation_command() {
  local subject="$1" repository="$2"
  check=(gh attestation verify "oci://${subject}"
    --repo "${repository}"
    --signer-workflow "${repository}/${WORKFLOW}"
    --source-ref "${SOURCE_REF}")
}

case "${1:-}" in
  command)
    test "$#" -eq 3 || refuse "usage: $0 command <image@digest> <owner/repository>"
    attestation_command "$2" "$3"
    echo "${check[*]}"
    ;;
  attestation)
    test "$#" -eq 3 || refuse "usage: $0 attestation <image@digest> <owner/repository>"
    [[ "$2" =~ ^[a-z0-9][a-z0-9._/-]*@sha256:[0-9a-f]{64}$ ]] || refuse "$2 is not an image pinned by digest"
    [[ "$3" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || refuse "$3 is not a repository"
    attestation_command "$2" "$3"
    "${check[@]}"
    ;;
  index)
    test "$#" -eq 3 || refuse "usage: $0 index <amd64 digest> <arm64 digest> < index.json"
    for digest in "$2" "$3"; do
      [[ "${digest}" =~ ^sha256:[0-9a-f]{64}$ ]] || refuse "a platform digest is missing"
    done
    test "$2" != "$3" || refuse "both platforms have the same digest"
    # The descriptors are compared as a list, in the order amd64, arm64 after
    # sorting, never folded into a map: a duplicate, a third entry (another
    # platform, an attestation manifest, an unknown platform) or a missing
    # one changes the list and is refused.
    jq -e --arg amd64 "$2" --arg arm64 "$3" '
      def image: . == "application/vnd.oci.image.manifest.v1+json"
                 or . == "application/vnd.docker.distribution.manifest.v2+json";
      type == "object"
      and (.mediaType == "application/vnd.oci.image.index.v1+json"
           or .mediaType == "application/vnd.docker.distribution.manifest.list.v2+json")
      and (.manifests | type == "array" and length == 2)
      and (.manifests | all(type == "object" and (.mediaType | image)
                            and (.platform | type == "object")
                            and (.platform | keys - ["architecture", "os", "variant"] == [])
                            and ((.annotations // {}) == {})))
      and ([.manifests[] | {os: .platform.os, architecture: .platform.architecture,
                            variant: (.platform.variant // null), digest}]
           | sort_by(.architecture)
           | . == [{os: "linux", architecture: "amd64", variant: null, digest: $amd64},
                   {os: "linux", architecture: "arm64", variant: null, digest: $arm64}]
             or . == [{os: "linux", architecture: "amd64", variant: null, digest: $amd64},
                      {os: "linux", architecture: "arm64", variant: "v8", digest: $arm64}])
    ' > /dev/null 2>&1 || refuse "the template does not hold exactly the two validated images, one per platform"
    echo "The template holds exactly linux/amd64 $2 and linux/arm64 $3."
    ;;
  *)
    refuse "usage: $0 command|attestation|index ..."
    ;;
esac
