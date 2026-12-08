#!/usr/bin/env bash
# shellcheck disable=SC2016  # stub bodies are single-quoted on purpose: they expand when the stub runs.
# Selftest for scripts/gate.sh, the local PR gate.
#
# Why: the gate replaced CI for PRs, so its value is in its failure arms. A
#   gate that swallowed a failing step, skipped a step whose tool is missing,
#   or let a report-only semver failure block would still print a tidy
#   summary. Only a test that drives each arm catches that.
#
# What: builds a synthetic git repo holding a copy of the gate, with stub
#   `cargo`, `rustup`, `pnpm`, `node`, `shellcheck`, `curl`, `gh` and
#   `cargo-semver-checks` on a PATH of stubs plus /usr/bin:/bin. No network,
#   no real build. Each case asserts the exit status and the summary line.
#   The stub `cargo` logs every invocation, so the ci.yml flags are asserted
#   too.
#
# Usage: scripts/gate-selftest.sh
#   GATE_SCRIPT=<path> runs the cases against another copy of the gate (used
#   to prove this selftest fails when the gate swallows a failure).

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
GATE="${GATE_SCRIPT:-${REPO_ROOT}/scripts/gate.sh}"
[[ -f "${GATE}" ]] || { echo "FATAL: no gate at ${GATE}" >&2; exit 1; }
# #323: the baseline picker beside the gate under test, else this repo's.
BASELINE_SCRIPT="$(dirname "${GATE}")/semver-baseline.sh"
[[ -f "${BASELINE_SCRIPT}" ]] || BASELINE_SCRIPT="${REPO_ROOT}/scripts/semver-baseline.sh"

WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT

PASS=0
FAIL=0
pass() { echo "  PASS: $1"; PASS=$((PASS + 1)); }
fail() { echo "  FAIL: $1" >&2; FAIL=$((FAIL + 1)); }

# ---------------------------------------------------------------------------
# Stubs. STUB_FAIL=<substring>: any stubbed command whose argv contains it
# exits 1. Every call is appended to STUB_LOG.
# ---------------------------------------------------------------------------
STUBS="${WORK}/stubs"
mkdir -p "${STUBS}"
write_stub() {
    local name="$1" body="$2"
    cat >"${STUBS}/${name}" <<STUBEOF
#!/bin/bash
echo "${name} \$*" >>"\${STUB_LOG}"
if [[ -n "\${STUB_FAIL:-}" && "${name} \$*" == *"\${STUB_FAIL}"* ]]; then
    echo "stub ${name}: failing on request" >&2
    exit 1
fi
${body}
exit 0
STUBEOF
    chmod +x "${STUBS}/${name}"
}
# STUB_MIDRUN=commit|dirty: the test step moves HEAD or dirties the tree
# while the gate runs.
write_stub cargo 'case "$1" in
    tree) printf "%s" "${STUB_TREE_OUT:-}" ;;
    semver-checks) [[ "$2" == "--version" ]] && echo "cargo-semver-checks 0.50.0" ;;
    test)
        case "${STUB_MIDRUN:-}" in
            commit) git -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m midrun ;;
            dirty) echo midrun >>midrun.txt ;;
        esac ;;
esac'
write_stub cargo-semver-checks ''
write_stub rustup '[[ "$1" == toolchain ]] && { echo "stable-aarch64-apple-darwin (default)"; [[ -z "${STUB_NO_MSRV:-}" ]] && echo "1.94-aarch64-apple-darwin"; }'
write_stub pnpm '[[ "$1" == --version ]] && echo 9.15.9'
write_stub node '[[ "$1" == --version ]] && echo v20.0.0'
write_stub shellcheck ''
write_stub gh 'exit "${STUB_GH_RC:-0}"'
# crates.io: tga has 1.0.0 and 1.1.0 published; anything else is a 404.
write_stub curl 'out=""; url=""
while [[ $# -gt 0 ]]; do
    case "$1" in -o) out="$2"; shift 2 ;; -A | -w) shift 2 ;; http*) url="$1"; shift ;; *) shift ;; esac
done
if [[ "${url}" == */crates/tga/versions ]]; then
    echo "{\"versions\":[{\"num\":\"1.1.0\",\"yanked\":false},{\"num\":\"1.0.0\",\"yanked\":false}]}" >"${out}"
    printf 200
else
    echo "{}" >"${out}"
    printf 404
