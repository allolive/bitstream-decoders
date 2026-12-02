# Upstream updates

The vendored crates and the FFmpeg release follow their upstreams through a scripted path.
Nothing on it makes a judgement: a step either reproduces exactly what it is given or stops
and says why.

| Upstream | Where we are | Where upstream is |
|---|---|---|
| `truehd`, `oamd` | `vendor/<crate>/VENDORED.md` (the crates.io version) | crates.io's newest stable version |
| `dca`, `auro` | `vendor/<crate>/VENDORED.md` (`Baseline: commit …`) | the newest commit on harletty-bridge's `main` that touches `dca/` or `auro/` |
| FFmpeg | `ffmpeg/PIN` | the newest release of the pinned series, and the newest release |

## Our changes as a series

Each vendored crate is its upstream baseline with our changes on top, and the changes are
kept as an ordered patch series, one patch per file changed or added, in
`vendor/<crate>/patches/`. `VENDORED.md` still says what each change is and why; the series is
the same changes in a form a script can carry onto a new upstream.

    scripts/vendor-series.sh check [crate...]   # baseline + series == vendor/<crate>, exactly
    scripts/vendor-series.sh regen [crate...]   # rewrite the series from vendor/<crate>

The baseline is fetched from upstream (the published `.crate`, checked against the crates.io
index; harletty-bridge's tarball for the commit) and the series applied with GNU patch at
`--fuzz=0`. A patch upstream already contains is a failure, not skipped. `VENDORED.md` and
`patches/` are ours and are not part of the series. CI's `vendored series` job runs `check`:
after changing a vendored file, run `regen` for its crate and commit the series with the change.

What the import takes from upstream besides the crate's own directory is in
`scripts/vendor-lib.sh` (`upstream_import`): dca leaves out upstream's `examples/` and
`fuzz/` and takes two core fixtures from `harletty/tests/fixtures/`; auro takes the
repository's root `LICENSE`; oamd's package leaves out `.github/` and `.gitignore`.

## Detection: one issue per upstream version

`.github/workflows/upstream.yml` runs every day (and by hand) `scripts/upstream-check.sh
--open`. For each upstream newer than ours it opens an issue labelled `upstream-update`,
titled `Upstream update: <crate> <version or short commit>`, with the changelog and
comparison links and the upstream commit list. The label and the exact title find it again,
so a version never gets a second issue, and a closed issue is not reopened. A newer version
of the same crate closes the older version's open issue as superseded (FFmpeg's series
release and newer-series release are kept apart).

Without `--open` the script prints what it would open:

    scripts/upstream-check.sh

## The update: scripted, no judgement

For each open `upstream-update` issue that is not labelled `needs-agent` and has no branch
yet, the workflow runs

    scripts/vendor-update.sh <crate> <version|sha>

which imports the new upstream, applies our series at `--fuzz=0`, regenerates the series
against the new baseline (no offsets left), moves the baseline in `VENDORED.md`, updates
`Cargo.toml` and `Cargo.lock`, and commits on a new branch `update/<crate>-<ver>`. For FFmpeg
it checks the release tarball's signature against FFmpeg's release key (by fingerprint) and
updates `ffmpeg/PIN`, the README and CI's `FFMPEG_VERSION`. `--dry-run` does it all in a
throwaway worktree and prints the commit it would make.

