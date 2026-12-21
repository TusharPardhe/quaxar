# rippled December 2026 sync 2: ledger group

- Date: 2026-12-21
- Branch: `syncdec2/ledger`, from `d9090bf2`
- Upstream: `XRPLF/rippled` `develop` (now `xrpld`), commits listed below

This group covers ledger and transaction semantics. Most of the changes are
gated on `fixCleanup3_6_0`, which quaxar already registered (supported,
DefaultNo). This sync adds the `protocol::fix_cleanup_3_6_0()` accessor and
the first code gated on it. Nothing changes on a network where the amendment
is not enabled, except the two ungated items called out below (Batch signer
order and `account_objects`).

## Result

| Status | Commits |
|---|---|
| Ported | 6 |
| Not ported (no behaviour change) | 2 |
| Total | 8 |

## Commits

### bb69e2d6d0: Reject OutstandingAmount increase when COA changes (#8953)

| Field | Value |
|---|---|
| Status | Ported |
| quaxar commit | `cd8ebd75` |
| Gate | `fixCleanup3_6_0` |
| Change | The `ValidConfidentialMPToken` invariant now fails when a transaction changes `ConfidentialOutstandingAmount` and also increases `OutstandingAmount`. A paired increase of both passes the existing conservation check, so it needed its own check. |
| Files | `xrpld/app/src/state/invariants/mpt.rs`, `xrpl/protocol/src/base/feature.rs` (accessor) |
| Test | `state::invariants::invariant_rejects_outstanding_increase_when_coa_changes_under_cleanup_3_6_0` (mirrors the new `InvariantsMPT_test` case for Convert and Clawback, with and without the amendment). Fails before the change. |

### 1684db7a00: Close the zero-balance exemption for unauthorized trust lines (#8650)

| Field | Value |
|---|---|
| Status | Ported |
| quaxar commit | `efec0b9b` |
| Gate | `fixCleanup3_6_0` |
| Change | A payment `DirectStep` that issues `src`'s IOU to a `dst` that is not authorized for it (strong `requireAuth`, `dst` not a pseudo-account) now has zero max flow. Before, only an empty unauthorized line was refused, so a line holding a redeemable balance could cross zero, or a line already holding the IOU could grow. Offer-crossing direct steps are unchanged, as in rippled (only `DirectIPaymentStep::maxFlow` changed). |
| Files | `xrpld/ledger/src/domain/flow_engine/steps.rs`, `xrpld/ledger/src/domain/mptoken_helpers.rs` (`require_auth_iou` made crate-visible) |
| Tests | `state::sync_dec2_ledger::payment_crossing_zero_cannot_create_unauthorized_balance_with_fix_cleanup_3_6_0`, `state::sync_dec2_ledger::unauthorized_balance_in_path_cannot_grow_with_fix_cleanup_3_6_0` (mirror `SetAuth_test` `testZeroCrossing` and `testUnauthorizedBalanceCannotGrow`). Both fail before the change. |

### d91e7475bc: Remove redundant BatchSigner checks from Batch preflight (#8743)

| Field | Value |
|---|---|
| Status | Ported |
| quaxar commit | `ee3f882c` |
| Gate | None. Only `tem` results change, and `tem` transactions never enter a ledger. |
| Change | `Batch::preflightSigValidated` now rejects only a zero-account `BatchSigner` up front. The exact match against the sorted required signers rejects unsorted, duplicate and outer-account signers. |
| Why it matters for quaxar | quaxar started its ordering check with no previous signer, so it accepted a zero `BatchSigner` that matched a zero inner `Delegate`. rippled has always rejected that (3.5.x via `lastBatchSigner = 0`, develop via the new zero check). Also, on develop the per-signer key check from `ae2c8c62c4` now runs before the membership check, so a misplaced signer with a bad key reports `temBAD_SIGNATURE` instead of `temBAD_SIGNER`. quaxar matched the 3.5.x order and now matches develop. |
| Files | `xrpld/tx/src/preflight/batch_preflight.rs` |
| Tests | `preflight::batch_sttx_policy::tx_sttx_batch_preflight_rejects_zero_batch_signer_matching_zero_delegate` (mirrors the new `Batch_test` case; fails before the change). `preflight::sync_350_keys::batch_signer_keys_are_checked_before_membership` (renamed; the outer-account-with-weak-key case now expects `temBAD_SIGNATURE`). |

### 925013d952: Move deletion blocker info to ledger_entries.macro (#8869)

