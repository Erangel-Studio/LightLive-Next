# Installer handoff

The updater port is a stateful service. Keep the same instance for a user action:

1. `check(channel)` selects exactly one signed manifest newer than the running version. A failed, skipped or empty check clears the previous selection. Build metadata alone is not a newer version.
2. `download(manifest)` is accepted only for that selection. Checking, downloading and installing share a single operation slot. An overlapping operation returns a busy error; cancellation wakes a stalled download before unlinking its channel-local partial files.
3. Bytes from an HTTP 206 response may be appended only if its Content-Range begins at the saved offset, covers the complete remaining resource, and its total matches the signed size. A 200 response restarts from zero. Progress reaches 100 only after size/digest checks and promotion.
4. `install_and_restart(path)` accepts only this instance's completed download. It never directly executes the caller path. It checks containment and regular-file identity and hands off a freshly rehashed copy under a newly-created private channel subdirectory. Windows holds a read-only sharing handle through process creation. macOS invokes the absolute system `open` binary with a separate argument (no shell). Local malware that already controls the same account/OS is outside these guarantees.

A successful OS handoff leaves its private staging copy in place because macOS may open the package asynchronously. Error paths remove the staging copy. Unit tests use signed local fixtures and never launch a real installer. Platform packaging, OS trust dialogs and application relaunch after an actual installation need host acceptance.
