# rippled Dec 2026 sync 2: AMM and ledger-entry refactors

- Date: 2026-12-21
- Branch: `syncdec2/amm-entries`, from `d9090bf2`
- Upstream: `XRPLF/rippled` `develop` (read-only checkout)

## Result

All 15 commits in this group are **Not ported (no behaviour change)**. No
quaxar source changed, so no tests were added or run.

Each commit moves C++ free functions onto typed ledger-entry wrapper classes
(`AMMEntry`, `AccountRootEntry`, `OracleEntry` and so on). quaxar is written
in Rust and has no wrapper classes, so a pure move has nothing to port. The
only reason to port one of these commits would be a change in consensus
behaviour hidden inside the move.

For every moved function, the review compared the old body (`<hash>^`) with
the new body line by line. It checked conditions, rounding, TER codes and
which one wins, amendment gates, field defaults, owner-count and reserve
math, and the order of `peek`/`read`/`update`/`insert`/`erase` calls. The
evidence for each commit is in its own table below.

## Mechanics that change in every commit, and why none is observable

These apply to all 15 commits, so they are explained once here.

1. **Read-only entries now `peek()` instead of `read()` on an ApplyView.**
   - `detail::resolveEntry` in `SLEBase.h` makes every `*EntryR` built over
     an `ApplyView` call `peek()`.
   - On an entry the transaction has not touched yet, that adds an
     `Action::Cache` item to `ApplyStateTable`.
   - Cache items are skipped by `apply()`, by `visit()` (invariants), by
     `size()` (the tecOVERSIZE metadata cap) and by metadata generation.
   - So no new ModifiedNode appears and the oversize count does not change.
   - A peek of a key that does not exist caches nothing.
2. **Aliasing.** The old `read()` of a key that was not yet in the table
   returned the base SLE, and that copy could go stale. The new entry shares
   the live copy.
   - Only one site holds a read-only entry across a mutation of the same key:
     `NFTokenAcceptOffer::transferNFToken`, which keeps `sleBuyer` across
     `nft::insertToken`.
   - In every path the buyer's AccountRoot is already modified in the table
     before that point, so old and new code see the same live SLE:
     - With a buy offer, `deleteTokenOffer(bo)` runs first and decreases the
       buy-offer owner's owner count.
     - With only a sell offer, the buyer is the tx Account, which
       `Transactor::apply` has already peeked and updated.
3. **Calls take their view from the entry instead of an argument.**
   - For example, `AMMEntry::holds` and `lpHolds` read through the entry's
     view instead of a separate argument.
   - In every caller the two are the same view, or they hold the same state
     (details per commit).
4. **Some log calls became `UNREACHABLE`.** In release builds `UNREACHABLE`
   does nothing, so these paths still return the same TER. Release builds
   are what decide consensus.

## AMM commits

