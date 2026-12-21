# rippled December 2026 sync 2: RPC and test-coverage group

- Date: 2026-12-21
- Branch: `syncdec2/rpc-tests`, from `d9090bf2`
- Upstream: `XRPLF/xrpld` (rippled) `develop`, range `7057cff334..origin/develop ^3.5.0`

This group holds one RPC migration commit, one revert pair, six test-only
commits and 47 ci/build/docs/chore commits. Two commits changed behaviour
that quaxar had to match: `ab1344e806` (error order and ledger fields of
`book_offers` and `get_aggregate_price`) and `d1038eaec1` (the fee autofill
fallback, which is in a commit labelled `test:`). The other test-only commits
lock in behaviour that quaxar already had. I ported their tests.

## Commits

| rippled | Title | Status | Why | quaxar test |
|---|---|---|---|---|
| `ab1344e806` (#8626) | Migrate handlers to rpc-spec (F) | Ported | rippled now validates the whole request before the handler runs, and reports per-element errors after the ledger is resolved. quaxar differed in `book_offers` and `get_aggregate_price`; `amm_info` already matched. See the next section. | `rpc handlers::book_offers::tests::*` (5 tests), `rpc handlers::get_aggregate_price::tests::element_errors_carry_the_ledger_fields`, `request_errors_do_not_carry_the_ledger_fields`, `numeric_strings_and_success_ledger_fields`, `rpc amm::amm_info::tests::errors_carry_ledger_fields::amm_info_errors_carry_the_ledger_fields`, updated `rpc::all handlers::book_offers::error_handling::book_offers_rejects_busy_missing_invalid_and_malformed` |
| `0ffdb04b60` (#8488) | Carry the origin of a secret in a json::Value | Not ported (net zero) | Reverted by `ef115dd6c8`. The revert's patch-id equals the inverse of `0ffdb04b60` (`772685ba…`), so the pair has no effect. | — |
| `ef115dd6c8` (#8841) | Revert "Carry the origin of a secret in a json::Value" | Not ported (net zero) | See above. | — |
| `26cc47523d` (#8833) | Simplify generate matrix | Not ported (N/A) | CI matrix scripts, workflows and packaging scripts only. | — |
| `2ca21f7810` (#8760) | Disable cspell compound-word matching | Not ported (N/A) | cspell config and comment spelling only (one method rename in `beast_PropertyStream.cpp`, comment typos). | — |
| `5c8dbaba37` (#8744) | Cover dry-run transactions not being queued | Already matches, test ported | Under fee escalation, `simulate` of a transaction with a fee above base but below the escalated fee returns `telCAN_NOT_QUEUE`, and the TxQ does not change. quaxar runs simulate on a cloned TxQ (`AppTxQOwner::simulate_with`) with `ApplyFlags::DRY_RUN`, and `queue_apply_preflight.rs` returns `telCAN_NOT_QUEUE` for a dry run that would be held. | `app state::application_root::tests::simulate_under_fee_escalation_reports_tel_can_not_queue_and_does_not_queue` |
| `378444939c` (#8745) | Cover CheckCash to the issuance account | Already matches, test ported | The issuer cashes a holder's IOU check with DeliverMin 0.5. With `fixCleanup3_4_0` the holder ends at 0 USD. Without it, the high-side limit waiver lets the payment overdraw the holder to -999. quaxar's CheckCash in `transactor_dispatcher.rs` has the same amendment gate and always waives `sfHighLimit` before the fix. | `app::all state::transactor_dispatcher::check_cash_to_issuer_with_deliver_min_waives_no_limit_after_fix_cleanup_3_4_0` |
| `7fa3dc13b1` (#8746) | Add OrderBookDB simulate coverage for hybrid offers and AMMCreate | Already matches (dry run), not ported | Simulating OfferCreate, a hybrid OfferCreate or AMMCreate must not register books in OrderBookDB. quaxar has no apply-time book registration at all, so a simulation cannot register one. The rippled tests also check that a real apply registers the books; quaxar does not (see open questions). A port would only test the absence of a feature. | — |
| `a81e5578a2` (#8751) | Cover the weighted median close-time offset | Already matches, test ported | `median_close_offset_seconds` (`rcl_consensus.rs`) uses the same lower weighted median, self weight 1 and signed offset as rippled `medianCloseOffset`. The `updateOurPositions` close-time tie-break (walk highest time first, earliest wins a tie) is the same in `consensus.rs`. The rippled change itself is comments only. | `app consensus::rcl_consensus::tests::median_close_offset_matches_rippled_honest_majority_vectors` (all 21 rippled vectors) |
| `2bee58d24e` (#8752) | Add tests for calculateBaseFee | Already matches, test ported | A LoanPay with Amount -1e70 against a loan with 50 payments left costs one base fee and does not overflow. quaxar has no `isPaymentAmountInvalid` guard, but its floor/ceil helpers turn a negative estimate into one fee increment, with or without `fixCleanup3_4_0`. The test also checks that a 10-payment amount costs two increments, so the loan path is reached. | `app::all state::transactor_dispatcher::loan_pay_base_fee_of_huge_negative_amount_is_one_base_fee` |
| `d1038eaec1` (#8725) | Autofill JTX transactions properly | Ported | Besides the jtx changes, `getTxFee` now falls back to the open ledger's base fee instead of the configured reference fee when the fee cannot be calculated, and the `fee_mult_max`/`fee_div_max` limit uses the same value. quaxar's `tx_fee_default` used `reference_fee_drops()`. | `rpc::all signing::sign::fee_fallback_is_the_ledger_base_fee_not_the_reference_fee` (fails before: "Fee of 1000 exceeds the requested tx limit of 500") |

## RPC differences in `ab1344e806`

The rpc-spec library (`xrpl-rpc-spec` 0.1.30) is not in the checkout, so the
behaviour below comes from the handler code, the new tests and
API-CHANGELOG.md.

### book_offers

| Difference | quaxar before | Now |
|---|---|---|
| Parameter errors come before `tooBusy` | `tooBusy` was checked first | Fixed |
| Parameter errors come before `lgrNotFound` and the other ledger lookup errors | The ledger was looked up before the parameters were parsed | Fixed. A malformed `ledger_hash`/`ledger_index` is still reported first (`validate_ledger_selector`) |
| `limit` errors come before `badMarket` | `badMarket` came first | Fixed |
| `taker_pays` is checked in full before `taker_gets` | Already so | — |

### get_aggregate_price

| Difference | quaxar before | Now |
|---|---|---|
| `ledger_hash`/`ledger_index` select the ledger (default current) | Ignored; read the validated or closed ledger | Fixed |
| Element errors, `objectNotFound` and the success response carry `ledger_current_index` (or `ledger_hash`/`ledger_index`) and `validated` | No ledger fields | Fixed |
| An element `account` that is an array, object or number is `invalidParams` (an array or object was `internal` in rippled before) | `oracleMalformed` | Fixed |
| An unparseable or zero (`rrrrrrrrrrrrrrrrrrrrrhoLvTp`) `account` is `invalidParams` | Skipped, so the request ended with `objectNotFound` | Fixed |
| An `oracle_document_id` that is negative or above `u32::MAX` is `invalidParams` | Negative was `oracleMalformed`; large values were truncated | Fixed |
| `noCurrency` (`000…001`) and `badCurrency` (`XRP` as ISO hex) assets are `invalidParams`, before the ledger | `objectNotFound` | Fixed |
| A non-numeric `time_threshold` string is `invalidParams`; non-negative signed integers are accepted for `trim`/`time_threshold` | String became 0; signed integers were rejected | Fixed |
| An invalid `base_asset` comes before a missing `quote_asset` | Already so | — |
| A hex currency form never matches (`objectNotFound`); `+N` numeric strings are accepted; the first bad element in order decides | Already so | — |

### amm_info

Every case in rippled's new `testErrorsCarryLedgerFields` already matched,
including the ledger fields on errors and their absence on `lgrNotFound`. The
`fixAMMv1_3` mention in the test file is the existing
`testVoteAndBid(all - fixAMMv1_3)` call; this commit does not change it.

### account_lines

`AccountError::Malformed` became `DeferredError::Malformed`. This is an
internal rename with no observable change.

## ci, build, docs and chore commits

I checked every commit that touches `src/` or `include/` outside the tests.
`09606be2be` was read hunk by hunk: each merged nested `if` had no `else`
branch, so results and evaluation order are unchanged.

| rippled | Kind | Status | Note |
|---|---|---|---|
| `02092423c4`, `2e981a9c59`, `753c65931b`, `60a03c57eb`, `58704fa175`, `942cf251bd`, `40c4cec9fb`, `ccfaa92b85`, `6b0bb27c46`, `94076a2c51`, `53ec2bd9d3`, `efb4e30d98`, `080adefc36`, `0bfb05d95d`, `d28e72b04c` | ci | N/A | Workflows, nix images, scripts |
| `a87d09ed26`, `3f571b94db` | ci | N/A | Benchmark header; sanitizer packaging. `3f571b94db` drops the commit hash from the version string of non-debug sanitizer builds only |
| `15e64a5aa6`, `58298fe68d`, `bc1be40e78`, `4e8148aa87`, `4ab68e02ef`, `38b99b7803`, `353b7c8aea`, `235164e146`, `af5ebb1af9`, `b099b259fb` | build | N/A | CMake, Conan, sanitizers, nix |
| `2e249ef875`, `e8b0561395`, `fb9016faa7`, `aeccff881a` | build | N/A | CMake layout; source changes are `const` and comment paths only |
| `d10aba209d` | build | N/A | Dependency API updates. `Message.cpp` now drops a message whose protobuf serialization fails, a path that cannot be reached |
| `a10ea84004` | build | N/A | Optional jemalloc; `mallocTrim` is a no-op under it |
| `a8df709152`, `664832df32`, `1cd214b942`, `17e4bd5efe`, `b410e053b1`, `17ef124380`, `ffac6a8109` | docs | N/A | Docs, comments and URLs. `b410e053b1` only edits `docs/cpp/guidelines.md` |
| `50939a143d` | chore | N/A | Nodestore benchmarks only |
| `a421ce87f5` | chore | N/A | Typedef renames to the same types |
| `09606be2be` | chore | N/A | clang-tidy restructuring, equivalent |
| `c9b8524942`, `2bf03b0b59` | chore | N/A | Comment text only; no string literals |
| `6808225cf6`, `3b9ec1a5ee` | chore | N/A | git-blame-ignore-revs; CI actions |

## Test results

- `cargo test -p rpc`: 161 lib, 595 `all`, all pass.
- `cargo test -p rpc-integration-tests`: 669 pass.
- `cargo test -p server`: pass.
- `cargo test -p app --lib`: 919 pass.
- `cargo test -p app --test all`: 7530 pass, 0 fail, 4 ignored.
- The new `book_offers` tests and the fee fallback test fail without their
  fixes. The `get_aggregate_price` handler signature changed, so its old code
  cannot run the new tests; the old code returned `oracleMalformed` or
  `objectNotFound` for the cases now answered with `invalidParams`.

## Open questions

1. **OrderBookDB has no apply-time registration.** rippled calls
   `ApplyContext::addOrderBook` when an OfferCreate, hybrid OfferCreate or
   AMMCreate is applied. In quaxar, `OrderBookDB::add_order_book` has no
   caller outside tests; books only appear when `setup` rebuilds the index on
   publish, and `setup` skips a rebuild within 25,600 ledgers of the last one.
   So path finding and book subscriptions can miss a new book for a long
   time. This is outside this group's scope and needs its own change.
2. **rpc-spec internals.** Without the rpc-spec source, three orderings are
   inferred: `trim`/`time_threshold` are checked after `base_asset` and
   `quote_asset`; a non-array or oversized `oracles` is `oracleMalformed`
   before the ledger (only the empty array is pinned by the test); a null
   `oracle_document_id` is `invalidParams` (the rippled 3.5.0 rule).
3. **get_aggregate_price, older gaps.** quaxar computes the statistics in
   `f64` instead of rippled's `STAmount`/`Number`, and the live source does
   not walk the oracle's previous metadata (rippled reads up to three earlier
   versions). Its hand-built errors (`missing_field_error`,
   `oracle_malformed_error`, `object_not_found_error`) do not set
   `error_code` in the handler; I did not check whether the transport adds
   it. None of these come from this commit.
4. **amm_info and MPT assets.** quaxar parses `asset`/`asset2` with
   `issue_from_json`, which rejects any MPT asset with `issueMalformed`.
   rippled accepts MPT assets. This predates this commit.
5. **Simulate and queued accounts.** quaxar returns `telCAN_NOT_QUEUE` right
   after direct apply fails. rippled reaches it inside `canBeHeld`, after the
   multi-transaction checks, so an account that already has queued
   transactions could get a more specific code from rippled.