fi'
# The gate's semver step needs a real jq, and PATH below holds only the stubs
# plus /usr/bin:/bin.
REAL_JQ="$(command -v jq)" || { echo "FATAL: jq is required (brew install jq)" >&2; exit 1; }
ln -s "${REAL_JQ}" "${STUBS}/jq"
# git passes through to the real git, but STUB_FAIL can make one call fail.
REAL_GIT="$(command -v git)" || { echo "FATAL: git is required" >&2; exit 1; }
write_stub git "exec \"${REAL_GIT}\" \"\$@\""

# The recursion-guard nonce. It lives only as long as this run: the EXIT trap
# removes WORK, so a stale exported value names a file that no longer exists.
NONCE="$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
NONCE_FILE="${WORK}/gate-nonce"
printf '%s' "${NONCE}" >"${NONCE_FILE}"
STRAY_ENV=()

# #264: stub EVO scripts. evo-gate-log logs and runs the rest of its argv
# unless STUB_EGL_RC refuses (66 = unpushed SHA); evo logs and exits
# STUB_EVO_RC (75 = EVO unreachable). Every run points GATE_EVO_SCRIPTS here,
# so no case can reach the real EVO.
EVO_STUBS="${WORK}/evo-scripts"
mkdir -p "${EVO_STUBS}"
cat >"${EVO_STUBS}/evo-gate-log" <<'STUBEOF'
#!/bin/bash
echo "evo-gate-log $*" >>"${STUB_LOG}"
[[ "${STUB_EGL_RC:-0}" == 0 ]] || { echo "evo-gate-log: refused" >&2; exit "${STUB_EGL_RC}"; }
shift 2   # --tag NAME
exec "$@"
STUBEOF
cat >"${EVO_STUBS}/evo" <<'STUBEOF'
#!/bin/bash
echo "evo $*" >>"${STUB_LOG}"
exit "${STUB_EVO_RC:-0}"
STUBEOF
chmod +x "${EVO_STUBS}/evo-gate-log" "${EVO_STUBS}/evo"

# Same stubs without pnpm, for the missing-tool case.
NOPNPM="${WORK}/stubs-nopnpm"
cp -R "${STUBS}" "${NOPNPM}"
rm "${NOPNPM}/pnpm"

# make_repo <name>: a committed repo whose origin/main is its own HEAD.
make_repo() {
    local dir="${WORK}/$1"
    mkdir -p "${dir}/scripts" "${dir}/website" "${dir}/crates/trusty-audit"
    cp "${GATE}" "${dir}/scripts/gate.sh"
    # #323: the semver step's baseline picker, and target/ ignored as in the
    # real repo, since the step saves its log under target/gate-logs/.
    cp "${BASELINE_SCRIPT}" "${dir}/scripts/semver-baseline.sh"
    printf '/target\n' >"${dir}/.gitignore"
    printf '[package]\nname = "tga"\nversion = "1.1.0"\n' >"${dir}/Cargo.toml"
    printf '[package]\nname = "trusty-audit"\nversion = "0.2.0"\n' >"${dir}/crates/trusty-audit/Cargo.toml"
    printf '{\n  "packageManager": "pnpm@9.15.9+sha512.abc"\n}\n' >"${dir}/website/package.json"
    printf '#!/bin/sh\nexit 0\n' >"${dir}/install.sh"
    for s in install-sh-selftest check-engagement-pins check-engagement-pins-selftest; do
        printf '#!/usr/bin/env bash\nexit 0\n' >"${dir}/scripts/${s}.sh"
    done
    printf '#!/usr/bin/env bash\necho "gate-selftest ran" >>"${STUB_LOG}"\n' >"${dir}/scripts/gate-selftest.sh"
    git -C "${dir}" init -q
    git -C "${dir}" add -A
    git -C "${dir}" -c user.name=t -c user.email=t@example.com commit -q -m init
    git -C "${dir}" update-ref refs/remotes/origin/main HEAD
    echo "${dir}"
}

