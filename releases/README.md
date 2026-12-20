# Release notes

The release body summarizes changes since the preceding published release or
shows recent source history when the baseline is unavailable. In the feature
catalog at `RELEASE_NOTES.md`, give each feature a title, one or two sentences,
and a link to its documentation. Keep configuration details, caveats,
measurements, and implementation notes in the linked documents.

`.github/scripts/fork-release-notes.sh` links to the feature catalog at the
release source commit and links to the wait-for guide if it exists there. It
appends one line identifying the Codex source version, fork release tag, and
source commit.
