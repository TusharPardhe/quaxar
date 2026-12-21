# Mainnet fork captures, 17 November to 19 December 2026

- Date: 2026-12-19
- Fixed in: `xrpld/app/src/state/payment.rs` (`create_destination_account`,
  `do_payment`)
- Test: `payment_iou_sendmax_through_book_creates_destination_account` in
  `xrpld/app/tests/integration/payment.rs`
- Tooling: `scripts/repair_sparse_capture.py`, and `QUAXAR_REPLAY_TRACE` in
  `xrpld/app/tests/production_replay_fixture.rs`

## Summary

The mainnet validator's fork watcher kept 11 captures from this period. I
replayed each one on `main` (`5823f700`) with the sparse replay harness.

- 10 replay to the network's exact metadata once the capture is complete. They
  were either fixed earlier (the seven Nov 26–28 ledgers, #186) or the capture
  was missing ledger entries that the transactions only read.
- 1 is a new bug. Ledger 109090059, on 19 December, was the only divergence on
  the deployed 3.5.0 build (`593e846e`) since its restart on 6 December. It is
  fixed here.

| Ledger | Date | First replay failure on `main` | Cause | Status |
|---|---|---|---|---|
| 108387966 | Nov 17 | inner Batch tx not applied (terNO_DELEGATE_PERMISSION), then a domain OfferCreate got tecNO_PERMISSION | capture lacked Delegate and Credential entries | matches after repair |
| 108499809 | Nov 22 | payment crossed different offers | capture lacked a book directory page | matches after repair |
| 108504102 | Nov 22 | OfferCreate created a new book directory | capture lacked the book directory root | matches after repair |
| 108596160, 108596210, 108598031, 108606711, 108635597 | Nov 27–28 | inner Batch tx not applied (terNO_DELEGATE_PERMISSION, tefNO_TICKET) | capture lacked Delegate and Ticket entries; the original fork was the zero-fee delegate payer fixed in #186 | matches after repair |
| 108596415, 108607839 | Nov 27 | domain OfferCreate got tecNO_PERMISSION or tecKILLED | capture lacked Credential entries of the taker and of the domain book's offer owners; also #186 | matches after repair |
| **109090059** | **Dec 19** | **Payment got tecPATH_DRY; the network got tesSUCCESS** | **quaxar bug, below** | **fixed** |

## Ledger 109090059

Payment `5345E962…B103` from `rasiAuJc…` spends at most 0.00325 PAXG
(`SendMax`) to deliver 14 XRP to `rDyTVe52…`, an account that did not exist.
The network crossed one PAXG/XRP offer and the PAXG/XRP AMM, created the
account with 14 XRP, and placed the payment at index 36.

quaxar returned `tecPATH_DRY` on every pass and placed it last (index 64),
which shifted the 28 transactions after it by one. The live node refused to
sign that ledger and switched to the network's within about 2 seconds.

### Cause

rippled `Payment::doApply` creates a missing destination AccountRoot before it
picks a branch:

```
SLE::pointer sleDst = view().peek(k);
if (!sleDst) {
    sleDst = std::make_shared<SLE>(k);   // Sequence = view().seq(), Balance = 0
    ...
    view().insert(sleDst);
}
...
if (ripple) { ... RippleCalc::rippleCalculate(...) ... }
```

quaxar created the account only inside `do_direct_xrp_payment`. On the path
branch, used when there is a `SendMax`, paths or an IOU amount, the strand
builder looked up the destination and found nothing. It returned
`terNO_ACCOUNT` with no strands, and `do_payment` mapped that to
`tecPATH_DRY`. Any cross-currency payment that funds a new account was
affected.

### Fix

`create_destination_account` holds the account creation that was in
`do_direct_xrp_payment`, including the `tfSponsorCreatedAccount` sponsor
bookkeeping. `do_payment` now calls it before RippleCalc on the path branch.
The new account is inserted rather than updated, as in rippled. On a `tec`
result the transaction sandbox discards it, as before.

## Why most captures needed repair

`capture_fast.py` collects the parent entries a transaction modified, plus the
accounts, lines and open books it can infer from the transaction. It misses
entries that are only read:

- Ticket entries for `TicketSequence` and Delegate entries for `Delegate`, on
  inner Batch transactions
- Credential entries a permissioned-domain offer checks, for the taker and for
  every offer owner in the domain book
- book directory roots and pages at a quality the transaction did not modify

A missing entry makes the replay fail in a way the network never saw. That
hides real bugs behind capture gaps. `scripts/repair_sparse_capture.py` looks
up every transaction on a full-history server and adds these entries from the
parent ledger. It also writes `<out>.results.json` with the network's per-
transaction results, to compare with a replay trace.

## Reproducing

```
python3 scripts/repair_sparse_capture.py mn_109090059.jsonl fixed/mn_109090059.jsonl --network-id 0
QUAXAR_REPLAY_TRACE='lcl_audit=debug' QUAXAR_SPARSE_REPLAY_JSONL=$PWD/fixed/mn_109090059.jsonl \
  cargo test --release -p app --test production_replay_fixture \
  sparse_production_close_matches_every_canonical_metadata_blob -- --ignored --nocapture
```

`--network-id 0` matters: `capture_fast.py` writes `network_id: 1` for
mainnet captures.

The captures are 60–110 MB each, so they are not committed. The integration
test reproduces the bug without them: it fails with `tecPATH_DRY` before the
fix.
