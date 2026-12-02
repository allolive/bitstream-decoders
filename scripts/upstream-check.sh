#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-3.0-or-later
#
# Is there an upstream newer than what we build from?
#
#   scripts/upstream-check.sh [--open] [--todo FILE]
#
#   truehd, oamd   crates.io's newest stable version against vendor/<crate>/VENDORED.md
#                  (or the lock file, for a crate not vendored)
#   dca, auro      the newest harletty-bridge commit on main touching dca/ or auro/, against
#                  the baseline commit in vendor/<crate>/VENDORED.md
#   ffmpeg         FFmpeg's newest release, and the newest of the pinned release's series,
#                  against ffmpeg/PIN
#
# Without --open it only prints the issues it would open (a dry run). With --open (in CI, with
# GH_TOKEN) it opens one issue per upstream version, found again by its label and exact title
# so a version never gets a second one, and closes the issue of a version a newer one
# supersedes. --todo FILE writes, as a JSON array, the versions whose issue is open, is not
# labelled needs-agent and has no update/<crate>-<ver> branch yet: what to try
# scripts/vendor-update.sh on.

# shellcheck source=scripts/vendor-lib.sh
. "$(dirname "$0")/vendor-lib.sh"

open=0 todo=""
while [ $# -gt 0 ]; do
    case $1 in
        --open) open=1 ;;
        --todo) todo=$2; shift ;;
        *) die "usage: $0 [--open] [--todo FILE]" ;;
    esac
    shift
done

LABEL=upstream-update
REPO=${GITHUB_REPOSITORY:-allolive/bitstream-decoders}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
targets=$work/targets.jsonl
: >"$targets"

