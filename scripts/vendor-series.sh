#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-3.0-or-later
#
# Our changes to each vendored crate, as an ordered patch series (vendor/<crate>/patches/).
#
#   scripts/vendor-series.sh check [crate...]   the upstream baseline + the series is exactly
#                                               vendor/<crate> (CI runs this)
#   scripts/vendor-series.sh regen [crate...]   write the series from baseline -> vendor/<crate>
#                                               (after changing a vendored file, commit both)
#
# With no crate named: every vendored crate (truehd, oamd, dca, auro, those present).

# shellcheck source=scripts/vendor-lib.sh
. "$(dirname "$0")/vendor-lib.sh"

mode=${1:-}
shift || true
[ "$mode" = check ] || [ "$mode" = regen ] || die "usage: $0 check|regen [crate...]"
crates=("$@")
if [ ${#crates[@]} -eq 0 ]; then
    for c in truehd oamd dca auro; do
        if vendored "$c"; then crates+=("$c"); fi
    done
fi

status=0
for crate in "${crates[@]}"; do
    vendored "$crate" || die "$crate: not vendored here"
    base=$(baseline "$crate")
    work=$(mktemp -d)
    upstream_import "$crate" "$base" "$work/upstream"
    strip_own "$ROOT/vendor/$crate" "$work/ours"
    case $mode in
        regen)
            n=$(series_regen "$work/upstream" "$work/ours" "$ROOT/vendor/$crate/patches")
            echo "$crate: $n patches against $base in vendor/$crate/patches"
            [ "$n" -gt 0 ] || rmdir "$ROOT/vendor/$crate/patches"
            ;;
        check)
            echo "== $crate: upstream $base + vendor/$crate/patches"
            cp -a "$work/upstream" "$work/applied"
            if series_apply "$ROOT/vendor/$crate/patches" "$work/applied" && tree_same "$work/applied" "$work/ours"; then
                echo "$crate: the series reproduces vendor/$crate exactly"
            else
                echo "$crate: the series does NOT reproduce vendor/$crate (scripts/vendor-series.sh regen $crate)"
                status=1
            fi
            ;;
    esac
    rm -rf "$work"
done
exit $status
