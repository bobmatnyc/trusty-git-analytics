#!/usr/bin/env bash
# Pick the baseline a cargo-semver-checks run compares a package against.
#
# Why: #323. Comparing only against crates.io froze the baseline at the last
#   published version (10.9.0) while five releases shipped as GitHub releases
#   only, so every break since 10.9.0 repeated in every run and a new one
#   could not be seen. The previous release tag is the newer baseline.
#
# What: prints one tab-separated line `<kind>\t<ref>\t<label>` and nothing
#   else on stdout:
#     tag      <tag name>   compare with `--baseline-rev <tag name>`
#     version  <version>    compare with `--baseline-version <version>`
#     none     -            no baseline exists; skip the comparison
#   <label> names the baseline used and the one not used, and says why a tag
#   was not used (shallow clone, no tag in this clone), so a fallback to
#   crates.io is never silent.
#   Candidates: the newest non-yanked, non-prerelease crates.io version below
#   the manifest version; and the newest non-prerelease release tag
#   (<tag prefix><version>) below the manifest version, or equal to it when
#   the tag is a strict ancestor of HEAD (the tree is past that release). A
#   tag on HEAD itself is the version under test and never its own baseline.
#   The tag wins when its version is newer than the crates.io one. Versions
#   compare numerically per component, never as strings (10.9.0 < 10.14.0).
#
# Usage: scripts/semver-baseline.sh <tga|trusty-audit>
#   Run from anywhere; it reads the repository this script sits in.
#
# Exit: 0 a line was printed; 1 crates.io could not be read (a line is still
#   printed, from the tag alone or `none`); 2 usage error.
#
# Test: scripts/gate-selftest.sh (cases 16-18)

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${REPO_ROOT}" || exit 2

pkg="${1:-}"
case "${pkg}" in
    tga) manifest="Cargo.toml" prefix="trusty-git-analytics-v" ;;
    trusty-audit) manifest="crates/trusty-audit/Cargo.toml" prefix="trusty-audit-v" ;;
    *) echo "usage: scripts/semver-baseline.sh <tga|trusty-audit> (got '${pkg}')" >&2; exit 2 ;;
esac

current="$(grep -m1 -E '^version[[:space:]]*=' "${manifest}" | sed -E 's/^version[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/')"
if [[ -z "${current}" ]]; then
    echo "semver-baseline: no version line in ${manifest}" >&2
    exit 2
fi
core="${current%%+*}"   # build metadata never orders versions
core="${core%%-*}"

# cmp_ver A B: prints -1, 0 or 1, comparing dotted numeric components.
cmp_ver() {
    awk -v a="$1" -v b="$2" 'BEGIN {
        n1 = split(a, na, "."); n2 = split(b, nb, ".");
        for (i = 1; i <= (n1 > n2 ? n1 : n2); i++) {
            x = (i <= n1) ? na[i] + 0 : 0; y = (i <= n2) ? nb[i] + 0 : 0;
            if (x < y) { print -1; exit } if (x > y) { print 1; exit }
        }
        print 0 }'
}

rc=0

# --- crates.io candidate -----------------------------------------------------
crates_ver=""
versions="$(mktemp)"
trap 'rm -f "${versions}"' EXIT
code="$(curl -sS -A "trusty-git-analytics gate (github.com/bobmatnyc/trusty-git-analytics)" \
    -o "${versions}" -w '%{http_code}' "https://crates.io/api/v1/crates/${pkg}/versions")" || code=000
case "${code}" in
    200)
        if ! list="$(jq -r '.versions[] | select(.yanked == false) | select(.num | test("-") | not) | .num' "${versions}")"; then
            crates_note="crates.io answer unreadable"
            rc=1
        else
            while IFS= read -r v; do
                [[ -z "${v}" ]] && continue
                [[ "$(cmp_ver "${v}" "${core}")" == -1 ]] || continue
                if [[ -z "${crates_ver}" || "$(cmp_ver "${v}" "${crates_ver}")" == 1 ]]; then crates_ver="${v}"; fi
            done <<<"${list}"
            crates_note="${crates_ver:+crates.io ${crates_ver}}"
            crates_note="${crates_note:-no crates.io release below ${core}}"
        fi
        ;;
    404) crates_note="not on crates.io" ;;
    *) crates_note="crates.io HTTP ${code}"; rc=1 ;;
esac

# --- release-tag candidate ---------------------------------------------------
tag=""
tag_ver=""
head_sha="$(git rev-parse HEAD 2>/dev/null)" || head_sha=""
while IFS= read -r t; do
    [[ -z "${t}" ]] && continue
    v="${t#"${prefix}"}"
    [[ "${v}" =~ ^[0-9]+(\.[0-9]+)*$ ]] || continue   # prerelease or odd tag
    c="$(cmp_ver "${v}" "${core}")"
    [[ "${c}" == 1 ]] && continue
    if [[ "${c}" == 0 ]]; then
        # Same version: a baseline only when the tree is past that release.
        tsha="$(git rev-parse "${t}^{commit}" 2>/dev/null)" || continue
        [[ "${tsha}" != "${head_sha}" ]] || continue
        git merge-base --is-ancestor "${tsha}" HEAD 2>/dev/null || continue
    fi
    if [[ -z "${tag_ver}" || "$(cmp_ver "${v}" "${tag_ver}")" == 1 ]]; then
        tag="${t}"
        tag_ver="${v}"
    fi
done < <(git tag -l "${prefix}*" 2>/dev/null)

if [[ -n "${tag}" ]]; then
    tag_note="tag ${tag}"
elif [[ "$(git rev-parse --is-shallow-repository 2>/dev/null)" == "true" ]]; then
    tag_note="no ${prefix}* tag usable: shallow clone"
else
    tag_note="no ${prefix}* tag below ${current} in this clone"
fi

# --- choose ------------------------------------------------------------------
if [[ -n "${tag}" && ( -z "${crates_ver}" || "$(cmp_ver "${tag_ver}" "${crates_ver}")" == 1 ) ]]; then
    printf 'tag\t%s\tbaseline release tag %s (not %s)\n' "${tag}" "${tag}" "${crates_note}"
elif [[ -n "${crates_ver}" ]]; then
    printf 'version\t%s\tbaseline crates.io %s (%s)\n' "${crates_ver}" "${crates_ver}" "${tag_note}"
else
    printf 'none\t-\tno baseline (%s; %s)\n' "${crates_note}" "${tag_note}"
fi
exit "${rc}"
