#!/usr/bin/env bash
# Check that trusty-audit-ui's build script recreates a deleted placeholder dist.
#
# Why: #317. Under SKIP_UI_BUILD=1, build.rs writes a placeholder
#   crates/trusty-audit/ui/dist/index.html. A sync that deletes ui/dist while
#   target/ survives left the build script Fresh, nothing recreated dist, and
#   tauri::generate_context! panicked on the missing frontendDist. The fix
#   declares ../dist/index.html as a rerun-if-changed input under
#   SKIP_UI_BUILD=1; this script proves it and proves it does not loop.
#
# What: builds with `SKIP_UI_BUILD=1 cargo test -p trusty-audit-ui --no-run -v`
#   in its own CARGO_TARGET_DIR and reads cargo's verbose output for a
#   `Running ...trusty-audit-ui-*/build-script-build` line, which means the
#   build script ran; its absence means it was Fresh.
#   P1: build, delete ui/dist, rebuild. The rebuild must succeed and the build
#       script must have run.
#   P2: three unchanged builds in turn, each reported as RAN or FRESH. PASS
#       needs the second and third to be FRESH; a script still running on the
#       third is a rebuild loop.
#   No mtime is reset. Exits non-zero on any failure.
#
# Usage: scripts/check-audit-ui-dist-rerun.sh
#   Refuses to delete a ui/dist that is not the placeholder, so a real pnpm
#   build is never destroyed.

set -u

repo=$(cd "$(dirname "$0")/.." && pwd)
dist="$repo/crates/trusty-audit/ui/dist"
export CARGO_TARGET_DIR="$repo/target/check-audit-ui-dist-rerun"
logdir="$CARGO_TARGET_DIR/check-logs"
mkdir -p "$logdir"

# A ui/dist without the placeholder text is a real UI build; never delete it.
if [ -e "$dist" ] && ! grep -q 'SKIP_UI_BUILD=1' "$dist/index.html" 2>/dev/null; then
    echo "FAIL: $dist holds a real UI build, not the placeholder; move it aside first." >&2
    exit 1
fi

# build <label>: run one build; set $status (0 ok) and $ran (yes/no).
build() {
    local log="$logdir/$1.log"
    (cd "$repo" && SKIP_UI_BUILD=1 cargo test -p trusty-audit-ui --no-run -v) >"$log" 2>&1
    status=$?
    if grep -Eq 'Running `[^`]*trusty-audit-ui-[0-9a-f]+/build-script-build' "$log"; then
        ran=yes
    else
        ran=no
    fi
    if [ "$status" -ne 0 ]; then
        echo "  $1: build FAILED (exit $status); log: $log"
        grep -E '^error|panicked' "$log" | head -n 20
    fi
}

echo "CARGO_TARGET_DIR=$CARGO_TARGET_DIR"

echo "P1: initial build"
build p1-initial
[ "$status" -eq 0 ] || { echo "P1 FAIL: initial build failed"; exit 1; }
echo "  p1-initial: ok, build script $([ "$ran" = yes ] && echo RAN || echo FRESH)"

echo "P1: rm -rf $dist"
rm -rf "$dist"

build p1-rebuild
[ "$status" -eq 0 ] || { echo "P1 FAIL: rebuild after deleting dist failed"; exit 1; }
if [ "$ran" != yes ]; then
    echo "P1 FAIL: build script stayed Fresh after dist was deleted"
    exit 1
fi
[ -f "$dist/index.html" ] || { echo "P1 FAIL: rebuild left no $dist/index.html"; exit 1; }
echo "  p1-rebuild: ok, build script RAN, placeholder recreated"
echo "P1 PASS"

echo "P2: unchanged builds"
seq=()
for i in 1 2 3; do
    build "p2-build$i"
    [ "$status" -eq 0 ] || { echo "P2 FAIL: unchanged build $i failed"; exit 1; }
    state=$([ "$ran" = yes ] && echo RAN || echo FRESH)
    seq+=("$state")
    echo "  p2-build$i: ok, build script $state"
done
echo "P2 sequence: ${seq[*]}"
if [ "${seq[1]}" = FRESH ] && [ "${seq[2]}" = FRESH ]; then
    echo "P2 PASS"
    exit 0
fi
echo "P2 FAIL: build script not Fresh by the second unchanged build (sequence: ${seq[*]})"
exit 1