# run_gate <stub dir> <repo> [gate args...]; sets OUT, STATUS, LOG.
# Every run carries this selftest's live nonce (the gate's recursion guard)
# unless a case sets SELFTEST_NESTED=0 to prove the gate-selftest step runs.
# STRAY_ENV adds variables as if exported by the caller's shell; any value
# inherited from the real environment is removed first.
run_gate() {
    local stubs="$1" repo="$2" nest=()
    shift 2
    LOG="${WORK}/calls.log"
    : >"${LOG}"
    if [[ "${SELFTEST_NESTED:-1}" == "1" ]]; then
        nest=(GATE_SELFTEST_NONCE="${NONCE}" GATE_SELFTEST_NONCE_FILE="${NONCE_FILE}")
    fi
    set +e
    OUT="$(env -u GATE_SELFTEST_NONCE -u GATE_SELFTEST_NONCE_FILE -u GATE_NESTED \
        -u GATE_EVO -u GATE_LOCAL_CARGO GATE_EVO_SCRIPTS="${EVO_SCRIPTS_DIR:-${EVO_STUBS}}" \
        ${GATE_EVO_T:+GATE_EVO="${GATE_EVO_T}"} STUB_EVO_RC="${STUB_EVO_RC:-0}" STUB_EGL_RC="${STUB_EGL_RC:-0}" \
        PATH="${stubs}:/usr/bin:/bin" ${nest[@]+"${nest[@]}"} ${STRAY_ENV[@]+"${STRAY_ENV[@]}"} \
        STUB_LOG="${LOG}" STUB_FAIL="${STUB_FAIL:-}" STUB_MIDRUN="${STUB_MIDRUN:-}" \
        STUB_TREE_OUT="${STUB_TREE_OUT:-}" STUB_NO_MSRV="${STUB_NO_MSRV:-}" STUB_GH_RC="${STUB_GH_RC:-0}" \
        bash "${repo}/scripts/gate.sh" "$@" 2>&1)"
    STATUS=$?
    set -e
}

# has_line <regex>: the gate output has a line matching the ERE.
has_line() { grep -qE "$1" <<<"${OUT}"; }
logged() { grep -qF -- "$1" "${LOG}"; }

echo "== gate selftest =="

# 1 -- everything passes under --all; the ci.yml commands run with their flags.
repo="$(make_repo pass)"
run_gate "${STUBS}" "${repo}" --all
if [[ ${STATUS} -eq 0 ]] && has_line '^GATE: PASS' && ! has_line 'FAIL' \
    && has_line '^  PASS +semver-checks \(tga trusty-audit\)' && has_line '^  PASS +website-lint' \
    && has_line '^  SKIPPED\(nested\) +gate-selftest' && ! logged "gate-selftest ran" \
    && logged "cargo fmt --all --check" \
    && logged "cargo clippy --workspace --exclude trusty-audit-ui --all-targets -- -D warnings" \
    && logged "cargo test --workspace --exclude trusty-audit-ui" \
    && logged "cargo +1.94 check --workspace --exclude trusty-audit-ui" \
    && logged "cargo clippy -p tga --no-default-features --all-targets -- -D warnings" \
    && logged "cargo test -p tga --no-default-features" \
    && logged "cargo tree --workspace --exclude trusty-audit-ui -d" \
    && logged "cargo clippy -p trusty-audit-ui --all-targets -- -D warnings" \
    && logged "cargo test -p trusty-audit-ui" \
    && logged "pnpm install --frozen-lockfile" \
    && logged "shellcheck --shell=sh install.sh" \
    && logged "cargo semver-checks check-release --package tga --baseline-version 1.0.0 --only-explicit-features"; then
    pass "--all with every step green exits 0, runs the ci.yml commands, and a nested gate skips gate-selftest"
else
    fail "all-green run: status ${STATUS}"$'\n'"${OUT}"
fi
if ! grep -qE '^evo(-gate-log)? ' "${LOG}"; then
    pass "default mode never calls evo or evo-gate-log (#264)"
else
    fail "default mode called EVO:"$'\n'"$(cat "${LOG}")"
fi
if [[ ! -e "${repo}/crates/trusty-audit/ui/dist/index.html" ]]; then
    pass "the stub ui/dist/index.html is removed after the run"
else
    fail "the gate left its ui/dist stub behind"
fi

# 2 -- one failing step makes the gate exit non-zero, and later steps still run.
STUB_FAIL="clippy --workspace" run_gate "${STUBS}" "${repo}" --all
if [[ ${STATUS} -ne 0 ]] && has_line '^  FAIL +clippy' && has_line '^  PASS +test ' \
    && has_line '^GATE: FAIL'; then
    pass "a failing clippy step exits non-zero and the test step still runs"