| Field | Value |
|---|---|
| Status | Ported |
| quaxar commit | `703742d9` |
| Gate | `fixCleanup3_6_0` for AccountDelete; none for `account_objects` (RPC output only) |
| Change | Each ledger format now carries rippled's `DeletionBlocker` (`Yes`, `No`, `Unowned`), added to the generated ledger format table. `account_objects` with `deletion_blockers_only` lists every `Yes` type in table order, which adds `amm`, `loan_broker` and `loan` (rippled's API-CHANGELOG entry) and also `sponsorship`, which quaxar's hand-written list was missing. AccountDelete preclaim classifies owner-directory entries from the same table; under the amendment an `Unowned` entry is `tecINTERNAL` (unreachable in a valid ledger). The `No` set is the same as the old hard-coded `nonObligationDeleter` list. |
| Files | `xrpl/protocol/src/ledger/ledger_entry_formats.rs`, `xrpl/protocol/src/ledger/generated_ledger_format_specs.rs`, `xrpld/rpc/src/handlers/account_objects.rs`, `xrpld/app/src/state/read_view_preclaim.rs`, `xrpld/tx/src/account/account_delete.rs` |
| Tests | `handlers::account_objects::validation::account_objects_deletion_blockers_include_amm_loan_and_loan_broker` (mirrors the new `AccountObjects_test` checks) and `state::read_view_preclaim::tests::account_delete_unowned_directory_entry_is_internal_with_fix_cleanup_3_6_0`. Both fail before the change. |
| Not ported | `transaction_proposal`: quaxar has no `TransactionProposal` ledger entry type yet. |

### e07602f0a4: Record persistent deletes explicitly across tec resets (#8739)

| Field | Value |
|---|---|
| Status | Ported |
| quaxar commit | `bf467d95` |
| Gate | `fixCleanup3_6_0` |
| Change | Views record the keys of "persistent" deletes, which are erases that are valid whatever the transaction's outcome. `ApplyView` gained `mark_persistent`, `persistent_keys` and `erase_persistent`. A `FlowSandbox` carries the keys to its parent on apply and drops them on discard. Other views ignore them, as rippled's `applyPersistent` does for a non-`ApplyViewBase` target. The marked sites match rippled: flow's per-pass stale offer removals (or only the key, when an applied strand already erased the offer), OfferCreate's removable offers, `removeExpired` credentials (both quaxar variants), CredentialAccept's expired credential, NFTokenAcceptOffer's expired offers, and AMM trust lines. Under the amendment, a tec reset replays exactly the recorded keys of the types the result keeps (`typesForResult`), in key order, with at most `MAX_PERSISTENT_DELETES` (512) over all types. It no longer scans every erased entry of the type with the TakerPays filter and the per-type limits. |
| Files | `xrpl/protocol/src/base/protocol.rs`, `xrpld/ledger/src/views/{apply_view,flow_sandbox}.rs`, `xrpld/ledger/src/domain/{credential_helpers.rs,flow_engine/mod.rs,flow_engine/strand_flow.rs}`, `xrpld/app/src/state/{application_root,payment,transactor_apply_bridge,transactor_dispatcher}.rs` |
| Tests | `state::sync_dec2_ledger::persistent_delete_limit_with_fix_cleanup_3_6_0` (mirrors Offer_test "Persistent delete: limit"; 600 unfunded offers, 88 remain with the amendment; fails before the change). `state::sync_dec2_ledger::killed_offer_keeps_unfunded_offer_removal` ("fill or kill"). `ledger views::flow_sandbox::tests::persistent_keys_follow_apply_and_discard` (PaymentSandbox_test). |
| Partially portable | rippled's Flow_test "Persistent keys" checks the key set of a raw `flow()` call. quaxar's flow API is shaped differently, so that check is covered by the sandbox unit test and the end-to-end tests instead. The retry-pass-then-final-pass part of the fill-or-kill test is not mirrored. |

### 34ff15a759: Keep only transaction-independent offer removals after a tec (#8772)

