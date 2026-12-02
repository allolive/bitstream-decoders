#!/usr/bin/env bash
# SPDX-License-Identifier: LGPL-3.0-or-later
#
# Take a new upstream version into a branch update/<crate>-<ver>, with no judgement involved:
#
#   scripts/vendor-update.sh [--dry-run | --partial] <crate> <version|sha>
#
#   truehd, oamd   a crates.io version (the .crate is checked against the registry index)
#   dca, auro      a harletty-bridge commit on GitHub (full or abbreviated id)
#   ffmpeg         an FFmpeg release (the tarball's signature checked against FFmpeg's
#                  release key, by fingerprint)
#
# A vendored crate: the new upstream is imported and our series (vendor/<crate>/patches) is
# applied to it at --fuzz=0, a patch that is already in upstream or does not apply exactly
# stops the update. The series is then regenerated against the new baseline (offsets gone),
# VENDORED.md's baseline moved, Cargo.toml and Cargo.lock follow, and one commit is made on
# a new branch update/<crate>-<ver> (nothing is pushed). FFmpeg: ffmpeg/PIN, the README and
# CI's FFMPEG_VERSION follow the new release.
#
# --dry-run does the same in a throwaway worktree and prints the commit it would make.
# --partial, for a person or an agent taking a series that does not apply: every patch that
# applies is applied, the others leave their *.rej files in vendor/<crate>, the baseline and
# the manifests move as usual, and the branch is created with all of it uncommitted, to
# resolve by hand (then scripts/vendor-series.sh regen <crate>, the tests, a commit).
# The report (markdown, for the pull request or the issue) goes to $UPDATE_REPORT if set.
#
# Exit: 0 branch made, 2 the series does not apply, 3 already at that version, 1 other errors.

# shellcheck source=scripts/vendor-lib.sh
. "$(dirname "$0")/vendor-lib.sh"

dry=0 partial=""
case ${1:-} in
    --dry-run) dry=1; shift ;;
    --partial) partial="keep-going"; shift ;;
esac
[ $# -eq 2 ] || die "usage: $0 [--dry-run | --partial] <crate> <version|sha>"
crate=$1 want=$2
kind=$(upstream_kind "$crate")
report=${UPDATE_REPORT:-$(mktemp)}
: >"$report"
say() { echo "$*" | tee -a "$report"; }

FFMPEG_KEY=FCF986EA15E6E293A5644F10B4322F04D67658D8

# the version as named in the branch: a commit by its short id
if [ "$kind" = git ]; then
    sha=$(resolve_sha "$crate" "$want")
    [[ $sha =~ ^[0-9a-f]{40}$ ]] || die "$crate: no commit '$want' in $(git_repo "$crate")"
    new=$sha label=${sha:0:7}
    old=$(baseline "$crate")
    case $(gh_api "repos/$(git_repo "$crate")/compare/$old...$new" | jq -r .status) in
        behind) die "$crate: ${new:0:7} is older than our baseline ${old:0:7}" ;;
    esac
else
    new=$want label=$want
fi
branch=update/$crate-$label
old=$(baseline "$crate")
[ -n "$old" ] || die "$crate: no baseline found (not a dependency here?)"
if [ "$old" = "$new" ]; then
    echo "$crate: already at $new"
    exit 3
fi

if [ $dry -eq 1 ]; then
    tree=$(mktemp -d)
    git -C "$ROOT" worktree add -q --detach "$tree" HEAD
    trap 'git -C "$ROOT" worktree remove --force "$tree"' EXIT
    ROOT=$tree
else
    git -C "$ROOT" diff --quiet HEAD || die "the work tree has changes: commit or stash them first"
    git -C "$ROOT" rev-parse -q --verify "refs/heads/$branch" >/dev/null && die "branch $branch exists"
fi
cd "$ROOT" || exit 1
work=$(mktemp -d)

say "## $crate: $old -> $new"
say ""

