#!/usr/bin/env bash
# Release attestation for release.yml's `release` job: SHA256SUMS over every
# file of a release (ci/release-sboms.sh's SBOMs included), and a cosign
# keyless signature of it.
#
# Usage: ci/release-attest.sh DIST
#   DIST  the directory of release files; SHA256SUMS and
#         SHA256SUMS.sigstore.json are written into it
# ATTEST_SIGN=keyless signs with cosign through the GitHub Actions OIDC token
# (only in Actions, with `id-token: write`); the default, none, does not sign.
set -euo pipefail
export LC_ALL=C

cd "${1:?usage: ci/release-attest.sh DIST}"
sign=${ATTEST_SIGN:-none}
case $sign in none | keyless) ;; *) echo "release-attest: ATTEST_SIGN=$sign: want keyless or none" >&2; exit 1 ;; esac

files=()
for f in *; do
	case $f in SHA256SUMS*) ;; *) files+=("$f") ;; esac
done
sha256sum -- "${files[@]}" >SHA256SUMS
sha256sum --quiet -c SHA256SUMS
echo "release-attest: ${#files[@]} files in SHA256SUMS"

if [[ $sign == keyless ]]; then
	cosign sign-blob --yes --bundle SHA256SUMS.sigstore.json SHA256SUMS
	# Check it as a user will (docs/src/running.md, "Verifying a release").
	cosign verify-blob SHA256SUMS --bundle SHA256SUMS.sigstore.json \
		--certificate-identity "${GITHUB_SERVER_URL:?}/${GITHUB_WORKFLOW_REF:?}" \
		--certificate-oidc-issuer https://token.actions.githubusercontent.com
else
	echo "release-attest: not signing (ATTEST_SIGN=$sign)"
fi