newer() { [ "$1" != "$2" ] && [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | tail -1)" = "$2" ]; }
title_of() { echo "Upstream update: $1 $2"; }

# commit list (markdown) of a GitHub compare, optionally only the commits touching a path
commit_list() {
    local repo=$1 from=$2 to=$3 path=${4:-} cmp total
    cmp=$(gh_api "repos/$repo/compare/$from...$to")
    total=$(jq -r .total_commits <<<"$cmp")
    if [ -n "$path" ]; then
        gh_api "repos/$repo/commits?sha=$to&path=$path&per_page=100" | jq -r '.[].sha' >"$work/pathshas"
        jq -r '.commits[] | [.sha, (.commit.message | split("\n")[0]), .commit.committer.date[0:10]] | @tsv' <<<"$cmp" \
            | grep -F -f "$work/pathshas" || true
    else
        jq -r '.commits[] | [.sha, (.commit.message | split("\n")[0]), .commit.committer.date[0:10]] | @tsv' <<<"$cmp"
    fi | tac | sed -n '1,100p' | while IFS=$'\t' read -r sha subj date; do
        echo "- [\`${sha:0:7}\`](https://github.com/$repo/commit/$sha) $date ${subj//</&lt;}"
    done
    echo
    echo "$total commits in the comparison${path:+ (listed: those touching \`$path/\`)}; at most 100 listed, newest first."
    if [ "$total" -gt 250 ]; then
        echo "GitHub's comparison returns only its oldest 250 commits: the link above has them all."
    fi
}

add_target() { # crate version label body-file
    jq -nc --arg c "$1" --arg v "$2" --arg l "$3" --arg t "$(title_of "$1" "$3")" --rawfile b "$4" \
        '{crate: $c, version: $v, label: $l, title: $t, body: $b}' >>"$targets"
}

check_crate() {
    local c=$1 cur new info repo ovcs nvcs b=$work/$1.md
    cur=$(baseline "$c")
    if [ -z "$cur" ]; then echo "$c: not a dependency here, skipped"; return; fi
    info=$(curl -fsSL -A "$UA" "https://crates.io/api/v1/crates/$c")
    new=$(jq -r .crate.max_stable_version <<<"$info")
    if ! newer "$cur" "$new"; then echo "$c: $cur, newest $new: up to date"; return; fi
    echo "$c: $cur -> $new"
    mkdir -p "$work/$c-old" "$work/$c-new"
    crate_fetch "$c" "$cur" "$work/$c-old"
    crate_fetch "$c" "$new" "$work/$c-new"
    ovcs=$(jq -r .git.sha1 "$work/$c-old/.cargo_vcs_info.json")
    nvcs=$(jq -r .git.sha1 "$work/$c-new/.cargo_vcs_info.json")
    repo=$(jq -r .crate.repository <<<"$info" | sed -E 's#https://github.com/([^/]+/[^/]+).*#\1#')
    {
        echo "<!-- upstream: crate=$c version=$new -->"
        echo "\`$c\` $new is on crates.io; we build from $cur."
        echo
        echo "- crate: https://crates.io/crates/$c/$new"
        echo "- published from: https://github.com/$repo/tree/$nvcs (as its \`.cargo_vcs_info.json\` says)"
        echo "- changes: https://github.com/$repo/compare/$ovcs...$nvcs"
        if [ -f "$work/$c-new/CHANGELOG.md" ]; then
            echo "- changelog: https://github.com/$repo/blob/$nvcs/$(jq -r '.path_in_vcs // ""' "$work/$c-new/.cargo_vcs_info.json" | sed 's#.$#&/#')CHANGELOG.md"
        fi
        echo
        echo "### Commits"
        echo
        commit_list "$repo" "$ovcs" "$nvcs"
        echo
        echo "To take it: \`scripts/vendor-update.sh $c $new\`."
    } >"$b"
    add_target "$c" "$new" "$new" "$b"
}

check_git() {
    local c=$1 cur repo new st b=$work/$1.md
    cur=$(baseline "$c")
    repo=$(git_repo "$c")
    new=$(gh_api "repos/$repo/commits?sha=$(git_branch "$c")&path=$(git_subdir "$c")&per_page=1" | jq -r '.[0].sha')
    st=$(gh_api "repos/$repo/compare/$cur...$new" | jq -r .status)
    case $st in
        identical|behind) echo "$c: ${cur:0:7}, newest touching $c/ ${new:0:7}: up to date"; return ;;
    esac
    echo "$c: ${cur:0:7} -> ${new:0:7} ($st)"
    {
        echo "<!-- upstream: crate=$c version=$new -->"
        echo "\`$(git_subdir "$c")/\` of $repo changed on $(git_branch "$c") after our baseline ${cur:0:7}: newest commit touching it ${new:0:7}."
        [ "$st" = diverged ] && echo && echo "**Our baseline is not an ancestor of $(git_branch "$c") (upstream history rewritten?).**"
        echo
        echo "- changes: https://github.com/$repo/compare/$cur...$new"
        echo "- the directory at that commit: https://github.com/$repo/tree/$new/$(git_subdir "$c")"
        echo
        echo "### Commits"
        echo
        commit_list "$repo" "$cur" "$new" "$(git_subdir "$c")"
        echo
        echo "To take it: \`scripts/vendor-update.sh $c $new\`."
    } >"$b"
    add_target "$c" "$new" "${new:0:7}" "$b"
}

check_ffmpeg() {
    local cur newest series v b
    cur=$(baseline ffmpeg)
    git ls-remote --tags --refs https://github.com/FFmpeg/FFmpeg.git 'n*' \
        | sed -n 's#.*refs/tags/n\([0-9]\+\.[0-9]\+\(\.[0-9]\+\)\?\)$#\1#p' | sort -V >"$work/ffv"
    newest=$(tail -1 "$work/ffv")
    series=$(grep -F "${cur%.*}." "$work/ffv" | grep -E "^${cur%.*}\.[0-9]+$" | tail -1 || true)
    local any=0
    for v in $(printf '%s\n' "$series" "$newest" | grep . | sort -uV); do
        newer "$cur" "$v" || continue
        any=1
        echo "ffmpeg: $cur -> $v"
        b=$work/ffmpeg-$v.md
        {
            echo "<!-- upstream: crate=ffmpeg version=$v -->"
            if [ "$v" = "$series" ]; then
                echo "FFmpeg $v, a release of the series we pin ($cur)."
            else
                echo "FFmpeg $v, a newer release series than the one we pin ($cur)."
            fi
            echo
            echo "- release: https://ffmpeg.org/releases/ffmpeg-$v.tar.xz"
            echo "- changelog: https://github.com/FFmpeg/FFmpeg/blob/n$v/Changelog"
            echo "- changes: https://github.com/FFmpeg/FFmpeg/compare/n$cur...n$v"
            echo
            echo "### Commits"
            echo
            commit_list FFmpeg/FFmpeg "n$cur" "n$v"
            echo
            echo "To take it: \`scripts/vendor-update.sh ffmpeg $v\`."
        } >"$b"
        add_target ffmpeg "$v" "$v" "$b"
    done
    [ $any -eq 1 ] || echo "ffmpeg: $cur, newest $newest (series ${series:-none}): up to date"
}