Then the workflow builds FFmpeg and runs the tests (the library with and without the E-AC-3
core, the vendored crates', the series check). If all pass it pushes the branch and opens a
pull request (`Closes #<issue>`, labelled `upstream-update`, with the script's report), and
dispatches CI on the branch: a pull request opened with the workflow's own token starts no
workflow by itself, and the dispatched run's checks land on the same head commit.

If the series does not apply, the build fails or a test fails, the issue gets the report
(which patch, its rejected hunks, the end of the test log) and the label `needs-agent`, and
the daily run leaves it alone from then on.

## Merging: only bit-identical, only after `golden`

A downstream job outside this repository decodes a 93-case golden corpus with the pull
request's library, on x86_64 and on aarch64 (under qemu), and compares every case's hash
with the recorded one. It reports with a token of the owner's:

- the commit status `golden` on the pull request's head: `success` when every case matches,
  `failure` otherwise;
- the label `bit-identical` when every case matches, or a comment naming the cases that
  changed when not.

`.github/workflows/automerge.yml` turns auto-merge (squash) on when `bit-identical` is added
by the repository owner to a pull request from an `update/*` branch of this repository, for
the head commit it was found on. Auto-merge then waits for every required check, `golden`
among them. A later push to the branch takes the label and the auto-merge off again. A pull
request whose cases changed is never merged by automation.

## Settings to turn on (not done by the scripts)

These are repository settings, made once by the owner. Until they are, the workflows open
issues and pull requests but nothing merges itself.

1. Actions may open pull requests, and the default token stays read-only:

       gh api -X PUT repos/allolive/bitstream-decoders/actions/permissions/workflow \
         -f default_workflow_permissions=read -F can_approve_pull_request_reviews=true

   (Settings > Actions > General > Workflow permissions: "Read repository contents and
   packages permissions" and "Allow GitHub Actions to create and approve pull requests".)

2. Auto-merge allowed, squash allowed, merged branches deleted:

       gh api -X PATCH repos/allolive/bitstream-decoders \
         -F allow_auto_merge=true -F allow_squash_merge=true -F delete_branch_on_merge=true

3. A ruleset on the default branch: changes by pull request only, the CI checks and `golden`
   required. The CI checks are pinned to GitHub Actions (app id 15368) so that no other
   token can post them; `golden` is a commit status from the owner's token, so it takes no
   app. The repository admin role (id 5) may bypass it always, so the owner's own pushes and
   merges work as before; the workflows' token cannot bypass it.

       gh api -X POST repos/allolive/bitstream-decoders/rulesets --input - <<'JSON'
       {
         "name": "main: checks before merge",
         "target": "branch",
         "enforcement": "active",
         "conditions": { "ref_name": { "include": ["~DEFAULT_BRANCH"], "exclude": [] } },
         "bypass_actors": [ { "actor_id": 5, "actor_type": "RepositoryRole", "bypass_mode": "always" } ],
         "rules": [
           { "type": "deletion" },
           { "type": "non_fast_forward" },
           { "type": "pull_request", "parameters": {
               "required_approving_review_count": 0,
               "dismiss_stale_reviews_on_push": false,
               "require_code_owner_review": false,
               "require_last_push_approval": false,
               "required_review_thread_resolution": false,
               "allowed_merge_methods": ["merge", "squash", "rebase"] } },
           { "type": "required_status_checks", "parameters": {
               "strict_required_status_checks_policy": false,
               "do_not_enforce_on_create": false,
               "required_status_checks": [
                 { "context": "build and test (x86_64)", "integration_id": 15368 },
                 { "context": "build and test (aarch64, under qemu)", "integration_id": 15368 },
                 { "context": "vendored series", "integration_id": 15368 },
                 { "context": "golden" } ] } }
         ]
       }
       JSON

   Check it afterwards with `gh api repos/allolive/bitstream-decoders/rulesets` (and in
   Settings > Rules > Rulesets, where the bypass list should read "Repository admin").

The labels (`upstream-update`, `needs-agent`, `bit-identical`) are created by the detection
run.

## Known limits

- The squash merge is made with the workflow's token, so it starts no `push` run of CI on
  `main`; the same tree has passed CI on the pull request.
- FFmpeg's newer release series gets an issue like any update, and a pull request when it
  builds and passes; it merges itself only if it is bit-identical like any other.
- Prose in `VENDORED.md` that names the old baseline outside the source paragraph and the
  `Baseline:` line is not rewritten; the update's report lists those lines.