| rippled | Title | Status | Evidence |
|---|---|---|---|
| `c2f80cbdf8` (#8363) | Use AMMEntry everywhere | Not ported (no behaviour change) | The `view.read/peek(keylet::amm(...))` calls became `AMMEntryR`/`AMMEntryW` over the same keylet. `(*sle)[f]` became `->at(f)`, and `view.update/insert/erase` became `updateInView/insertIntoView/eraseFromView` at the same points. In AMMCreate, the new code peeks the missing AMM key, then calls `newSle()`, then inserts after `dirLink` in the same order. `verifyAndAdjustLPTokenBalance` now reads through `ammSle.readView()`, which is the same `sb` the callers passed before. The TrustSet keylet `{ltAMM, id}` is identical to `keylet::amm(id)`. |
| `e07958eea2` (#8425) | Move ammHolds onto AMMEntry | Not ported (no behaviour change) | The body moved verbatim. Only two things differ: (a) the pool view is now the entry's view, and in all callers (AMMDeposit and AMMWithdraw preclaim on `ctx.view`, AMMDeposit/AMMWithdraw/AMMClawback `applyGuts`, and `AMMWithdraw::withdraw` on `sb`) that is the view that was passed before; (b) the debug log on a corrupted asset pair became `UNREACHABLE`, and the code still returns `tecAMM_INVALID_TOKENS`. |
| `926affb465` (#8428) | Move ammLPHolds onto AMMEntry | Not ported (no behaviour change) | The trust-line lookup, the freeze check, the negation when `lpAccount > ammAccount` and `balanceHookIOU` are all verbatim. In `AMMWithdraw::applyGuts` the old code read through `ctx_.view()` and the new code reads through `sb`. Up to that call `sb` has only a Cache peek of the AMM and a read of the AMM account, and `Sandbox` does not override `balanceHookIOU`. So both return the same balance. |
| `8f87d094cb` (#8431) | Move getTradingFee onto AMMEntry | Not ported (no behaviour change) | The expiration comparison (`<`), the slot-holder and auth-account checks, and the fall-back to `sfTradingFee` are verbatim. `parentCloseTime` now comes from the entry's view (`sb`) instead of `ctx_.view()`, but both views share the same ledger header. |
| `931ba6ffc6` (#8434) | Move initializeFeeAuctionVote onto AMMEntry | Not ported (no behaviour change) | The vote slot, the auction slot, expiration, price, the TradingFee and DiscountedFee set/absent rules and the `fixCleanup3_2_0` AuthAccounts clear are all verbatim. Rules and header now come from the entry's view instead of `ctx.view()`, and they are the same values. |
| `f2e97dd125` (#8435) | Move verifyAndAdjustLPTokenBalance onto AMMEntry | Not ported (no behaviour change) | Verbatim: `isOnlyLiquidityProvider`, the `withinRelativeDistance(…, 1e-3)` check, the set and update, and `tecAMM_INVALID_TOKENS`. The view is the same `sb`. |
| `5dd3ce95d4` (#8855) | Rename AMMEntry variables to ammEntry | Not ported (no behaviour change) | Checked mechanically. After mapping `ammSle`/`sleAmm`/`ammEntry` to one name and normalising whitespace, the sorted removed lines and the sorted added lines are identical. |
| `af633513f7` (#8859) | Move deleteAMMAccount onto AMMEntry | Not ported (no behaviour change) | The trust-line and MPToken cleanup lambdas, the limits (`kMaxDeletableAmmTrustLines`, 3), the dir removal, `emptyDirDelete` and the erase order (AMM, then AMM root) are verbatim. The old code re-peeked `keylet::amm(asset, asset2)`. That keylet is order-independent, so the re-peek returned the same SLE as the entry the callers already hold. In AMMDelete, the missing-AMM `tecINTERNAL` moved to the caller, with the same code. `tecINCOMPLETE` handling in `deleteAMMAccountIfEmpty` is unchanged. |

## Other ledger-entry commits

| rippled | Title | Status | Evidence |
|---|---|---|---|
| `5aa58bbc6d` (#8347) | Use OracleEntry everywhere | Not ported (no behaviour change) | `deleteOracle` moved verbatim to `OracleEntry::removeFromLedger`, keeping `dirRemove(…, true)`/tefBAD_LEDGER, then the owner check, the reserve count, the owner-count decrease and the erase. The owner now comes from `sfOwner` on the SLE; that is the account whose directory AccountDelete walks, so it is the same value. OracleSet keeps the same field order and the same `fixIncludeKeyletFields` gate, and still does dirInsert, then the owner count, then insert. |
| `401f0fa696` (#8350) | Use PayChannelEntry everywhere | Not ported (no behaviour change) | `closeChannel` and `isChannelExpired` moved verbatim. That includes the `fixCleanup3_2_0` choice between `after()` and `>=`, with CancelAfter checked before Expiration. Claim, Create and Fund keep the same TER order and the same update points. Create adds a construction-time peek of a key that does not exist, which caches nothing. |
| `a8a2a9aaa2` (#8352) | Use DelegateEntry everywhere | Not ported (no behaviour change) | `txToPermissionType(t)` is `t + 1`, the same as the old `getTxnType() + 1`. The granular-permission comparison on `optional` is equivalent. `deleteDelegate` moved verbatim (both dirRemoves use keepRoot=false, in the same order). The DelegateSet create order is unchanged. |
| `d80cab5451` (#8351) | Use SponsorshipEntry everywhere | Not ported (no behaviour change) | `deleteSponsorship`, `hasSponsorshipBudget` and `totalRemainingOwnerCount` moved verbatim. `getFieldU32(sfRemainingOwnerCount)` became `at(~sfRemainingOwnerCount).valueOr(0)`; both give 0 when the field is absent, so the tefINTERNAL check is unchanged. `unsafeCast` replaces `static_cast` in a range that the guard already limits. |
| `ea5527e67d` (#7916) | Use AccountRootEntry everywhere | Not ported (no behaviour change) | 97 files. Details below the table. |
| `059cdd21fc` (#8346) | Use DIDEntry everywhere | Not ported (no behaviour change) | `DIDSet` `addSLE` and `DIDDelete::deleteSLE` moved verbatim. The reserve check (`balance < reserve(+1)` → tecINSUFFICIENT_RESERVE), the order of insert, dirInsert (tecDIR_FULL), owner node and owner count, and the order of dirRemove (tefBAD_LEDGER), owner count and erase are unchanged. The owner now comes from `sfAccount`, which equals the account for `keylet::did(account)`. |
| `164abe6a22` (#9012) | Clean up the stale text and the duplicates after the AccountRootEntry moves | Not ported (no behaviour change) | It removes an `accountReserve(view, id, …)` overload that only tests used, and a duplicate non-const `rawSleOrNull` whose callers now bind to the const overload and get the same pointer. One `XRPL_ASSERT` is narrowed (debug only). TrustSet's `sponsorPtr(sponsorSle)` gives the same pointer or null as the old ternary. The rest is comments and AGENTS.md. |

### `ea5527e67d` in detail

- **Helpers that moved onto `AccountRootEntry`.** `reserve`, `ownerCount`,
  both `checkReserve` overloads, `xrpLiquid`, `adjustOwnerCountSigned`,
  `increaseOwnerCount`/`decreaseOwnerCount` and `createPseudoAccount` match
  the old `AccountRootHelpers.cpp` bodies.
  - The int64 clamping and `confineOwnerCount` are unchanged.
  - The sponsored-count update order is unchanged: sponsored count, then the
    sponsor's sponsoring count, then RemainingOwnerCount, then OwnerCount,
    with one update after each step.
  - The pseudo-account sequence rule is unchanged.
  - The `featureSponsor` gates are unchanged.
- **Removed type checks.** The `getType() != ltACCOUNT_ROOT` checks became
  unnecessary because the entries are typed.
  - The one place where a non-AccountRoot could reach `checkReserve` was the
    EscrowCancel path before `fixCleanup3_2_0`, which passes the escrow SLE.
  - That path is now handled explicitly by
    `detail::escrowDestNotAccountResult`. It returns the tx reserve sponsor's
    error when the escrow owner submitted the tx, and tefINTERNAL otherwise.
  - That is the same result the old `getEffectiveTxReserveSponsor` +
    `checkReserve(tefINTERNAL)` sequence gave.
- **Transactors.** Every transactor call site maps one-to-one onto these
  wrappers, with the same sponsor argument, deltas, TER codes and update
  order. CheckCash, TrustSet, SponsorshipTransfer, EscrowCreate,
  PaymentChannelCreate/Fund, NFToken*, OracleSet, DepositPreauth, Payment,
  AccountDelete, TicketCreate, SignerListSet, Vault* and LoanBroker* were
  each checked.
- **TxQ, LocalTxs and NetworkOPs** run over an OpenView or a Ledger, which is
  not an ApplyView, so they still call `read()`.

## Open questions

- No ported code, so nothing to verify. This review did not check whether
  quaxar's existing behaviour matches the old rippled code these commits
  replaced. That parity was established by earlier syncs.