for c in truehd oamd; do check_crate "$c"; done
for c in dca auro; do check_git "$c"; done
check_ffmpeg

echo
if [ $open -eq 0 ]; then
    if [ ! -s "$targets" ]; then echo "dry run: no issue to open"; fi
    while IFS= read -r t; do
        echo "dry run: would open (unless an issue labelled $LABEL has this exact title)"
        echo "  title:  $(jq -r .title <<<"$t")"
        echo "  labels: $LABEL"
        jq -r .body <<<"$t" | sed 's/^/  | /'
        echo
    done <"$targets"
    if [ -n "$todo" ]; then jq -s '[.[] | {crate, version, label, title}]' "$targets" >"$todo"; fi
    exit 0
fi

# --- opening the issues (CI) -----------------------------------------------------------------
gh label create "$LABEL" --repo "$REPO" --color 1d76db --description "A newer upstream to take" --force >/dev/null
gh label create needs-agent --repo "$REPO" --color d93f0b --description "The scripted update failed: needs a person or an agent" --force >/dev/null
gh label create bit-identical --repo "$REPO" --color 0e8a16 --description "The private decode golden matched every case: may merge itself" --force >/dev/null
gh issue list --repo "$REPO" --label "$LABEL" --state all --limit 1000 --json number,title,state,labels >"$work/issues"
remote=$(git ls-remote --heads origin 'update/*' | sed 's#.*refs/heads/##')

: >"$work/todo"
while IFS= read -r t; do
    crate=$(jq -r .crate <<<"$t") label=$(jq -r .label <<<"$t") title=$(jq -r .title <<<"$t")
    num=$(jq -r --arg t "$title" '[.[] | select(.title == $t)][0].number // empty' "$work/issues")
    if [ -z "$num" ]; then
        url=$(jq -r .body <<<"$t" | gh issue create --repo "$REPO" --title "$title" --label "$LABEL" --body-file -)
        num=${url##*/}
        echo "opened #$num: $title"
        # an older version's open issue is superseded (not FFmpeg: its two series are separate)
        if [ "$crate" != ffmpeg ]; then
            jq -r --arg p "Upstream update: $crate " --arg t "$title" \
                '.[] | select(.state == "OPEN" and (.title | startswith($p)) and .title != $t) | .number' "$work/issues" \
                | while read -r old; do
                    gh issue close "$old" --repo "$REPO" --comment "Superseded by #$num." >/dev/null
                    echo "closed #$old (superseded by #$num)"
                done
        fi
        state=OPEN needs=false
    else
        state=$(jq -r --arg t "$title" '[.[] | select(.title == $t)][0].state' "$work/issues")
        needs=$(jq -r --arg t "$title" '[.[] | select(.title == $t)][0] | any(.labels[]; .name == "needs-agent")' "$work/issues")
        echo "exists #$num ($state): $title"
    fi
    if [ "$state" = OPEN ] && [ "$needs" = false ] && ! grep -qx "update/$crate-$label" <<<"$remote"; then
        jq -c --argjson n "$num" '{crate, version, label, title, issue: $n}' <<<"$t" >>"$work/todo"
    fi
done <"$targets"
if [ -n "$todo" ]; then jq -s . "$work/todo" >"$todo"; fi