else
    fail "failing step: status ${STATUS}"$'\n'"${OUT}"
fi

# 3 -- a duplicate ratatui in cargo tree -d fails dependency-duplicates.
STUB_TREE_OUT=$'ratatui v0.28.1\nratatui v0.29.0\n' run_gate "${STUBS}" "${repo}"
if [[ ${STATUS} -ne 0 ]] && has_line '^  FAIL +dependency-duplicates'; then
    pass "a duplicate ratatui version fails dependency-duplicates"
else
    fail "duplicate ratatui: status ${STATUS}"$'\n'"${OUT}"
fi

# 4 -- a semver-checks failure alone is report-only: exit 0.
STUB_FAIL="check-release" run_gate "${STUBS}" "${repo}" --all
if [[ ${STATUS} -eq 0 ]] && has_line '^  REPORT-ONLY\(failed\) +semver-checks' \
    && has_line '^GATE: PASS'; then
    pass "a semver-checks failure alone exits 0 and shows REPORT-ONLY"
else
    fail "report-only semver: status ${STATUS}"$'\n'"${OUT}"
fi

# 5 -- a missing MSRV toolchain fails preflight; no cargo step runs.
STUB_NO_MSRV=1 run_gate "${STUBS}" "${repo}"
if [[ ${STATUS} -ne 0 ]] && has_line 'rust toolchain 1\.94 .*rustup toolchain install 1\.94' \
    && ! logged "cargo fmt"; then
    pass "a missing 1.94 toolchain exits non-zero before any step"
else
    fail "missing toolchain: status ${STATUS}"$'\n'"${OUT}"
fi

# 6 -- a missing pnpm fails preflight when the website steps must run.
run_gate "${NOPNPM}" "${repo}" --all
if [[ ${STATUS} -ne 0 ]] && has_line '^  - pnpm -- install:' && ! logged "cargo fmt"; then
    pass "a missing pnpm exits non-zero with an install hint"
else
    fail "missing pnpm: status ${STATUS}"$'\n'"${OUT}"
fi

# 7 -- path conditions: an install.sh edit and a tga version bump select
#      their steps; untouched paths are listed as SKIPPED(path).
repo7="$(make_repo paths)"
run_gate "${STUBS}" "${repo7}"
if [[ ${STATUS} -eq 0 ]] && has_line '^  SKIPPED\(path\) +install-sh' \
    && has_line '^  SKIPPED\(path\) +semver-checks' && has_line '^  SKIPPED\(path\) +gate-selftest' \
    && ! logged "shellcheck"; then
    pass "an empty diff skips every path-conditional step"
else
    fail "empty diff: status ${STATUS}"$'\n'"${OUT}"
fi
printf '#!/bin/sh\n# edited\nexit 0\n' >"${repo7}/install.sh"
sed -i.bak 's/^version = "1.1.0"/version = "1.2.0"/' "${repo7}/Cargo.toml" && rm "${repo7}/Cargo.toml.bak"
run_gate "${STUBS}" "${repo7}"
if [[ ${STATUS} -eq 0 ]] && has_line '^  PASS +install-sh' && has_line '^  PASS +semver-checks \(tga\)' \
    && has_line '^  SKIPPED\(path\) +website-test' && has_line '^  SKIPPED\(path\) +engagement-pins' \
    && logged "--baseline-version 1.1.0"; then
    pass "changed paths select install-sh and semver-checks (tga) only"
else
    fail "path selection: status ${STATUS}"$'\n'"${OUT}"
fi

# 7b -- a scripts/gate*.sh edit runs gate-selftest when the gate is not
#       nested (the outer, real gate's view of this same change).
repo7b="$(make_repo gate-edit)"
echo '# edited' >>"${repo7b}/scripts/gate-selftest.sh"
SELFTEST_NESTED=0 run_gate "${STUBS}" "${repo7b}"
if [[ ${STATUS} -eq 0 ]] && has_line '^  PASS +gate-selftest' && logged "gate-selftest ran" \
    && has_line '^  SKIPPED\(path\) +install-sh'; then
    pass "a scripts/gate*.sh edit runs gate-selftest in a non-nested gate"
else
    fail "gate-selftest step: status ${STATUS}"$'\n'"${OUT}"
fi

