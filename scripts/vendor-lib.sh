# SPDX-License-Identifier: LGPL-3.0-or-later
# shellcheck shell=bash
#
# Shared by scripts/vendor-series.sh, scripts/vendor-update.sh and scripts/upstream-check.sh:
# where each vendored crate comes from, how its upstream baseline is fetched, and how our
# change series (vendor/<crate>/patches/*.patch) is applied and regenerated.
#
# A vendored tree is, exactly: the upstream import (upstream_import) with the series applied
# in order by GNU patch at --fuzz=0. Our own metadata, VENDORED.md and patches/, sits next to
# it and is not part of the series. scripts/vendor-series.sh check proves the equation.

set -euo pipefail

UA="bitstream-decoders-upstream-check (+https://github.com/allolive/bitstream-decoders)"
ROOT=$(git rev-parse --show-toplevel)

# Files of ours in a vendored directory that are not upstream's and not in the series.
OWN_FILES=(VENDORED.md patches)

die() { echo "error: $*" >&2; exit 1; }
note() { echo "$*" >&2; }

# ---------------------------------------------------------------------------------------------
# The upstreams

# kind of an upstream: crate (crates.io), git (a GitHub repository's subdirectory), ffmpeg
upstream_kind() {
    case $1 in
        truehd|oamd) echo crate ;;
        dca|auro) echo git ;;
        ffmpeg) echo ffmpeg ;;
        *) die "unknown upstream '$1' (truehd, oamd, dca, auro, ffmpeg)" ;;
    esac
}

# the GitHub repository a git upstream lives in, and its subdirectory
git_repo() { echo harletty/harletty-bridge; }
git_branch() { echo main; }
git_subdir() { echo "$1"; }

# upstream_import <crate> <version|sha> <dest>: the upstream files our copy starts from.
upstream_import() {
    local crate=$1 ref=$2 dest=$3
    mkdir -p "$dest"
    case $(upstream_kind "$crate") in
        crate)
            crate_fetch "$crate" "$ref" "$dest"
            # oamd's package carries its repository's CI and ignore file: not part of the crate
            if [ "$crate" = oamd ]; then rm -rf "$dest/.github" "$dest/.gitignore"; fi
            ;;
        git)
            local tmp
            tmp=$(mktemp -d)
            github_tarball "$(git_repo "$crate")" "$ref" "$tmp"
            [ -d "$tmp/$crate" ] || die "$crate: no $crate/ in $(git_repo "$crate") at $ref"
            cp -a "$tmp/$crate/." "$dest/"
            case $crate in
                dca)
                    # research tools, not needed to build
                    rm -rf "$dest/examples" "$dest/fuzz"
                    # the two core fixtures, from the repository's harletty/ crate
                    mkdir -p "$dest/tests/fixtures"
                    cp "$tmp/harletty/tests/fixtures/dts_core_tone_10f.dts" \
                       "$tmp/harletty/tests/fixtures/dts_core_96k_mono_tone_10f.dts" "$dest/tests/fixtures/"
                    ;;
                auro)
                    # auro/ has no licence file of its own: the repository root's Apache-2.0 text
                    cp "$tmp/LICENSE" "$dest/LICENSE"
                    ;;
            esac
            rm -rf "$tmp"
            ;;
        ffmpeg) die "ffmpeg is pinned (ffmpeg/PIN), not vendored" ;;
    esac
}

# crate_fetch <name> <version> <dest>: the published .crate, checked against the registry
# index's checksum.
crate_fetch() {
    local name=$1 ver=$2 dest=$3 tmp want got
    tmp=$(mktemp -d)
    curl -fsSL -A "$UA" -o "$tmp/c.crate" "https://static.crates.io/crates/$name/$name-$ver.crate" \
        || die "$name $ver: not on crates.io"
    want=$(curl -fsSL -A "$UA" "https://index.crates.io/$(index_path "$name")" \
        | jq -r --arg v "$ver" 'select(.vers == $v) | .cksum')
    got=$(sha256sum "$tmp/c.crate" | cut -d' ' -f1)
    [ -n "$want" ] && [ "$want" = "$got" ] || die "$name $ver: checksum $got, the index says '${want}'"
    tar xzf "$tmp/c.crate" -C "$dest" --strip-components=1
    rm -rf "$tmp"
}

index_path() {
    local n=$1
    case ${#n} in
        1) echo "1/$n" ;;
        2) echo "2/$n" ;;
        3) echo "3/${n:0:1}/$n" ;;
        *) echo "${n:0:2}/${n:2:2}/$n" ;;
    esac
}

github_tarball() {
    local repo=$1 sha=$2 dest=$3
    [[ $sha =~ ^[0-9a-f]{40}$ ]] || die "$repo: '$sha' is not a full commit id"
    curl -fsSL -A "$UA" "https://codeload.github.com/$repo/tar.gz/$sha" | tar xz -C "$dest" --strip-components=1
}

# gh_api <path>: the GitHub REST API, through gh when it is there (authenticated: higher rate
# limit), else plain curl (public repositories need no token).
gh_api() {
    if command -v gh >/dev/null && { [ -n "${GH_TOKEN:-}" ] || gh auth status >/dev/null 2>&1; }; then
        gh api -H "Accept: application/vnd.github+json" "$1"
    else
        curl -fsSL -A "$UA" -H "Accept: application/vnd.github+json" "https://api.github.com/$1"
    fi
}

# resolve_sha <crate> <ref>: a git upstream's full commit id
resolve_sha() {
    gh_api "repos/$(git_repo "$1")/commits/$2" | jq -r .sha
}

# ---------------------------------------------------------------------------------------------
# Where we are

