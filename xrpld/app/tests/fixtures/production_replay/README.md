# Production replay fixtures (test only)

This directory holds deterministic consensus replay fixtures. The running
node, production configuration and runtime NodeStore must never use it.

A fixture directory contains:

| File | Contents |
|---|---|
| `manifest.json` | Fixture version, parent and child sequences and hashes, expected transaction, account and ledger hashes, and resource limits. `manifest.template.json` shows the fields. |
| `parent.snapshot` | An immutable native NodeStore snapshot with the full canonical parent state |
| `child.json` | The canonical child header, transaction blobs, canonical order and expected transaction metadata |

The harness, `production_replay_fixture_is_isolated_and_bounded` in
`xrpld/app/tests/production_replay_fixture.rs`, is ignored by default and
needs an explicit `QUAXAR_PRODUCTION_REPLAY_FIXTURE` path. It refuses a path
that contains the live node state directory (`state/mainnet-probe`), checks
the manifest and that both payload files exist, and requires the fixture to
be at most 8 GiB and within the manifest's `max_fixture_bytes`, with
`max_replay_seconds` at most 120. It does not run the replay yet; that waits
for a capture tool that writes a full parent snapshot.