# 8 -- --post-status posts on HEAD; a gh failure exits non-zero and never
#      claims it posted; a dirty tree is refused.
sha="$(git -C "${repo}" rev-parse HEAD)"
run_gate "${STUBS}" "${repo}" --post-status
if [[ ${STATUS} -eq 0 ]] && logged "gh api --method POST repos/bobmatnyc/trusty-git-analytics/statuses/${sha} -f state=success -f context=local-gate" \
    && has_line "^Posted local-gate=success on ${sha}"; then
    pass "--post-status posts local-gate=success on HEAD"
else
    fail "post success: status ${STATUS}"$'\n'"${OUT}"
fi
STUB_FAIL="clippy --workspace" run_gate "${STUBS}" "${repo}" --post-status
if [[ ${STATUS} -eq 1 ]] && logged "-f state=failure -f context=local-gate"; then
    pass "--post-status posts failure for a failed gate and exits 1"
else
    fail "post failure: status ${STATUS}"$'\n'"${OUT}"
fi
STUB_GH_RC=1 run_gate "${STUBS}" "${repo}" --post-status
if [[ ${STATUS} -ne 0 ]] && has_line 'nothing was posted' && ! has_line '^Posted'; then
    pass "a gh failure exits non-zero and does not claim a post"
else
    fail "gh failure: status ${STATUS}"$'\n'"${OUT}"
fi
run_gate "${STUBS}" "${repo7}" --post-status
if [[ ${STATUS} -ne 0 ]] && has_line 'needs a clean tree' && ! logged "gh api"; then
    pass "--post-status refuses a dirty tree"
else
    fail "dirty tree: status ${STATUS}"$'\n'"${OUT}"
fi

# 9 -- HEAD moving or the tree changing mid-run: --post-status posts nothing.
for how in commit dirty; do
    repo9="$(make_repo "midrun-${how}")"
    STUB_MIDRUN="${how}" run_gate "${STUBS}" "${repo9}" --post-status
    if [[ ${STATUS} -ne 0 ]] && has_line 'changed during the run' && ! logged "gh api" \
        && ! has_line '^Posted'; then
        pass "a mid-run ${how} makes --post-status exit non-zero and post nothing"
    else
        fail "mid-run ${how}: status ${STATUS}"$'\n'"${OUT}"
    fi
done

# 10 -- a failing `git diff --name-only` is fatal, never an empty change list.
STUB_FAIL="diff --name-only" run_gate "${STUBS}" "${repo}"
if [[ ${STATUS} -ne 0 ]] && has_line "git diff --name-only .*failed" && ! logged "cargo fmt"; then
    pass "a failing git diff for the changed paths exits non-zero before any step"
else
    fail "changed-paths git failure: status ${STATUS}"$'\n'"${OUT}"
fi

# 11 -- a failing manifest diff is fatal, never a silent semver skip.
STUB_FAIL="-- Cargo.toml" run_gate "${STUBS}" "${repo}"
if [[ ${STATUS} -ne 0 ]] && has_line "Cargo\.toml' failed" && ! logged "cargo fmt"; then
    pass "a failing git diff for a manifest version exits non-zero before any step"
else
    fail "version-bump git failure: status ${STATUS}"$'\n'"${OUT}"
fi

# 12 -- a stray exported guard value never skips gate-selftest: a stale nonce
#       file, a wrong token, and the old GATE_NESTED=1 all still run it.
repo12="$(make_repo stray-guard)"
echo '# edited' >>"${repo12}/scripts/gate-selftest.sh"
for stray in "stale nonce file|GATE_SELFTEST_NONCE_FILE=${WORK}/no-such-nonce GATE_SELFTEST_NONCE=${NONCE}" \
    "wrong nonce token|GATE_SELFTEST_NONCE_FILE=${NONCE_FILE} GATE_SELFTEST_NONCE=wrong-token" \
    "GATE_NESTED=1|GATE_NESTED=1"; do
    read -r -a STRAY_ENV <<<"${stray#*|}"
    SELFTEST_NESTED=0 run_gate "${STUBS}" "${repo12}"
    STRAY_ENV=()
    if [[ ${STATUS} -eq 0 ]] && has_line '^  PASS +gate-selftest' && logged "gate-selftest ran"; then
        pass "a stray ${stray%%|*} does not skip gate-selftest"
    else
        fail "stray ${stray%%|*}: status ${STATUS}"$'\n'"${OUT}"
    fi
done