case $kind in
crate|git)
    if vendored "$crate"; then
        upstream_import "$crate" "$new" "$work/upstream"
        cp -a "$work/upstream" "$work/applied"
        say "### Our series (vendor/$crate/patches), applied to the new upstream at --fuzz=0"
        say ""
        say '```'
        rejected=0
        if ! series_apply "$ROOT/vendor/$crate/patches" "$work/applied" $partial | tee -a "$report"; then
            say '```'
            say ""
            say "The series does not apply to $crate $new. Each failure above names the patch and"
            say "shows its rejected hunks; an already-applied (or reversed) patch means upstream took"
            say "that change: drop it from the series and say so in VENDORED.md."
            [ -n "$partial" ] || exit 2
            rejected=1
        fi
        say '```'
        say ""
        # the copy: everything but our own files, replaced
        find "vendor/$crate" -mindepth 1 -maxdepth 1 ! -name VENDORED.md ! -name patches -exec rm -rf {} +
        cp -a "$work/applied/." "vendor/$crate/"
        if [ $rejected -eq 0 ]; then
            n=$(series_regen "$work/upstream" "$work/applied" "vendor/$crate/patches")
            [ "$n" -gt 0 ] || rmdir "vendor/$crate/patches"
        fi
        # VENDORED.md's baseline
        md=vendor/$crate/VENDORED.md
        if [ "$kind" = git ]; then
            date=$(gh_api "repos/$(git_repo "$crate")/commits/$new" | jq -r '.commit.committer.date[0:10]')
            oldv=$(grep -o 'crate[[:space:]]*version [0-9][0-9.]*' "$md" | head -1 | grep -o '[0-9][0-9.]*$' || true)
            newv=$(manifest_version "vendor/$crate/Cargo.toml")
            OLD=$old NEW=$new O7=${old:0:7} N7=${new:0:7} DATE=$date OV=$oldv NV=$newv perl -0pi -e '
                s/\Q$ENV{OLD}\E(\s*\()\d{4}-\d{2}-\d{2}/$ENV{NEW}$1$ENV{DATE}/g;
                s/\Q$ENV{OLD}\E/$ENV{NEW}/g;
                s/\b\Q$ENV{O7}\E\b/$ENV{N7}/g;
                s/(crate\s+version\s+)\Q$ENV{OV}\E/$1$ENV{NV}/ if length $ENV{OV};
            ' "$md"
        else
            oldvcs=$(git show "HEAD:vendor/$crate/.cargo_vcs_info.json" 2>/dev/null | jq -r .git.sha1 || true)
            newvcs=$(jq -r .git.sha1 "vendor/$crate/.cargo_vcs_info.json" 2>/dev/null || true)
            # the first paragraph (where it comes from) names the baseline; the upstream commit
            # the crate was published from is named wherever it is
            OLD=$old NEW=$new OVCS=$oldvcs NVCS=$newvcs perl -0pi -e '
                my ($head, $rest) = split /\n\n/, $_, 2;
                $head =~ s/(?<![\w.])\Q$ENV{OLD}\E(?![\w.])/$ENV{NEW}/g;
                $_ = defined $rest ? "$head\n\n$rest" : $head;
                if (length $ENV{OVCS} && length $ENV{NVCS}) {
                    s/\Q$ENV{OVCS}\E/$ENV{NVCS}/g;
                    my ($o, $n) = (substr($ENV{OVCS}, 0, 7), substr($ENV{NVCS}, 0, 7));
                    s/\b\Q$o\E\b/$n/g;
                }
            ' "$md"
        fi
        stale=$(grep -n -F "$old" "$md" || true)
        [ "$kind" = git ] && stale=$(grep -n -E "\b${old:0:7}\b" "$md" || true)
        if [ -n "$stale" ]; then
            say "### VENDORED.md still names $old (prose to read)"
            say ""
            say '```'
            say "$stale"
            say '```'
            say ""
        fi
    fi
    # the manifest's requirement (a direct dependency) and the lock file
    if [ "$kind" = crate ]; then
        OLD=$old NEW=$new C=$crate perl -pi -e '
            s/^(\Q$ENV{C}\E\s*=\s*")\Q$ENV{OLD}\E"/$1$ENV{NEW}"/;
            s/^(#.*\b\Q$ENV{C}\E\s+)\Q$ENV{OLD}\E\b/$1$ENV{NEW}/;
        ' Cargo.toml
    fi
    if command -v cargo >/dev/null; then
        if vendored "$crate"; then
            cargo update -q -p "$crate"
        else
            cargo update -q -p "$crate" --precise "$new"
        fi
    else
        note "cargo not found: Cargo.lock not updated"
    fi
    ;;
ffmpeg)
    url=https://ffmpeg.org/releases/ffmpeg-$new.tar.xz
    curl -fsSL -A "$UA" -o "$work/ffmpeg.tar.xz" "$url" || die "ffmpeg $new: no $url"
    curl -fsSL -A "$UA" -o "$work/ffmpeg.tar.xz.asc" "$url.asc" || die "ffmpeg $new: no signature"
    curl -fsSL -A "$UA" -o "$work/key.asc" https://ffmpeg.org/ffmpeg-devel.asc
    export GNUPGHOME=$work/gnupg
    mkdir -m 700 "$GNUPGHOME"
    gpg -q --import "$work/key.asc" 2>/dev/null
    gpg --status-fd 1 --verify "$work/ffmpeg.tar.xz.asc" "$work/ffmpeg.tar.xz" 2>/dev/null \
        | grep -q "^\[GNUPG:\] VALIDSIG $FFMPEG_KEY " || die "ffmpeg $new: not signed by FFmpeg's release key $FFMPEG_KEY"
    sum=$(sha256sum "$work/ffmpeg.tar.xz" | cut -d' ' -f1)
    oldsum=$(sed -n 's/^sha256=//p' ffmpeg/PIN)
    sed -i "s|^version=.*|version=$new|; s|^url=.*|url=$url|; s|^sha256=.*|sha256=$sum|" ffmpeg/PIN
    OLD=$old NEW=$new OS=$oldsum NS=$sum perl -pi -e '
        s/ffmpeg-\Q$ENV{OLD}\E\.tar/ffmpeg-$ENV{NEW}.tar/g; s/\Q$ENV{OS}\E/$ENV{NS}/g;
        s/^(\s*FFMPEG_VERSION:\s*"?)\Q$ENV{OLD}\E("?)\s*$/$1$ENV{NEW}$2\n/;
    ' README.md .github/workflows/ci.yml
    say "FFmpeg $new, signed by FFmpeg's release key ($FFMPEG_KEY); sha256 $sum."
    say ""
    ;;
esac

say "### Files"
say ""
say '```'
git add -A
say "$(git diff --cached --stat | tail -n 25)"
say '```'
rm -rf "$work"

msg="vendor/$crate: upstream $label"
[ "$kind" = ffmpeg ] && msg="ffmpeg: release $new"
body="$crate $old -> $new, taken by scripts/vendor-update.sh: the upstream import with our series re-applied (patch --fuzz=0), the series regenerated against the new baseline."
[ "$kind" = ffmpeg ] && body="FFmpeg $old -> $new: ffmpeg/PIN, the README and CI's FFMPEG_VERSION, by scripts/vendor-update.sh."
if [ "${rejected:-0}" -eq 1 ]; then
    git reset -q
    git switch -q -c "$branch"
    echo
    echo "branch $branch, uncommitted: the patches that did not apply left these to resolve"
    find "vendor/$crate" -name '*.rej' | sed 's/^/    /'
    echo "Resolve each (keep what VENDORED.md says the change is for), delete the .rej files, then"
    echo "    scripts/vendor-series.sh regen $crate && scripts/vendor-series.sh check $crate"
    echo "run the tests, and commit (\"$msg\", with what had to be resolved and why)."
    exit 2
elif [ $dry -eq 1 ]; then
    echo
    echo "dry run: would create branch $branch with the commit"
    echo "    $msg"
    echo "and open a pull request 'Update $crate to $label' with the report above."
else
    git switch -q -c "$branch"
    git commit -q -s -m "$msg" -m "$body"
    echo "branch $branch: $(git log -1 --format='%h %s')"
fi
