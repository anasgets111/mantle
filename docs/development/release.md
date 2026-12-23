# Changelog and releases

## Changelog

Add one bullet, on one line, under `### Breaking`, `### Added`, `### Changed` or `### Fixed` (in that
order, never empty), beside entries on the same API, else last. Open with the API or subject in bold,
plus the compositors if only some have it. Say what the user sees in one or two sentences, no engine
internals, and link the book page (`guide/input.md#pointer`). End a `Breaking` entry with `**Edit:**`
and the change to make. It is also the GitHub release notes, where links out of `docs/` break.

## Tagging a release

First merge `Unreleased` entries on one API, move the biggest up, and open the section with two
sentences: what is new, and which configs need an edit.

`just tag-release X.Y.Z` sets the version, runs `just stubs`, dates the changelog's `Unreleased`,
commits (the hook checks) and tags `vX.Y.Z`. Pushing the tag publishes the release, so it is the
user's call.
