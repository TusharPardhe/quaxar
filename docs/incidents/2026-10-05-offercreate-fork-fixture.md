# OfferCreate IOU-crossing fork: reproducible fixture (2026-10-05)

## How the fork was narrowed down

In-process evidence placed the residual testnet forks in transaction
application. One transactor writes a different value to a shared ledger entry.
Consensus, close time, result codes and the set of touched entries were all
ruled out:

- `consensus_txset_agreed` fired 721 times and `consensus_txset_divergence`
  fired 0 times, so the node always agreed with the quorum on the transaction
  set.
- Every transaction applied with `tesSUCCESS` on both quaxar and the network.
- The affected-node key sets matched the network exactly, so the same entries
  were touched.
- A static audit of OfferCreate, Taker, BookStep, STAmount and Quality against
  rippled found no code mismatch. The bug is in a branch that only some data
  reaches at runtime.

## The fork transaction

| Field | Value |
|---|---|
| Hash | `1567D8374368F2B69C956596154F2864AE593B1692EF4FA7A9B3715BEB7558E7` |
| Ledger | 21305409 (validated by the network; our node forked here) |
| Type | OfferCreate |
| Account | `rQJaWu9aw4kJ5iNfCCeXqpq6njtAzCQmjR` |
| Flags | 131072 (tfSell) |
| Sequence | 20874370 |
| Fee | 12 |
| TakerGets | `4000000` drops (XRP) |
| TakerPays | `2.04693805346036` WAR (issuer `rQGbw4Q5jqq2t25r4vjsyRksXvoM1o2Jf6`) |

The raw transaction blob (418 bytes) and binary metadata (2328 bytes) are
available with:

```
quaxar rpc tx '{"transaction":"1567D837...","binary":true}'
```

## Expected crossing (network result)

The transaction consumes an offer owned by `rapS8EKmjPp1VxRM7m8hMeJoc3menCoXKk`
in BookDirectory
`12F6C714E05BDA0954F716C33F0ECD5A010C66E8BF64AEA25B06EDB94E615C00`:

- Offer TakerGets (WAR): `3.076560200591725` to `1.029622147131365`.
- Offer TakerPays (XRP drops): `6000000` to `2008000`.

So the offer gave `2.04693805346036` WAR and received `3992000` drops.

A replay must reproduce these RippleState and AccountRoot changes:

| Entry | Before | After | Change |
|---|---|---|---|
| Taker trustline `20AC36315AEB469E1E1615DCA579C2602B9167498FCC5018BC820F32A4023222` | `-414.6200709596663` | `-416.6670090131267` | -2.0469380534604 WAR |
| Owner trustline `C0CB086F7855583EC97EA94A842F008819817FBEECB07E4BD7223106DC0FCC3F` | `184.2149045765512` | `182.1679665230908` | -2.0469380534604 WAR |
| Taker AccountRoot XRP (owner side, as recorded) | `3290280301` | `3294272301` | taker pays `3992000` drops net |

## Where the bug is

The IOU CLOB crossing arithmetic is
`xrpld/ledger/src/domain/ripple_calc/book_step.rs::compute_offer_consumption`
(around line 2486 when this was written). The 16-significant-digit WAR amounts
go through `mul_ratio_amount`, `ceil_out_strict`, `ceil_in_strict` / `ceil_in`,
`offer_owner_gives` and `Quality` rounding. A 1-ULP difference in one of these,
for this quality and remainder, is the fork. `fixReducedOffersV2` is enabled, so
the strict `ceil_in_strict(...,false)` branch runs.

## How to fix it without the live network

1. Add a unit test next to `book_step_success_path_tests.rs` that builds the
   exact offer (TakerGets=3.076560200591725 WAR, TakerPays=6000000 drops) and
   calls `compute_offer_consumption` with the taker's remaining amount. The
   taker pays XRP for WAR, so map in and out per `BookStepPass` (whether
   remaining_in is 4000000 drops still needs checking). Assert that the offer
   gives 2.04693805346036 WAR, the remainder is TakerGets=1.029622147131365 and
   TakerPays=2008000, and step_in is 3992000 drops. Build IOU values with
   `IOUAmount::from_parts(mantissa, exponent)` (for example 2.04693805346036 is
   `from_parts(2046938053460360, -15)`), or parse the RPC amount objects with
   `amount_from_json`.
2. Run it. It should fail, reproducing the wrong remainder or rounding.
3. Trace each sub-operation (stp_in, stp_out, owner_gives, actual_ofr_in/out and
   each `ceil_*` result) and compare it with a hand-computed rippled trace of
   `BookStep.cpp` / `Quality.cpp` for the same inputs.
4. Change the diverging rounding or branch to match rippled, and keep the test
   as a regression.
5. Redeploy. Confirm the `observer local child vetoed` rate drops to about 0
   under contention and that ledgers built after `consensus_txset_agreed` no
   longer fork.

## Reproducing on testnet

Following the operator's suggestion: create two funded wallets and a WAR-like
IOU trustline, place an offer with a fractional 16-significant-digit IOU price,
then submit an OfferCreate that partly crosses it. Compare the
RippleState/Offer FinalFields in our built ledger with the network's through the
`tx` RPC. Any 1-ULP difference reproduces this class of fork.

## Diagnostics to remove before shipping

The diagnostic binaries (forkdiag, forkclass, agreed, applyaudit, metakeys,
valbal, built in that order) added logging-only instrumentation that logs every
transaction in every ledger: `apply_audit` `consensus_build_tx_result`, the
`consensus_txset_*` events and the enriched veto and adoption logs. They were
to be removed once the transactor was fixed. The deployed diagnostic binary was
`quaxar.valbal-be684a07`. The earlier real fixes (status mirror, owner
parallelization, edge trigger, forward-advance no-demote) stay.

These diagnostics have since been removed: none of `apply_audit`,
`consensus_build_tx_result` or `consensus_txset_*` remains in the code.