# 13 -- #264 EVO mode: heavy steps go to evo-gate-log + evo with the CI pins,
#       fmt and cargo tree stay local, no local MSRV toolchain is needed.
repo13="$(make_repo evo)"
EGL="evo-gate-log --tag gate-sh ${EVO_STUBS}/evo"
STUB_NO_MSRV=1 run_gate "${STUBS}" "${repo13}" --evo --all
if [[ ${STATUS} -eq 0 ]] && has_line '^GATE: PASS .*cargo on EVO' \
    && logged "${EGL} cargo +1.98.1 clippy --workspace --exclude trusty-audit-ui --all-targets -- -D warnings" \
    && logged "${EGL} cargo +1.99.0 test --workspace --exclude trusty-audit-ui" \
    && logged "${EGL} cargo +1.94.1 check --workspace --exclude trusty-audit-ui" \
    && logged "${EGL} cargo +1.98.1 clippy -p tga --no-default-features --all-targets -- -D warnings" \
    && logged "${EGL} cargo +1.99.0 test -p tga --no-default-features" \
    && logged "${EGL} --env SKIP_UI_BUILD=1 cargo +1.98.1 clippy -p trusty-audit-ui --all-targets -- -D warnings" \
    && logged "${EGL} --env SKIP_UI_BUILD=1 cargo +1.99.0 test -p trusty-audit-ui" \
    && logged "cargo fmt --all --check" && logged "cargo tree --workspace --exclude trusty-audit-ui -d" \
    && ! grep -qE '^cargo (clippy|test|\+)' "${LOG}"; then
    pass "--evo sends clippy/test/check to EVO with the CI pins and keeps fmt and tree local"
else
    fail "evo routing: status ${STATUS}"$'\n'"${OUT}"$'\n'"$(cat "${LOG}")"
fi
GATE_EVO_T=1 run_gate "${STUBS}" "${repo13}"
if [[ ${STATUS} -eq 0 ]] && logged "${EGL} cargo +1.99.0 test --workspace"; then
    pass "GATE_EVO=1 selects EVO mode like --evo"
else
    fail "GATE_EVO=1: status ${STATUS}"$'\n'"${OUT}"
fi

# 14 -- fail closed: EVO unreachable (evo 75) or evo-gate-log refusing
#       (66, unpushed SHA) fails every heavy step, posts failure, exits 1,
#       and never falls back to a Mac cargo build.
for c in "75 0 EVO unreachable (evo exit 75)" "0 66 evo-gate-log refusal (exit 66, unpushed SHA)"; do
    read -r evo_rc egl_rc what <<<"${c}"
    STUB_EVO_RC="${evo_rc}" STUB_EGL_RC="${egl_rc}" run_gate "${STUBS}" "${repo13}" --evo --post-status
    if [[ ${STATUS} -eq 1 ]] && has_line '^  FAIL +clippy' && has_line '^  FAIL +test ' \
        && has_line '^  FAIL +audit-ui-test' && has_line '^  PASS +fmt' && has_line '^GATE: FAIL' \
        && logged "-f state=failure -f context=local-gate" && ! logged "state=success" \
        && ! grep -qE '^cargo (clippy|test|\+)' "${LOG}"; then
        pass "${what} fails the gate closed and posts failure"
    else
        fail "${what}: status ${STATUS}"$'\n'"${OUT}"
    fi
done

# 15 -- missing EVO scripts or a dirty tree: preflight exit 2, no step runs.
EVO_SCRIPTS_DIR="${WORK}/no-such-dir" run_gate "${STUBS}" "${repo13}" --evo
if [[ ${STATUS} -eq 2 ]] && has_line 'no-such-dir/evo-gate-log \(EVO mode\)' && ! logged "cargo fmt"; then
    pass "--evo without the EVO scripts exits 2 before any step"
else
    fail "missing evo scripts: status ${STATUS}"$'\n'"${OUT}"
fi
echo dirty >"${repo13}/dirty.txt"
run_gate "${STUBS}" "${repo13}" --evo
rm "${repo13}/dirty.txt"
if [[ ${STATUS} -eq 2 ]] && has_line 'needs a clean, committed and pushed tree' && ! logged "cargo fmt"; then
    pass "--evo refuses a dirty tree before any step"
else
    fail "evo dirty tree: status ${STATUS}"$'\n'"${OUT}"
fi

