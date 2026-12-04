# Releasing provenance

Applies when a task says to release, cut a version or bump the version. Do not bump the version in a feature or fix PR.

## What changes

The version bump touches exactly two files, as the 0.5.0 and 0.6.0 releases did. Stale-doc rewording (see the last section) may ride in the same PR; nothing else may.

- `Cargo.toml`: `version = "X.Y.Z"` in `[package]`.
- `Cargo.lock`: the `provenance` package entry. Run `cargo check` after editing `Cargo.toml` and commit the result. Do not edit the lock file by hand.

Nothing else holds the crate version. The CLI, the MCP server `serverInfo`, the relay handshake and the update notice all read `env!("CARGO_PKG_VERSION")`. Version strings in test fixtures are sample data; leave them alone.

## Choosing the number

Every release so far has bumped the minor (0.2.0 to 0.6.0). Until 1.0, a release with breaking changes bumps the minor. A release with only fixes may bump the patch.

## PR

- Title: `Release X.Y.Z`.
- Body, in this order:
  1. One line: bumps the version, and on merge the Release workflow tags `vX.Y.Z` and creates the GitHub release.
  2. `## What's in X.Y.Z (since vPREV)`: user-visible changes grouped under short headings, each ending in its PR number. List PRs with `git log vPREV..origin/main --oneline`.
  3. `## Breaking changes`: every renamed or removed command, flag, JSON field and file format, with PR numbers. End with: "These are pre-1.0 changes; no compatibility shims or migration paths are provided."
  4. `## Testing`: the three CI commands and the test counts.
- Run the checks first: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.

## After the version lands on main

- `.github/workflows/release.yml` tags `vX.Y.Z` and creates the release with generated notes. Do not tag or release by hand. If the GitHub release for that version already exists, the workflow does nothing. It checks for the release, not the tag.
- Replace the generated notes with the PR body sections: `gh release edit vX.Y.Z --notes-file FILE`.
- Check that `gh release list` shows `vX.Y.Z` as Latest.

## Docs that go stale at release

Search for wording that says a change is coming: `git grep -n -i "next release\|unreleased" -- README.md docs src`. Reword each hit that this release shipped, for example "Breaking change for the next release" becomes "Breaking change in X.Y.Z". Do this in the release PR.

## Do not

- Do not publish a release without the Breaking changes section when a change removed or renamed anything.
- Do not add aliases or migration code to soften a breaking change.