# baseline <crate>: the upstream version or commit the vendored copy (or the pin) is at
baseline() {
    local crate=$1 dir=$ROOT/vendor/$1 v=""
    case $(upstream_kind "$crate") in
        git)
            [ -f "$dir/VENDORED.md" ] || die "$crate: no vendor/$crate/VENDORED.md"
            v=$(sed -n 's/^Baseline: commit \([0-9a-f]\{40\}\).*/\1/p' "$dir/VENDORED.md" | head -1)
            [ -n "$v" ] || die "$crate: no 'Baseline: commit <40 hex>' line in vendor/$crate/VENDORED.md"
            ;;
        crate)
            if [ -f "$dir/VENDORED.md" ]; then
                v=$(sed -n "s/.*\`$crate\` crate, version \([0-9][0-9A-Za-z.+-]*[0-9A-Za-z]\).*/\1/p" "$dir/VENDORED.md" | head -1)
            fi
            if [ -z "$v" ] && [ -f "$dir/Cargo.toml" ]; then
                v=$(manifest_version "$dir/Cargo.toml")
            fi
            if [ -z "$v" ]; then
                # not vendored: the version the lock file resolves (a dependency of a dependency)
                v=$(awk -v n="$crate" '$0=="name = \"" n "\"" {getline; gsub(/version = |"/, ""); print; exit}' "$ROOT/Cargo.lock")
            fi
            ;;
        ffmpeg) v=$(sed -n 's/^version=//p' "$ROOT/ffmpeg/PIN") ;;
    esac
    echo "$v"
}

manifest_version() {
    awk '/^\[package\]/ {p=1; next} /^\[/ {p=0} p && /^version *=/ {gsub(/^version *= *|"/, ""); print; exit}' "$1"
}

# vendored <crate>: whether the crate is a vendored copy here
vendored() { [ -d "$ROOT/vendor/$1" ] && [ "$(upstream_kind "$1")" != ffmpeg ]; }

# ---------------------------------------------------------------------------------------------
# The series

# own_excluded <dir>: copy of <dir> without our metadata, into stdout's named temp dir
strip_own() {
    local src=$1 dest=$2 f
    mkdir -p "$dest"
    cp -a "$src/." "$dest/"
    for f in "${OWN_FILES[@]}"; do rm -rf "${dest:?}/$f"; done
}

# series_apply <patches dir> <tree> [keep-going]: each patch in name order, --fuzz=0; an
# already-applied or reversed patch is a failure, never skipped. On failure prints which patch
# and its rejects, and stops, or with keep-going applies the rest too (leaving the *.rej files).
series_apply() {
    local dir=$1 tree=$2 keep=${3:-} p out failed=0 mark
    [ -d "$dir" ] || return 0
    mark=$(mktemp)
    for p in "$dir"/*.patch; do
        [ -e "$p" ] || continue
        touch "$mark"
        if ! out=$(patch -d "$tree" -p1 --fuzz=0 --forward --no-backup-if-mismatch -i "$p" </dev/null 2>&1); then
            echo "FAILED: $(basename "$p")"
            while IFS= read -r l; do echo "    $l"; done <<<"$out"
            find "$tree" -name '*.rej' -newer "$mark" -print0 | while IFS= read -r -d '' r; do
                echo "--- reject: ${r#"$tree"/}"
                cat "$r"
            done
            failed=1
            [ -n "$keep" ] && continue
            rm -f "$mark"
            return 1
        fi
        if grep -q 'with fuzz' <<<"$out"; then
            echo "FAILED: $(basename "$p") applied with fuzz"; echo "$out"; return 1
        fi
        echo "applied: $(basename "$p")$(grep -o 'offset -\?[0-9]* lines\?' <<<"$out" | sort -u | sed 's/^/ (/; s/$/)/' | tr -d '\n')"
    done
    rm -f "$mark"
    return $failed
}

# series_regen <upstream tree> <ours tree> <patches dir>: one patch per changed file, in path
# order, the series that turns the upstream tree into ours. Binary differences are refused: an
# upstream binary belongs to the import, ours to the tree as a file of its own.
series_regen() {
    local base=$1 ours=$2 out=$3 g n path name
    g=$(mktemp -d)
    git -C "$g" init -q
    cp -a "$base/." "$g/"
    git -C "$g" add -A -f
    git -C "$g" -c user.name=series -c user.email=series@localhost commit -qm baseline --allow-empty
    find "$g" -mindepth 1 -maxdepth 1 ! -name .git -exec rm -rf {} +
    cp -a "$ours/." "$g/"
    git -C "$g" add -A -f
    if git -C "$g" diff --cached --numstat | grep -q '^-	-	'; then
        git -C "$g" diff --cached --numstat | grep '^-	-	' >&2
        rm -rf "$g"
        die "binary changes cannot be in the series"
    fi
    rm -rf "$out"
    mkdir -p "$out"
    n=0
    while IFS= read -r -d '' path; do
        n=$((n + 1))
        name=$(printf '%04d-%s.patch' "$n" "$(echo "$path" | tr '/' '-')")
        {
            echo "Subject: $path"
            echo
            echo "Our change to the upstream file (vendor/*/VENDORED.md says what it is)."
            echo "Regenerated by scripts/vendor-series.sh; applied in order with patch -p1 --fuzz=0."
            echo "---"
            git -C "$g" -c core.quotePath=false diff --cached --no-renames --no-ext-diff -- "$path"
        } >"$out/$name"
    done < <(git -C "$g" -c core.quotePath=false diff --cached --name-only --no-renames -z | sort -z)
    rm -rf "$g"
    echo "$n"
}

# tree_same <a> <b>: identical contents and executable bits
tree_same() {
    diff -r "$1" "$2" >&2 || return 1
    diff <(cd "$1" && find . -type f -perm -u+x | sort) <(cd "$2" && find . -type f -perm -u+x | sort) >&2 || return 1
}