# #323: the semver baseline. crates.io (the curl stub) has tga 1.0.0 and 1.1.0.
gitc() { git -C "$1" -c user.name=t -c user.email=t@example.com "${@:2}"; }

# 16 -- a release tag newer than crates.io is the baseline; versions order
#       numerically (v1.1.10 beats v1.1.9); the row names the baseline and the
#       saved log, and the log holds the step's output.
repo16="$(make_repo tag-baseline)"
gitc "${repo16}" tag trusty-git-analytics-v1.1.9
gitc "${repo16}" tag trusty-git-analytics-v1.1.10
sed -i.bak 's/^version = "1.1.0"/version = "1.2.0"/' "${repo16}/Cargo.toml" && rm "${repo16}/Cargo.toml.bak"
gitc "${repo16}" commit -q -am "bump 1.2.0"
run_gate "${STUBS}" "${repo16}"
log16="$(sed -n 's/.*log \(target\/gate-logs\/semver-[^ ;]*\.log\).*/\1/p' <<<"${OUT}" | head -n 1)"
if [[ ${STATUS} -eq 0 ]] \
    && has_line '^  PASS +semver-checks \(tga\) .*baseline release tag trusty-git-analytics-v1\.1\.10 \(not crates\.io 1\.1\.0\)' \
    && logged "cargo semver-checks check-release --package tga --baseline-rev trusty-git-analytics-v1.1.10 --only-explicit-features" \
    && [[ -n "${log16}" ]] && grep -qF -- "--baseline-rev trusty-git-analytics-v1.1.10" "${repo16}/${log16}" \
    && [[ -z "$(git -C "${repo16}" status --porcelain)" ]]; then
    pass "a newer release tag is the baseline, ordered numerically; the row names it and the saved log (#323)"
else
    fail "tag baseline: status ${STATUS} log '${log16}'"$'\n'"${OUT}"$'\n'"$(cat "${LOG}")"
fi

# 17 -- on a commit tagged with its own version the previous tag is the
#       baseline; one commit past it, that release tag is.
gitc "${repo16}" tag trusty-git-analytics-v1.2.0
run_gate "${STUBS}" "${repo16}" --all
if [[ ${STATUS} -eq 0 ]] && logged "--package tga --baseline-rev trusty-git-analytics-v1.1.10 " \
    && ! logged "--baseline-rev trusty-git-analytics-v1.2.0"; then
    pass "a release commit never compares against its own tag (#323)"
else
    fail "own tag: status ${STATUS}"$'\n'"${OUT}"$'\n'"$(cat "${LOG}")"
fi
gitc "${repo16}" commit -q --allow-empty -m "past the release"
run_gate "${STUBS}" "${repo16}" --all
if [[ ${STATUS} -eq 0 ]] && logged "--package tga --baseline-rev trusty-git-analytics-v1.2.0 "; then
    pass "a tree past a release compares against that release's tag (#323)"
else
    fail "past release: status ${STATUS}"$'\n'"${OUT}"$'\n'"$(cat "${LOG}")"
fi

# 18 -- a shallow clone has no tags: crates.io is the baseline and the row
#       says why; a semver break there is still report-only.
repo18="${WORK}/shallow"
git clone -q --depth 1 "file://${repo16}" "${repo18}"
git -C "${repo18}" update-ref refs/remotes/origin/main HEAD
run_gate "${STUBS}" "${repo18}" --all
if [[ ${STATUS} -eq 0 ]] \
    && has_line '^  PASS +semver-checks .*tga baseline crates\.io 1\.1\.0 \(no trusty-git-analytics-v\* tag usable: shallow clone\)' \
    && logged "--package tga --baseline-version 1.1.0 "; then
    pass "a shallow clone falls back to crates.io and the row says so (#323)"
else
    fail "shallow clone: status ${STATUS}"$'\n'"${OUT}"
fi
STUB_FAIL="check-release" run_gate "${STUBS}" "${repo18}" --all
if [[ ${STATUS} -eq 0 ]] && has_line '^  REPORT-ONLY\(failed\) +semver-checks .*not blocking.*shallow clone.*log target/gate-logs/'; then
    pass "a semver break with a fallback baseline stays report-only and names the log (#323)"
else
    fail "shallow report-only: status ${STATUS}"$'\n'"${OUT}"
fi

echo "== ${PASS} passed, ${FAIL} failed =="
[[ ${FAIL} -eq 0 ]]