| Field | Value |
|---|---|
| Status | Ported |
| quaxar commit | `627f5a5c` |
| Gate | `fixCleanup3_6_0` |
| Change | An offer the taker crossed with its own new offer is not a persistent delete. quaxar adds `SelfCrossCancellation::record_self_crossed` for rippled's `rmSelfCrossedOffer`, at the single self-cross site in the book step. A flow removal that may be caused by prior passes is not persistent either. Every tec that reaches `processPersistentChanges` now replays the recorded deletes of any type: the four cleanup codes, or any tec without `TapRetry`. The exception is AMM trust lines, which only `tecINCOMPLETE` keeps. In practice, a killed fill-or-kill offer no longer removes its owner's crossed offer, and `tecINSUF_RESERVE_OFFER` or `tecPATH_PARTIAL` now keeps the unfunded-offer and expired-credential removals the transaction recorded. In `payment.rs` the domain-credential cleanup sandbox is applied on any failure under the amendment, so that its persistent keys reach the reset. |
| Files | `xrpld/ledger/src/domain/flow_engine/{mod,strand_flow}.rs`, `xrpld/ledger/src/domain/ripple_calc/book_step.rs`, `xrpld/app/src/state/application_root.rs` |
| Tests | `state::sync_dec2_ledger::self_crossed_offer_survives_killed_offer_with_fix_cleanup_3_6_0`, `state::sync_dec2_ledger::insufficient_reserve_offer_keeps_only_recorded_unfunded_removals` (Offer_test "insufficient reserve", updated by this commit), `state::sync_dec2_ledger::expired_credential_deletion_is_kept_after_path_failure_with_fix_cleanup_3_6_0` (PermissionedDEX_test "Expired credential after a path failure"). All three fail before the change. Also `killed_offer_keeps_unfunded_removal_but_not_offer_sequence_cancel` ("fill or kill with OfferSequence") and `self_crossed_offer_survives_insufficient_reserve` ("self cross"), which pass both before and after. |
| Not mirrored | The two OfferMPT_test cases (MPT issuer self-issue capacity). |

### 312ab099b1: Apply house rules (#8809)

| Field | Value |
|---|---|
| Status | Not ported (no behaviour change) |
| Why | All 108 files were checked. The changes are `XRPL_ASSERT`/`UNREACHABLE` message renames, `.ipp` files moved to `detail/`, include reordering, `new`/`delete` replaced with `std::unique_ptr`/`make_unique_for_overwrite`, and `LCOV_EXCL` markers. No condition, result, TER code or output changed. The `featureSponsor` code (`SponsorHelpers.cpp`, `getFeePayer`) only had assertion messages renamed. |

### 0e53937642: Disable local load fee updates in the test environment (#9003)

| Field | Value |
|---|---|
| Status | Not ported (test only) |
| Why | It sets `localLoadFeeUpdatesEnabled = false` in the jtx `envconfig` and adds a `LoadManager_test`. It has no server code change. quaxar's test harnesses do not run rippled's load manager. |

## Open questions and risks

- **Persistent-delete port is structural.** quaxar's OfferCreate does not use
  rippled's `psb`/`psbCancel` pair. It applies the flow's removable offers to
  the handler view, and quaxar's tecKILLED cleanup scans that view. The
  recorded persistent set is the union of the flow's per-pass marks and the
  removable-offer marks. A flow-pass mark implies a removable-offer mark in
  rippled (both are `ofrsToRmOnFail` minus self-crossed), so the union should
  equal rippled's `sbCancel` or `sb` set. This argument is reasoned, not
  proven, and needs differential testing once `fixCleanup3_6_0` is close to
  activation.
- **AMM trust-line replay** reuses quaxar's existing `trust_delete` call (as
  the legacy path did) rather than a separate port of `deleteAMMTrustLine`'s
  AMM-side checks and owner-count decrement. That equivalence was already
  assumed before this sync.
- **Suspected pre-existing quaxar divergence (not fixed, pre-amendment).** In
  a domain Payment where the source's expired credential is deleted and the
  destination check then fails with a different tec, rippled (pre-fix,
  `tecEXPIRED` result from the source) keeps the deletion. quaxar's
  `payment.rs` drops it because not every cleanup result is tes/tecEXPIRED.
  Under `fixCleanup3_6_0` quaxar now applies the sandbox, so the two agree.
- **AccountDelete edge.** For an owner-directory entry of a type rippled's
  macro does not define, rippled's `kDeletionBlockerMap.at()` would throw
  (`tefEXCEPTION`), while quaxar returns `tecHAS_OBLIGATIONS`. This cannot
  happen in a valid ledger.
- **Upstream note.** The new `ApplyView::erasePersistent` doc in rippled says
  the cleanup is best-effort and must not be relied on. The 512 cap is shared
  across types, so a transaction that records more than 512 entries leaves
  the rest in place. quaxar matches this.
- CHANGELOG.md was not updated. It is left to the merge of the sync groups.

## Test results

All runs use `CARGO_TARGET_DIR=<worktree>/target`.

| Command | Result |
|---|---|
| `cargo test -p protocol` | 243 + 405 + 6 + 105 passed |
| `cargo test -p ledger` | 242 + 476 + 5 passed |
| `cargo test -p tx` | 1634 + 2384 + 3 passed |
| `cargo test -p rpc` | 152 + 595 passed |
| `cargo test -p app` (lib and all test targets) | lib 918 passed (3 ignored); `all` 7538 passed (4 ignored); `production_replay_fixture` 30 passed (2 ignored); other targets 51 passed |

The known `network::network_ops::networkops_preprocess_debug_asserts_on_non_validity`
failure did not show up in these runs.
