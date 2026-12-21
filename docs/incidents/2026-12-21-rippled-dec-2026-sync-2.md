# rippled develop sync, December 2026, part 2

- Date: 2026-12-21
- Branch: `sync/rippled-dec-2026-2`, from `d9090bf2`
- Upstream range: `XRPLF/xrpld` (rippled) `develop` `7057cff334..02092423c4`,
  excluding commits already in the `3.5.0` tag (ported in the 3.5.0 sync).
  91 commits: 44 code or test commits, 47 ci, build, docs or chore commits.

The work was split into four groups, each with its own report:

| Group | Report | Ported | Already matched or N/A |
|---|---|---|---|
| Ledger and transaction semantics | [ledger](2026-12-21-rippled-dec-2026-sync-2-ledger.md) | 6 | 2 |
| AMM and ledger-entry wrapper refactors | [amm-entries](2026-12-21-rippled-dec-2026-sync-2-amm-entries.md) | 0 | 15 |
| Overlay, node store, SHAMap, crypto | [overlay](2026-12-21-rippled-dec-2026-sync-2-overlay.md) | 2 fixes, 4 tests | 4 |
| RPC and test coverage | [rpc-tests](2026-12-21-rippled-dec-2026-sync-2-rpc-tests.md) | 2 fixes, 4 tests | 51 |

## What changes

Gated on `fixCleanup3_6_0` (not enabled on any network yet):

- The confidential-MPT invariant rejects an `OutstandingAmount` increase when
  `ConfidentialOutstandingAmount` changes (#8953).
- A payment step cannot issue an IOU to an unauthorized holder, even over a
  line with a balance (#8650).
- Persistent deletes (unfunded offers, expired credentials, expired NFToken
  offers, AMM trust lines) are recorded explicitly and replayed after a tec
  reset, capped at 512 (#8739). Only transaction-independent removals are
  kept: a self-crossed offer is no longer removed when the transaction fails
  (#8772).
- AccountDelete returns `tecINTERNAL` for an unowned entry in an owner
  directory (#8869).

Not gated:

- **Serialization:** a 3-byte VL length above 918,744 bytes (the most the
  encoder can write) is refused, as rippled 3.5.0 already does. quaxar had
  missed this part of e20f448a71 and accepted lengths up to 929,984.
  `STValidation::is_valid` returns false instead of panicking when the signed
  fields cannot be re-serialized.
- **Peers:** `get_node_fat` stops at the room left in a TMGetLedger reply
  instead of walking the whole subtree first (#8656). The bytes sent do not
  change.
- **Batch preflight:** a zero-account BatchSigner is rejected up front, and
  signer keys are checked before membership (#8743). Only `tem` results
  change.
- **RPC:** `book_offers` reports parameter errors before `tooBusy` and ledger
  lookup errors. `get_aggregate_price` honours `ledger_hash`/`ledger_index`,
  carries ledger fields on errors and success, and reports malformed elements
  as `invalidParams` (#8626). `account_objects` with
  `deletion_blockers_only` adds amm, loan_broker, loan and sponsorship
  (#8869). sign/submit fall back to the open ledger's base fee when the fee
  cannot be calculated (#8725).

8e03be8a4d (custom DER parsing removed) does not change which secp256k1
signatures are accepted; quaxar already used libsecp256k1's strict parser.

## Testing

`cargo test --release --workspace`: 17,420 passed, 10 ignored, 4 failed.
All four failures happen on `d9090bf2` too and are unrelated to this sync:

- `network::network_ops::networkops_preprocess_debug_asserts_on_non_validity`
- `memory::intrusive_pointer::tests::shared_weak_union_basic_lifecycle_roles`
- `memory::intrusive_pointer_casts::mixed_union_clear_is_stable_under_multithreaded_contention`
- `memory::intrusive_pointer_casts::shared_weak_union_flip_is_stable_under_multithreaded_contention`

They check debug assertions or debug-only behaviour, so they fail in a
release build.

Every ported fix has a test that fails before the change; each group checked
this by reverting its source change.

## Open items

- quaxar never registers a new order book in OrderBookDB when an OfferCreate
  or AMMCreate is applied; books appear only when the index is rebuilt.
  Path finding and book subscriptions can miss a new book. Needs its own
  change.
- The persistent-delete port is structurally different from rippled's
  OfferCreate sandboxes. It needs differential testing before
  `fixCleanup3_6_0` activates.
- Validation suppression order: develop parses before registering the
  suppression key; quaxar follows 3.5.0 and registers first. Both drop and
  charge the message.
