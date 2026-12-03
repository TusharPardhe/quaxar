# rippled develop sync, December 2026

- Date: 2026-12-03
- Branch: `sync/rippled-dec-2026`
- Upstream range: `XRPLF/rippled` `develop` `82217fbd0a..7057cff334` (15 commits,
  Nov 23 to Dec 1, after [part 2](2026-11-21-rippled-nov-2026-sync-2.md) of the
  November sync)

No amendment, transactor result or wire format changed upstream in this range.
The reserve default changes what a validator without `[voting]` votes for, and
what a new network's genesis ledger holds.

## Ported

| rippled | Title | Area | Notes |
|---|---|---|---|
| #8292 `3b083a787e` | Roll back the `accountReserve` and `ownerReserve` defaults | fee voting, genesis | `FeeSetup` defaults are 10 drops, 1 XRP and 0.2 XRP (were 10 drops, 10 XRP and 2 XRP). These are the current mainnet and testnet values. `ledger::CURRENT_DEFAULT_FEES`, the fallback for a ledger without FeeSettings, matches. See below for the genesis ledger. |
| #8724 `c1da044032` | Restore the Number mantissa scale in `CurrentTransactionRulesGuard` | protocol | The guard now also saves the mantissa scale and puts it back after restoring the rules. Before, restoring empty rules set the large scale, overriding an outer `NumberMantissaScaleGuard`. Same bug in quaxar, same fix. |
| #6956 `7057cff334` | Remove sahyadri.isrdc.in as a default hub | overlay | Removed from the bootstrap list used when `[ips]` and `[ips_fixed]` are empty. |

### Genesis ledger fees

rippled `startGenesisLedger` builds the genesis FeeSettings from
`config.FEES`, which is the `[voting]` values or the defaults. quaxar used a
fixed 10 drops/10 XRP/2 XRP for every genesis ledger. It now uses the same
`[voting]`-or-default values as rippled. This only matters for a new network
started with `--start`.

The validator's config sets `[voting]` to 10 drops, 1 XRP and 0.2 XRP, so its
vote does not change.

## Not ported

| rippled | Why |
|---|---|
| #8482 SLE entry API | Renames (`newSle`, `insertIntoView`, `eraseFromView`, `updateInView`) and assignable wrappers. No behaviour change. |
| #8798 sign/subscribe handlers | Shared constant for the `deprecated` message and `json::Value::get` for the `both`/`snapshot` flags. Same results. |
| #8799 LedgerToJson, Main, ResolverAsio | Moved `copyFrom`, simplified `--import` and a resolver predicate. Same behaviour. |
| #8756 typos | Comments, plus `Insufficent` → `Insufficient` in trace logs that quaxar does not have. |
| #8616, #8688, #8774 | Docs. |
| #8695, #8245, #8759, #8762, #8801 | CI and build. |

## Testing

- New tests, each failing before the change:
  - `rules::tests::current_transaction_rules_guard_restores_mantissa_scale`, from rippled's `CurrentTransactionRulesGuard.restores_mantissa_scale`.
  - `bootstrap::genesis_ledger_fees_come_from_voting_config_like_rippled`.
  - The `FeeSetup` default and `[voting]` tests assert 1 XRP and 0.2 XRP.
  - The bootstrap hub test lists the three remaining hubs.
- Full workspace suite: see the PR.
