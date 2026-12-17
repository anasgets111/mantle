# Changelog and releases

## Changelog

Type each entry `Added`, `Changed`, `Fixed` or `Breaking`. Lead with
what the user sees or must edit; no engine internals. It is also the GitHub release notes.

## Tagging a release

`just tag-release X.Y.Z` sets the version, runs `just stubs`, dates the changelog's `Unreleased`,
commits (the hook checks) and tags `vX.Y.Z`. Pushing the tag publishes the release, so it is the
user's call.
