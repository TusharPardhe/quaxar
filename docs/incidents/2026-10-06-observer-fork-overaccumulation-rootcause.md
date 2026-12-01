# Residual forks: final diagnosis (2026-10-06, iterations 1 to 5)

## Node status at the end of the session

The node was healthy and in lockstep with testnet: `state=full`, validated
sequence within 1 to 3 of the network, 20 peers, 0 wrong-ledger errors and 0
invariant errors. It closed a ledger about every 1.7 s with no stalls. The disk
had 2.4G free and the journal was capped at 300M.

The remaining forks were rare and small (±1 drop, 2 to 4 SLEs), and the node
recovered from each one by adopting the validated chain.

## Two classes of fork

### Class A: over-accumulation and recovery stalls (fixed)

During the earlier investigation the testnet server's disk was 100% full
(30G/30G). The full disk stalled NuDB and ledger-persistence writes, which
caused 16 to 82 s `WrongLedger` recovery stalls and made forks worse through
open-ledger over-accumulation. This was the main stability problem.

The fix was non-destructive: I vacuumed journald (freed
559M), removed about 30 stale diagnostic binaries and set a permanent
`SystemMaxUse=300M` journald cap. After that the 82 s stalls stopped and the
close cadence was clean.

### Class B: CLOB offer-crossing ±1-drop rounding (cause located)

The remaining rare forks are a ±1-drop rounding-direction mismatch in offer
crossing on busy self-dealing market-maker books (rLgZXam / BEEC74 / 1860F4,
book `21FBD3CA`).

Fork 21332266, captured with binary widetrace-1ae45356:

- Two XRP `AccountRoot`s differ by exactly 1 drop, with identical
  `PreviousTxnID`, `Sequence`, `OwnerCount` and `Flags`:
  - `BC3006…`: ours 262640361, validated 262640360 (+1).
  - `1860F4…`: ours 609392365, validated 609392366 (−1).
- The crossing (`CLOB_OFFER_CONSUMPTION`) is against resting offer `2E92317F`
  with `TakerGets=5999993 drops XRP` and `TakerPays=3.039980301943390 524C`
  (quality `oq=5625558974706031031`). A tfSell crossing wanting
  `remaining_out=4000000 drops XRP` consumed `cons_out=4000000` XRP for
  `cons_in=2.026655899060810` 524C, with `owner_funds=3541511999`.
- Fork 21332270 shows the same pattern (offer `9813D76`, 1-drop difference, same
  PrevTxnID), so it reproduces.

The consumed amounts (`cons_out` / `cons_in`) match the network. The ±1 drop
appears in the balance transfer that maps those amounts onto account balances
(`execute_offer_trade` / `ownerGives` / the IOU-to-XRP transfer-rate rounding).
It is a ceil-versus-floor boundary.

These were checked byte for byte against rippled and ruled out: `mul_round` /
`mulRoundImpl`, `get_rate`, `Quality::increment` (`--value_`),
`quality_satisfies_threshold` (`>=`), gateway `send_max` / `multiplyRound`,
`get_book_offers` directory quality (`quality_from_key`), `checkSeqProxy`, retry
classification, canonical ordering and salt, `LEDGER_TOTAL_PASSES=3`,
`MAX_OFFERS_TO_CONSUME=1000` and the avalanche parameters.

An earlier root fork, 21331433, showed a 7.1 XRP difference on an rLgZXam tfSell
self-dealing OfferCreate. It had the same signature at a larger size.

## Fixes shipped in this investigation

- `fix(consensus): only trusted UNL validator proposals influence consensus`
  (7670589f). This matches rippled's `PeerImp::checkPropose`. It changes nothing
  on this testnet, where every validator is trusted, but it is correct.
- The disk-full cleanup and the permanent journald cap. This was environmental,
  and it was the biggest stability gain.

## Next step for Class B

Build a deterministic regression in `book_step_fork_repro_tests.rs` from the
captured amounts: offer `TakerGets=5999993` drops /
`TakerPays=3.039980301943390`
524C, tfSell `remaining_out=4000000`, `owner_funds=3541511999`. Run the full
`execute_book_step` and `execute_offer_trade` transfer and assert that the XRP
balance change matches the network. Today it is off by 1 drop.

Then bisect the single ceil/floor operation in the transfer. The main suspects
are the rounding direction of the XRP-side `mul_ratio_amount` and the
`ceil_out_strict` round-up on the remaining-out clip. Change that one rounding
to match rippled's `BookStep` / `TOffer::consume`.

A wrong rounding change would break every crossing, so before shipping, confirm
over a multi-hour testnet run that the fork rate drops to 0.

## Diagnostics used

These were logging-only and have since been removed from the code:

- `FORK_STATE_DIFF`: field differences on both sides, including PrevTxnID,
  OwnerNode and Indexes, with THIS_LEDGER/INHERITED tags.
- `CLOB_OFFER_CONSUMPTION`: per-offer crossing math, tagged with the sequence
  and
  widened to all crossings.
- `OFFER_CREATE_RESIDUAL`, `CLOB_STOP_*`, `consensus_txset_*`,
  `PROPOSAL_TRUST_TALLY`, `apply_audit` and
  `record_observer_built_for_fork_diff`.

The `7670589f` trust-gate fix stays.
