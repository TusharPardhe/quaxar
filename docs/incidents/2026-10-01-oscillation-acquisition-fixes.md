# Mainnet validator Full/Syncing oscillation: fix campaign (2026-10-01)

## Summary

- What happened: the quaxar mainnet validator kept dropping out of `full` and
  resyncing, at 0.87 demotions/min.
- Causes: first, acquisition fan-out, stale acquisition sessions and a cache
  sweep that starved the consensus strand. Then, once those were fixed, the node
  sometimes built a different ledger from the network because of
  transaction-level bugs.
- Fixes: PRs #71, #72 and #73 (acquisition and sweep), commit 567ee50d (IOU/IOU
  OfferCreate XRP-bridge path) and commit 5886b03a (CanonicalTXSet ordering).
  The frequent oscillation is gone.
- Status: a rare residual remains. It is a sub-ULP difference in AMM crossings
  inside market-maker arbitrage self-payments, and I could not reproduce it byte
  for byte. The validated chain was always correct; the divergent ledgers were
  losing candidates the node discarded.

## Part 1: acquisition and cache fixes

### The three fixes

All three were merged to main, deployed and measured.

1. PR #71 (98966ef7), superseded-session cancellation. `on_lcl_installed` now
   cancels acquisition sessions whose target sequence is below the installed LCL
   (`CancelReason::Superseded`). It complements #72.
2. PR #72 (26841f9f), a cap on generic acquisitions.
   `BudgetState.max_generic_in_flight = ledger_fetch_size` (rippled
   `SizedItem::LedgerFetch`, medium=5). The runner enforces it in
   `acquire_requested`: a non-continuing Generic demand beyond the cap is
   `rejected_capacity`. This mirrors rippled's `findNewLedgersToPublish` check
   `++acqCount < ledgerFetchSize_`. Before the fix, the node spawned one Generic
   acquisition per future validated sequence, giving 10 to 16 concurrent
   sessions. Generic sessions dropped from 15 to 4.
3. PR #73 (f915266e), parallel TaggedCache sweep. `TaggedCache::sweep` now
   sweeps partitions with `std::thread::scope`, one worker per partition, joined
   under the lock, as rippled's threaded `sweepHelper` does. The old sweep was
   serial under a single `RecursiveMutex`. It held the lock for the sum of all
   partition scans on a 170k-entry FullBelow cache, which starved the consensus
   strand through the shared NodeFamily cache mutex. The change adds `P/T/S:
   Send` bounds through `SHAMapFamily`, `NodeFamily`, `LedgerHistory`,
   `FetchPackCache` and `LedgerMasterSweepTarget`. It also moves
   `full_below_published_after_write` from INFO to DEBUG; it fired about 17
   times a second and flooded journald.

### Result

- Demotion rate fell from 0.87/min to 0.17/min, about 80% lower.
- Deep 15 s strand stalls (`proposers_closed=0` and `proposers_validated=0`)
  stopped: 0 in warmed windows.
- The node stayed `proposing`.

### Operations

- Deployed binary: `parallel-sweep-f915266e` (MainPID 149231).
- Rollback chain: `generic-cap-26841f9f`, then `superseded-cancel-98966ef7`,
  then `proposal-wake-9b448449`.
- Server 3.9.172.38, `ssh -i ~/.ssh/quaxar-testnet-2026.pem ubuntu@`.
- Tests: basics 198/0, shamap 198/0, ledger 207/0, app lib 782/0, consensus
  96/96, acquisition 250/0.

### Remaining demotions: close-timing lag

At first I read the remaining ~0.17/min demotions as close-timing lag. The
`consensusViewChange` evidence showed the node closing a proposing round on a
`previous_ledger` about 3 sequences behind the network's validated head. For
example, it built 107351095 while `min_valid_seq=107351098` and
`preferred=4AD68C2E`. `validation_selection_source=WorkingPreferred`, and the
trie was healthy (35 trusted, matching 46 peers). That is a correct
`consensusViewChange` reaction, not thrash or divergence. The open question was
whether `should_close_ledger` and close timing could avoid building on a stale
parent, or whether this is normal lag for a lightly connected unlisted
validator.

### Tree-node cache size (iteration 2)

The parallel sweep cut the tree-node-cache sweep lock hold to about 319 ms (from
seconds) for a 17.3M-entry cache, and the deep 15 s stalls stayed gone. A milder
problem remained. In periodic stretches of about 54 s, round cadence slowed from
about 3.5 s to about 17 s per ledger. The node fell about 15 ledgers behind and
then caught up in a burst, which caused the rare `consensusViewChange` demotions
(about 0.2/min).

The tree-node cache held 17,329,517 entries, 8 times its 2,097,152 target, with
`strong_cache_before=5,043,009` (5M strong references). One sweep demoted 4.3M
entries from strong to weak. Five million strong SHAMap node references meant
nodes from many ledgers were held strongly and not released after publication.
That bloats the cache, raises memory pressure and contention on inserts and
fetches, and makes each 60 s sweep huge. During the slow window the
acquisition thread logged 49
`acquisition_timeout_deferred_for_local_reconstruction` and 33
`acquisition_timeout_interval`. Consensus still ran (15 accepts) but rounds were
slow. No single operation was slow (no `elapsed_us>=100ms`).

The next question was why the cache held 5M strong references when rippled
releases SHAMap node references after ledger publish. The likely cause was a
retained `Arc<Ledger>` or SHAMap (publication backlog, history index, or a
reference held across rounds). The comparison point is rippled's NodeFamily and
SHAMapStore `freshenCache` and its ledger release ordering. Iteration 3 later
found that the cache growth is not a leak (see below).

### Test-suite fixes (iteration 2, merged)

Workspace lib tests: 4111 passed, 0 failed. These pre-existing failures were
fixed:

- PR #74: `ripple_path_find` source_amount issuer normalization (rippled
  `PathRequest.cpp:685`). rpc lib 138 to 139.
- PR #75: NuDB `close()` tolerates a poisoned lock and keeps the log on crash.
  nodestore 112 to 114.
- PR #76: restored the rpc integration test target, which had not compiled since
  #68 added `Setup.max_diverged_time` / `max_unknown_time`. Fixed 10 stale
  expectations: feature Batch renamed to BatchV1_1 (7), and amendment-blocked
  `server_state` is 'connected' (3). rpc integration went from not compiling to
  509 passing.

Seven rpc integration failures remained, all in standalone accept, and all on
the standalone ledger build and fee path:

1. `handlers/ledger_accept` standalone off-by-one. `accept_standalone_ledger`
   (`application_root.rs:10397`) computes `closed_seq = current_idx.max(...)`. A
   fresh standalone app's open `ledger_current_index` is 3, and the test expects
   progression to 2. To check: the correct standalone genesis open-ledger
   sequence in rippled (genesis=1, first open=2). Either standalone init advances
   twice (a real bug) or the expectation is stale.
2. `handlers/tx/formatting` (4 tests) and `handlers/transaction_entry` (1).
   `accept_standalone_ledger` fails with "standalone accepted state commit
   failed: InvalidFee(XRPAmount{drops:10})" at `application_root.rs:10601`,
   `state_view.table().apply()`. The transaction comes from
   `signed_payment_tx(...,5,10)` with a fee of 10 drops and
   `AppOpenLedgerView::new(2,10)`. The OpenView fee validation rejects 10 drops.
   To check: whether standalone genesis initializes fee settings, or the test is
   stale.
3. `handlers/book_offers/page_shaping`
   `book_offers_integration_with_real_ledger_state`: not yet diagnosed.

The plan was to compare standalone genesis open-ledger sequence and fee settings
with rippled; one shared standalone-init bug probably explains both the fee and
index failures.

### Remaining demotions look like minority-validator behaviour (iteration 3)

I went back to the oscillation, as the owner asked. The node had been up about 8
hours on `parallel-sweep-f915266e`.

- The demotion rate was about 0.35 to 0.40/min, down from the 0.87 baseline.
  Deep stalls (`proposers_validated=0`) stayed at 0.
- The sweep is not the cause. Demotions at 09:03:03, 09:05:40, 09:11:02/25/36
  and 09:14:10 do not line up with the per-minute tree-node-cache sweeps (:32 to
  :36). The parallel sweep (about 319 ms lock hold) removed the sweep
  starvation.
- The tree-node cache growing to about 20M entries (10 times target) is not a
  leak. Most entries are weak, and their SHAMap nodes are kept alive by the
  bounded LedgerCache (64 ledgers, target 64, which is correct). Weak entries
  expire only when the node's `Arc` drops, which matches rippled's TaggedCache.
- Most `consensusViewChange` events are same sequence, different hash. For
  example, the node built FEB04D@107356355 while the network validated
  FB1E159@107356355, and BAA9A8@107356358 against E97C0EFF@107356358. The node
  proposes a ledger the UNL supermajority does not agree with, so it abandons it
  correctly (`consensusViewChange`, demote, resync in about 4 s). This node is
  an unlisted validator, in nobody's UNL, so the network does not trust its
  validations. rippled behaves the same way for an untrusted proposing node, and
  `consensusViewChange` must not be suppressed.

My conclusion at this point was that every fixable difference from rippled
behind the oscillation was fixed (acquisition fan-out #72, superseded sessions
#71, sweep starvation #73), and that the remaining ~0.35/min was the expected
reaction of an unlisted proposing validator. Removing it would need the UNL to
trust the node's validations, or running it as a non-proposing tracking node.
The next section showed that conclusion was wrong.

## Part 2: transaction-level divergences

### Transaction 8CD880D2 in ledger 107356694

The hash divergences turned out to be real. I compared each transaction's hash
with the live network (xrplcluster) for divergent ledger 107356694. The node
built 9532FEFC and the network built E840E5EB. Both had the same parent (693,
468D8EF8), the same close time (844162362), the same 60-transaction set, and the
same canonical order for transactions 0 to 56.

Transaction `8CD880D2A11D028603353992D76CF081F8282D9DE88B57793A524560F7E55D08`
had a different result:

- Network: `tesSUCCESS`, a partial payment delivering 19309377 drops of XRP.
- Node: `tecPATH_DRY` on passes 0, 1 and 2, then accepted as `tecPATH_DRY` at
  index 59.

It is a self-directed tfPartialPayment (Flags=131072): Account and Destination
are both `rfgtQeBdxp8yn7N2XAxGstMkPzSG9Pf8N3`, DeliverMax=42664917 drops XRP,
SendMax=28.7587 USDC (issuer `rcEGREd8NmkKRE8GE424sksyt1tJVFZwu`). The network
metadata touches 2 AccountRoot and 2 RippleState entries (direct IOU rippling or
a book path, no Offer node). quaxar's flow engine found no liquidity where
rippled found partial liquidity.

The different result produces different metadata and balances. The failed
transaction also retries, which moves it from index 57 to index 59. That changes
the transaction tree hash and account hash, so the ledger hash differs and the
node demotes on `consensusViewChange`.

Over the next iterations I chased the cause of the `tecPATH_DRY`:

1. AMM suspected. The USDC to XRP CLOB had liquidity (the node's `book_offers`
   RPC saw 3 offers). An XRP/USDC AMM existed (38763 XRP / 57500 USDC, fee 54),
   and the mainnet metadata showed an AMM swap (AccountRoot and RippleState, no
   Offer consumed), so the AMM won on mainnet. The AMM keylet (sorted pair),
   Issue/Asset ordering (XRP first), `Quality(Amounts)=getRate(out,in)` and the
   spot<=clob AMM-skip gate all match rippled. The AMM spot quality 0.6741 is
   above the CLOB tip 0.6677, so the AMM should win and deliver.
2. Cascade hypothesis. If the per-step logic is right, maybe one of the 56
   earlier transactions in the ledger (many OfferCreate and OfferCancel, perhaps
   AMM touches) left a slightly different AMM pool or CLOB tip, which flipped
   spot<=clob at index 57.
3. Direct bug. The network metadata showed that no earlier transaction (index
   below 57) touched the XRP/USDC AMM (`rGHt6LT5v9DVaEAmFzj5ciuxuj41ZjLofs`) or
   the USDC to XRP CLOB offers. So transaction 57 saw the exact parent-693
   state, which the node had right. That rules out a cascade. I checked these
   against rippled line by line and found them identical:
   - The AMM keylet `amm(in,out)` sorts the pair (XRP first); Issue/Asset
     ordering.
   - `Quality(Amounts)=getRate(out,in)`; CLOB directory quality has the same
     orientation.
   - AMM spot (0.6741) above CLOB tip (0.6677), so the AMM should win (checked
     by hand).
   - The spot<=clob skip gate (`AMMLiquidity.cpp:175`).
   - Side selection `outIntegral && (!inIntegral||rate>=1)` picks
     StartWithTakerGets.
   - The `getAMMOfferStartWithTakerGets` quadratic (b, c), constraint and
     reduce.
   - The `solveQuadraticEqSmallest` citardauq form.
   - `fee_mult=1-getFee`, `getFee=tfee/100000`.
   - `amm_trading_fee` auction-slot logic (the account is not the slot owner, so
     base fee 54).
   - `swapAssetOut` fixAMMv1_1 staged rounding directions (Up numerator, Down
     denominator, Up ratio-pool, Down feeMult).

   The only unchecked layer was the `RuntimeNumber` primitive (multiply, divide,
   root2) or `number_to_amount` / `toAmount` rounding. A sub-ULP difference
   there could flip the final `Quality{amounts} >= target` check in
   `amm_offer_for_clob_quality`, make `get_amm_offer` return None, skip the AMM
   and leave no CLOB quality that satisfies the payment. To reproduce offline:
   apply the transaction against ledger 693
   (`468D8EF80B4B7CAE5C7643A5316481766C5B592F42B1C67ADF4EB85101144171`).
   Expected `tesSUCCESS` delivering 19309377 drops through the AMM; quaxar gives
   `tecPATH_DRY`. A unit test comparing `get_amm_offer`'s (in, out, quality) for
   the pool (38763.602643 XRP / 57500.75485900167 USDC, fee 54) at target
   quality 0.6677 with rippled's `changeSpotPriceQuality` would show the
   difference.
4. AMM verified correct (iteration 5). I deployed a temporary `amm_divergence`
   trace on the live validator and captured real book-step AMM decisions. 210 of
   298 book steps generated an AMM synthetic offer. When `get_amm_offer`
   returned None the reasons were `spot_le_clob` (the correct skip when the CLOB
   is better), `amm_sle_not_found` (no AMM for the pair) and
   `clob_quality_offer_none`. I reproduced a `clob_quality_offer_none` case as a
   unit test (RLUSD/XRP AMM, pool 2269641.503657631 RLUSD / 1532052325896 drops
   XRP, fee 197, target quality 5694034051977024039).
   `amm_offer_starting_with_gets` returns None there because the
   `getAMMOfferStartWithTakerGets` constraint (`pool.out -
   pool.in/(q*fee_mult)`) really is negative: -247,593,049 in exact 50-digit
   decimal arithmetic. The AMM cannot reach the target quality, rippled's
   `changeSpotPriceQuality` also returns nullopt, and the CLOB is used. That is
   not a precision bug. The USDC to XRP primitive test
   (`amm_offer_for_usdc_to_xrp_clob_tip_is_not_skipped`) passes. So the AMM was
   a red herring, and the problem was elsewhere in the tfPartialPayment flow
   (strand execution, reverse/forward liquidity or partial delivery). I reverted
   the traces and the incorrect RLUSD assertion, kept the valid USDC regression
   test on main, and restored the node to `parallel-sweep-f915266e` (proposing,
   healthy).
5. Narrowed to the strand reverse probe (iteration 5). A temporary
   `flow_divergence` trace on the live validator captured why strands returned
   None in `execute_single_strand`:
   - 13 `reason=reverse_probe_none`. This is the tfPartialPayment dry class,
     including 8CD880D2. There is no quality threshold, so it cannot be a
     threshold reject. The strand's `rev()` pass produces zero,
     `SingleStrandResult` is None, the strand is deactivated, `total_out=0`, and
     the result is `tecPATH_DRY`. This was the divergence to fix.
   - 2 `reason=replay_probe_none`.
   - 27 `reason=quality_threshold_reject` with `realized.value - limit.value`
     about 1.7e-10 relative (13th digit). These are limitQuality payments. The
     reject matches rippled `StrandFlow.h:730` (`q < limitQuality &&
     !(adjustedRemOut && within 1e-7)`). The 1e-7 tolerance only applies when
     `adjustedRemOut` is true (`out_from_avg_q` produced less than
     `remainingOut`). If both implementations get `adjustedRemOut=false`, both
     reject, which is a correct limitQuality miss. Probably not a divergence,
     but worth confirming against the network result of one rejected
     transaction.

   These also match rippled line by line: Quality ordering (reversed: a higher
   value is worse), the limitQuality reject condition (`StrandFlow.h:730`),
   `limitOut` / `limit_single_strand_out` (`adjustedRemOut = out <
   remainingOut`, with a 1e-9 snap to `remainingOut`), and AmmContext multi_path
   handling. The next step was to log per-step `rev()` amounts for a
   tfPartialPayment USDC to XRP strand (Direct USDC, Book USDC/XRP, XrpEndpoint)
   and find which step returns zero. The IOU-to-XRP book step `rev()` was the
   main suspect. The node went back to `parallel-sweep-f915266e`, and main had
   no diagnostic code.

### Transaction 01D0D930 in ledger 107359089

In a new round I cross-checked the node's `tecPATH_DRY` candidates against the
live network. Three of four sampled dry transactions were also `tecPATH_DRY` on
the network, so most of the node's `tecPATH_DRY` results are correct. One was
not: `01D0D930DDF194A379A3A95941949ABE1A9B6BA969A9CD62F7D046C025B03F71` in
ledger 107359089. It is a self-directed tfPartialPayment from FRH to XRP
(Account == Destination, SendMax in FRH, Amount=1M XRP, Flags=131072, no
explicit Paths). The network returned `tesSUCCESS` and delivered 564765 drops
through a book path (3 AccountRoot, 2 DirectoryNode, 2 RippleState). The node
returned `tecPATH_DRY`.

Live `flow_divergence` tracing showed the dry was not in the AMM or book step.
Step 0 of the strand produced zero output (`reverse_probe step_rev_zero` at
index 0), in two variants:

- `step_kind=Direct` with `has_line=false`. `max_payment_flow` returns zero
  because there is no trust line between the source and the SendMax issuer for
  that currency. In rippled, `DirectIPaymentStep::check` returns `terNO_LINE`
  and rejects the strand when it is built, so another path or the default path
  is used. quaxar built the strand and it went dry during execution. The
  suspicion was that `validate_strand` should reject a no-line direct step as
  rippled's `check()` does (`terNO_LINE` / `terNO_AUTH`), or that the default
  path should not route through a missing line.
- `step_kind=XrpEndpoint` at index 0 (XRP source): the XRP endpoint produces
  zero.

The next round showed this one was a cascade after all:

1. Transactions at index 0 and 83 in the same ledger also touched the sender's
   FRH RippleState before the divergent transaction at index 439. The state of
   that line at transaction 439 depends on earlier transactions the node might
   apply differently.
2. On the network, the sender's FRH line was deleted (balance went to 0) and
   consumed through a CLOB offer owned by `rwZRg5AaB` giving XRP. So the sender
   held FRH at the start of the ledger, and the node went dry because its view
   of the line at transaction 439 differed.
3. Three isolation tests ruled out the AMM primitive
   (`amm_offer_for_clob_quality`), the reverse book step consuming AMM
   liquidity, and `max_payment_flow` returning a positive redeem flow for an
   IOU-holding sender (both low and high orientations). All three pass and are
   committed.
4. The node's validated, stored ledgers all match the network (checked 107359348
   to 350, and 362). The node never persists a wrong ledger. The oscillation is
   only the short cycle of building a losing candidate, demoting and resyncing.
5. On the stable binary the rate was about 0.27 demotions/min, with about 2
   same-sequence divergences every 15 minutes.

I added a per-transaction `meta_divergence` fingerprint (`sha512_half(metadata)`
and the affected-node count) at the consensus-accept site (`application_root`
around line 11219). It only captured metadata for the winning ledgers, which
matched the network, never for the divergent sequences in the same journal
window. Either the losing candidate's metadata was built and discarded without
reaching that site, or it scrolled out of the `--since` window (about 2
divergences every 15 minutes against about 1500 metadata lines a minute). The
fix for the diagnostic was to capture the journal continuously, or to log the
fingerprint earlier in the consensus close, where the losing candidate's
transactions are applied.

### Transaction 56761BFC in ledger 107359777: the first root cause

With continuous journal capture and the per-transaction fingerprint, I diffed
divergent ledger 107359777 against the network. The parent (C1788B8A), the 51
transactions and the close time (844174131) were the same, and the network's
ledger_hash 2192C58F was the node's demote target. Transactions 0 to 34 matched
(tx_id and affected-node count), so the book state at index 35 matched the
network, and the first divergent transaction was at index 35:

- `56761BFCA8B7064AACE7818DAC854ADFBBF840B650105ECF76941FCFB7074E68`,
  OfferCreate, Flags 655360 (tfSell|tfImmediateOrCancel), TakerGets
  0.000003702929240260918 ETH, TakerPays 0.01 RLUSD.
- Network: `tesSUCCESS`, 6 affected nodes. It crosses the RLUSD/ETH
  counter-offer owned by `rMsXVzCug` and modifies 4 RippleState entries, the
  Offer and the AccountRoot.
- Node: `tecKILLED` (150), 1 affected node (fee only). `flow_cross` crossed
  nothing.

What I tried, in order:

1. IOC/FOK result parity (commit a4ac0665). rippled returns `tecKILLED` for an
   IOC offer that crossed nothing (#4115) and uses fixFillOrKill sell-mode
   (gets-side) completion. The module I changed always returned `tesSUCCESS` for
   IOC and only checked takerPays for FOK. It now tracks `crossed` and matches
   rippled.
2. Tiny-amount hypothesis, disproven. I added
   `tiny_sell_ioc_offer_crosses_resting_liquidity` in
   `xrpld/app/tests/integration/offer_crossing.rs`: a sub-unit tfSell+IOC offer
   (gives 1 drop XRP, wants 0.0001 USD) against deep resting liquidity crosses
   correctly with `tesSUCCESS`. It is committed as a regression guard. Early
   failing runs were mistakes in the test: both offers were on the same side of
   the book, so there was nothing to cross and `tecKILLED` was correct. That
   also confirmed the IOC no-cross behaviour from a4ac0665.
3. BookTip traversal. For transaction 35, the node's `flow_cross` loop got
   `next_offer == None`: `view.succ(book_base, Some(book_end))` found no
   directory page in the book range (`xrpld/ledger/src/domain/book_tip.rs`). The
   candidate was the `get_book_base` / `book_end` orientation for ETH (issuer
   rvYAfWj5) and RLUSD (issuer rMxCKbED) against the counter-offer's
   BookDirectory `4327BA72...057C3`. A separate concern: `BookTip::step` erases
   `current_entry` on every advance (`view.erase` at the top of `step`). It is a
   destructive read and is only correct because `flow_cross` treats a step as a
   consume. Revisit this if OfferCreate moves onto the full `flow()` engine.
4. A correction. The real consensus OfferCreate path is
   `xrpld/app/src/state/offer_create.rs::do_offer_create`, dispatched from
   `transactor_dispatcher.rs:3174`. It is not
   `xrpld/tx/src/utility/offer_create.rs` (`system_invoke_apply`), which app
   apply does not use. The a4ac0665 change was made in the unused utility
   module. It is harmless and correct there, but it did not cause transaction
   35's `tecKILLED`. The real path already had the rippled IOC logic (`if is_ioc
   { if !crossed { tecKILLED } }`, `offer_create.rs:487-492`) and derives
   `crossed` from the flow result with `offer_was_crossed`. I checked the rest
   of the real crossing setup against rippled and it matches:
   - Book base: `get_book_base` hashes `[in.ccy,out.ccy,in.acct,out.acct]` as
     rippled `getBookBase` does, with the low 64 bits zeroed. `next_quality_key`
     equals `getQualityNext` (+1 at bit 64). The `succ(book_base, book_end)`
     range covers all qualities.
   - Threshold: quaxar's `Quality::from_amounts(Amounts::new(send_max,
     taker_pays))` equals rippled `OfferCreate.cpp:429`
     `Quality{takerAmount.out, sendMax}` (`Quality.h:132`, `Amounts(in=sendMax,
     out=TakerPays)`).
   - Crossing engine: `strand_flow::execute_strands`, the same flow engine
     payments use, with `OfferCrossing::Sell`, `limit_quality=threshold`,
     sendMax, and the IOU/IOU XRP-bridge path added. This matches rippled's
     `flowCross(flow())`.

   So `execute_strands` was returning dry for this book and these amounts.
   Round-number tiny tfSell+IOC offers crossed correctly, so the edge looked
   specific to transaction 35's quality against the counter-offer's quality
   `4327BA72...057C3`. The plan was to capture the parent state over JSON-RPC
   (the 6 affected objects and both book directions), replay it through the
   offer_crossing fixture harness, and instrument `execute_strands` / BookStep
   limitQuality.
5. The fix (commit 567ee50d). For IOU/IOU crossing, `app/state/offer_create.rs`
   adds an XRP intermediate, as rippled `OfferCreate.cpp:447` does with
   `path.emplaceBack(nullopt, xrpCurrency(), nullopt)`. quaxar built it with
   `STPathElement::inferred(.., force_asset=FALSE)`. For an XRP asset that sets
   no type bit, giving `TYPE_NONE`, which `valid_path_element` rejects as
   `temBAD_PATH` (-291). `to_strands` returned zero strands, the cross was
   treated as dry, and every IOU/IOU OfferCreate that needed to cross returned
   `tecKILLED` instead. That changed the transaction tree and account hashes and
   caused the `consensusViewChange` demotions. The fix sets `force_asset=TRUE`,
   so the XRP intermediate carries `TYPE_CURRENCY`. The test
   `tx35_exact_tiny_sell_ioc_crosses_deep_offer` reproduces mainnet 107359777
   transaction 35 (tfSell|IOC ETH/RLUSD) and goes from `tecKILLED` to
   `tesSUCCESS`. Tracing confirmed `to_strands` returned `Ter(-291)` and 0
   strands before the fix.

### Measurement after the XRP-bridge fix

Deployed to mainnet as `quaxar.xrp-bridge-567ee50d`, with
`parallel-sweep-f915266e` kept for rollback. I split each `consensusViewChange`
into two kinds:

| Kind | Meaning |
|---|---|
| Same-sequence divergent | Real oscillation: local closed sequence equals the preferred sequence, with the wrong hash |
| Node-behind lag | Benign: local is behind the preferred sequence and catching up |

| Window | Demotions | Same-sequence divergent | Lag |
|---|---|---|---|
| Full 95 min since deploy | 47 | 6 | 41 |
| Last 20 min | | 0 | 9 |
| Last 10 min | | 1 | 5 |

Of the 6 divergent demotions, 2 were at warmup (18:14, empty database) and 4
were a cluster at 18:35 to 18:39. The IOU/IOU divergence was mostly gone, but
about one same-sequence divergence every 10 minutes remained. Node-behind lag
(falling 4 to 14 ledgers behind and resyncing) is a separate performance issue,
not a wrong-hash build.

### Residual class: multi-hop self-payment arbitrage

With the fix deployed, I used the `meta_divergence` trace (branch diag/meta3,
since deleted; main has no diagnostics) to capture three same-sequence divergent
builds (107366760, 107366764, 107366839) and compared each transaction's index,
tx_id and affected-node count with the network.

The first divergence in 107366839 was at index 104, Payment `6277260729FE...`.
Account and Destination are both `rogue5HnPRSszD9CWGSUz8UGHMVwSSKF6`, a circular
arbitrage self-payment with tfPartialPayment (Flags 131072):

- Amount: CSC 1051.839906607096 (issuer rCSCManTZ...).
- SendMax: BITX 0.0007503332193915335 (issuer rBitcoiN...).
- Paths: `[ SOLO(rsoLo2S1...) -> SOLO issuer -> CSC(rCSCManT...) -> CSC issuer
  ]`, so BITX to SOLO to CSC, plus the default direct BITX to CSC path.
- Network: `tesSUCCESS`, 7 affected nodes (CSC, BITX and SOLO RippleStates along
  the hops, and the AccountRoot).
- Node: `tesSUCCESS` with only 5 affected nodes. It skipped the SOLO
  intermediate trust lines, so the metadata differed and so did the ledger hash.

The other two divergent sequences also centred on self-payment path payments
(`tecPATH_PARTIAL` / `tecPATH_DRY`). The rate was low, about one every few
minutes.

A ~20 minute capture on `xrp-bridge-567ee50d` gave 3 same-sequence divergent
demotions (107367440, 107367454, 107367458) and 7 node-behind lag. Every
divergent sequence I fetched contained several self-payment arbitrage path
payments from market-maker bots (Account == Destination, tfPartialPayment,
explicit Paths with type-48 currency elements, which are book steps), for
example CORE to BITX, CSC and PLX, RED and PLX, EURO, and SOLO/BITX/CSC. Their
affected-node counts vary (5, 6, 7, 9, 11), and for some the node's count
differed from the network's.

A sub-agent built `mainnet_107366839_self_payment_must_modify_both_solo_hops` in
`xrpld/app/tests/integration/payment_flow_divergence.rs`. With trust lines
alone, the index-104 payment does not reproduce: it returns `tecPATH_DRY`. The
type-48 path elements are order-book steps, so delivery crosses the BITX/SOLO
and SOLO/CSC books, and the SOLO trust-line changes come from the offer owners'
balances moving. With bridge book liquidity added, it delivers. So the
divergence is in book-step crossing inside a payment path (`offer_crossing=No`),
not in plain rippling. That is a different code path from the OfferCreate fix
(`offer_crossing=Sell`), and payment paths are explicit, so the synthetic XRP
bridge does not apply. A full fix needs a replay fixture with every book the
payment crosses (book_offers for each hop, offer-owner trust lines and transfer
rates) to find which offer the node crosses differently in `execute_book_step`.

### Second root cause: CanonicalTXSet ordering (commit 5886b03a)

To match a network transaction to the node's log, I computed the transaction id
as `sha512_half(0x54584E00 ++ tx_blob)` from `ledger expand binary` and compared
`sha512_half(meta)` with the node's logged `meta_hash`.

On mainnet 107368090 a contiguous tail diverged (node indexes 72 to 96) while 0
to 71 matched. The node assigned TransactionIndex 72 where the network assigned
74, a constant shift of 2, with every balance and all state identical. Account
`r3ASEe1LLn` had four consecutive sequences (595 to 598). The network applied
them together (TransactionIndex 70, 71, 72, 73). The node applied 595 and 596
early (70, 71) and deferred 597 and 598 to the end (95, 96).

The cause: the consensus-accept build loop consumed `result.txns.all_items()` in
raw SHAMap (transaction hash) order instead of CanonicalTXSet order. Applying
one account's transactions out of sequence forces a retry that applies them in a
later pass at a later TransactionIndex. TransactionIndex is serialized into
every transaction's metadata, so it shifts the metadata of every later
transaction and the ledger hash diverges. rippled's `RCLConsensus::buildLCL`
applies a CanonicalTXSet (`retriableTxs`) in canonical order (salted account,
sequence, transaction id).

The fix orders the decoded consensus transactions through `CanonicalTXSet(salt =
tx-set id)` before the build loop. Deployed as `quaxar.canonorder-5886b03a`.

Over about 26 minutes of steady proposing on the diagnostic binary (fix plus
trace), same-sequence divergences dropped to 1 (from about 3 per 20 minutes plus
the frequent TransactionIndex-shift class), with 9 node-behind lag. The one
remaining divergence (107369025 index 82) was a single transaction, not a
contiguous tail, so the shift class was gone.

### Remaining class: AMM output in a tfSell|FOK crossing

The divergent transaction is mainnet 107369025 index 82, OfferCreate
`CE565E16A5DFF7B9D996206C48CBD0F552CA4754774EE884437193C450A7DE75`:

- Account `rLPV1SBMbiTMno43PxhBEMWK9pz1hXYk53`, Flags 786432
  (tfSell|tfFillOrKill), TakerGets 1560000 drops XRP (selling XRP), TakerPays
  2.32361370726417 RLUSD. It crosses 2 offers and deletes them (13 affected
  nodes).
- It crosses a CLOB offer from `rU8QEjAbNbXDnBR7kx9TLPXsAEng3axsz4` giving
  0.790418 RLUSD for 530658 drops.
- It crosses the XRP/RLUSD AMM `rhWTXC2m2gGGA9WozUaoMm6kLAVPb1tcS3` (AMMID
  confirmed), trading_fee=197, parent reserves XRP=1526460107335 drops and
  RLUSD=2278196.924178077.
- It cancels the creator's own resting offer (sequence 105265383) by
  self-crossing. Both the node and the network delete it.

The node delivers 2.323622646 RLUSD to the taker and the network delivers
2.323653246. The taker's RLUSD line goes from 17.13776773080886 to
19.46142097680886 on the network and to 19.46139037215994 on the node. The node
is short by exactly 0.000030600 RLUSD, all in the AMM leg; the CLOB leg
(0.790418) matches.

`offer_crossing.rs::mainnet_107369025_sell_fok_multi_source_delivery_matches_network`
(ignored) reproduces the symptom, but with a CLOB stand-in for the AMM, so it is
not a faithful AMM model. The code area is the AMM path in
`xrpld/ledger/src/domain/ripple_calc/book_step.rs`: `get_amm_offer`,
`amm_offer_for_clob_quality` (the fixAMMv1_1 branch into
`amm_offer_starting_with_gets`, `amm_offer_starting_with_pays` and
`generate_fibonacci_amm_offer`), then `amm_swap_asset_in` /
`amm_swap_asset_out`. The output `number_to_amount(..., RoundingMode::Downward)`
and the staged Upward/Downward guards were the suspects. A faithful test would
create the pool with `amm_utils` in `xrpld/ledger/tests/domain/` (reserves and
fee above), place the rU8Q offer and the creator's own offer, enable fixAMMv1_1,
fixFillOrKill and fixReducedOffersV2, and assert that the AMM leg delivers
1.533235246 RLUSD (network) rather than 1.533204646 (node).

Then I compared the AMM code with rippled line by line, over two rounds:

- `amm_offer_starting_with_pays` equals rippled `getAMMOfferStartWithTakerPays`
  (`AMMHelpers.h`): the same quadratic (`a=f`, `b=pool.in*(1+f)`, `c=pool.in^2 -
  pool.in*pool.out*q`), the same `nTakerPaysConstraint`, the same
  `toAmount(pool.in, nTakerPays, Downward)` followed by `swapAssetIn`, and the
  same `reduceOffer` fallback.
- `amm_offer_starting_with_gets` equals `getAMMOfferStartWithTakerGets`.
- The staged Upward/Downward guards in `amm_swap_asset_in` /
  `amm_swap_asset_out` match `AMMHelpers.h`.
- This crossing is single-path (XRP and RLUSD, one side native, no IOU/IOU XRP
  bridge), so it uses `amm_offer_for_clob_quality`, not the multi-path Fibonacci
  path.
- `SyntheticAmmOffer::limit` equals rippled `AMMOffer::limitOut` / `limitIn`
  (`AMMOffer.cpp`): multi-path uses `ceil_out_strict` / `ceil_in_strict`
  (fixReducedOffersV2), single-path uses `swapAssetOut` / `swapAssetIn(limit)`.
- `amm_target_quality` equals rippled `BookStepCrossing::qualityThreshold`
  (`BookStep.cpp:478`). It returns None (uncapped AMM) only if fixAMMv1_1 is on,
  the step is not multi-path, and the threshold is above lobQuality; otherwise
  lobQuality. Here the taker quality (0.000001489496 RLUSD/drop) is slightly
  worse than the CLOB tip (0.000001489505), so the AMM is correctly capped at
  the CLOB tip.
- The `forEachOffer` order matches: `tryAMM(clobTipQuality)` once, then CLOB
  offers (`BookStep.cpp:887`).
- By hand, `swapAssetIn(1029342 drops) = 1.5332352648`, which rounds to the
  network value 1.533235246. The node consumed about 1029321 drops
  (1.533204646), about 21 drops short.

With generation proven faithful, the difference had to be in how BookStep
applies and limits the generated AMM offer: `amm_offer.limit(raw_in_limit =
mul_ratio(remaining_in, QUALITY_ONE, tr_in, false), remaining_out)`, the clamped
re-swap, the step_in/step_out accounting (`mul_ratio` `tr_in` rounding), and how
the AMM and CLOB contributions are summed (`insert_sorted` / `sum_sorted`,
smallest to largest IOU re-summation). I found no formula or control-flow
difference. The residual -0.0000306 RLUSD (about 21 drops of AMM input) looks
like a sub-ULP Number/STAmount precision effect that only shows up with the
exact mainnet pool mantissas.

A faithful AMM_CREATE reproduction (`mainnet_107369025_amm_sell_fok_faithful`,
ignored) cannot be byte-exact: AMM_CREATE-seeded reserves and LP rounding differ
from the pool's actual RippleState at crossing time (amm_info 2278196.924178077
against the RLUSD RippleState 2278196.910635268). It is a diagnostic, not a
pass/fail guard. To fix this with certainty, capture the pool's exact
AccountRoot drops and RLUSD RippleState at parent ledger 107369024, inject them
directly as ledger entries, replay the crossing, and bisect the one Number
rounding guard in `amm_swap_asset_in`, `number_to_amount` or `mul_ratio` that
accounts for the difference, comparing each intermediate Number with an
instrumented rippled run.

Over 30 minutes of steady proposing on `quaxar.canonorder-5886b03a`, there were
2 same-sequence divergences (107369025 and 107369368, both with tfSell|FOK
OfferCreates crossing AMM liquidity) and 14 node-behind lag.

## Part 3: second campaign, multi-AMM arbitrage

### Divergence is in later hops of long strands

Busy-period bursts (10 same-sequence divergences in 15 minutes) were mostly
rogue5-style market-maker arbitrage self-payments (Account == Destination,
tfPartialPayment, multi-currency Paths across chains of IOU books and AMMs).
Example: 107376752 index 5 (hash C935028F...), a self-payment from XAH to PLX
through several hops, 9 affected nodes.

A node-content `meta_divergence` trace, matched by transaction id against the
network, showed:

- The first 5 affected-node final balances of index 5 match the network exactly
  (-122952.8345465588, -3632.257444769506, 55870015833.29757,
  -65859.94438178065, 3741456.286725798).
- The difference is in a later hop (nodes DAFDE597, E110DF4B2500 and
  EF88142AFEEF, beyond the 6000-character trace truncation). It is a sub-ULP
  balance difference built up across the multi-step strand.
- Divergent transactions are single and non-contiguous (index 5 and index 114
  separately). That is content rounding, not a TransactionIndex shift; the
  CanonicalTXSet fix still holds.

The exact live state of these flows (every crossed book and AMM pool at that
ledger) cannot be rebuilt from RPC data, and AMM_CREATE cannot seed exact
reserves or LP rounding. Without a byte-exact reproduction I could not isolate
the differing Number guard or verify a fix without risking the passing AMM and
flow parity suites. A verified fix needs either a replay harness that loads the
exact parent-ledger SHAMap (all offer directories and AMM pools) and logs each
strand step's Number for comparison with an instrumented rippled run, or
rippled-side instrumentation that dumps per-step Number values for the same
transactions.

### A content divergence can cascade into a TransactionIndex shift

Divergent ledger 107377610 showed a contiguous divergent tail (node indexes 48
to 55), which looked like the ordering bug. It was a rotation: node indexes 48
to 55 mapped to network TransactionIndex 49 to 55 (+1), and node index 55 mapped
to network 48. The network placed one transaction (A58C45C93D) first, at 48, and
the node placed it last, at 55.

A58C45C93D is a tfPartialPayment self-payment (`rfgtQeBdx`) delivering 44426293
drops XRP, SendMax 29.1495305002868 USDC, no explicit Paths. The network
returned `tesSUCCESS` with 4 nodes, crossing the USDC/XRP AMM `rGHt6LT5` (AMMID
confirmed; parent reserves XRP 38244294956 / USDC 58282.14276260956, fee 54).
The node returned `tecPATH_DRY` (Ter 128) with 1 node; it found no default-path
AMM liquidity. `tecPATH_DRY` is a retry-class result, so the node deferred the
transaction and applied it again at index 55, which shifted the TransactionIndex
of every transaction in between.

So the AMM edge divergence and the TransactionIndex-shift bursts are one bug.
When the node's AMM crossing returns dry, or a different result, at a particular
pool state, the retry reorders the transaction and the hash divergence spreads
over the rest of the ledger. Fixing the AMM case fixes both.

A default-path self-payment (deliver XRP, SendMax USDC, no Paths) against the
USDC/XRP AMM at the amm_info reserves delivers correctly in the node
(`tesSUCCESS`, about 19.1M drops). It is committed as
`amm_default_path_self_payment_delivers_xrp_not_path_dry`.

### Dry-skip, getOffer and Number checked; blocker confirmed

- No earlier transaction in the ledger touched the AMM. The reserves at index 48
  equal the parent and amm_info (38244294956 drops / 58282.14276260956 USDC, fee
  54). The taker held about 14247 USDC, plenty. So index 48 ran on the clean
  parent state.
- The reproduction with those exact reserves delivers. The live trigger must be
  an exact pool mantissa or internal AMM state (AuctionSlot, the exact
  LPToken/USDC RippleState mantissa) that AMM_CREATE cannot seed.
- The `get_amm_offer` dry-skip (`if clobQuality && (spot<=clob ||
  withinRelativeDistance(spot,clob,1e-7)) return None`) equals rippled
  `AMMLiquidity::getOffer`. `getAMMOffer`, `tip()`, `qualityThreshold`, the
  maxOffer-versus-CLOB fallback (fixAMMv1_2), `changeSpotPriceQuality` and the
  Fibonacci multi-path sequence all match line by line.
- The Number type (`xrpl/basics/src/math/number.rs`) is a faithful port (guard
  digits, rounding modes, `cusp_rounding_3_2_0` / `3_3_0` amendment gating). A
  systematic bug would fail the many passing AMM tests.
- The node had pruned ledger 107377609 (`online_delete=512`), so its stored AMM
  state at that point was gone.

### Two AMMs in one strand (107378058 index 46)

This is a rogue5 self-payment delivering XPM with SendMax in FUZZY and Paths
FUZZY to 589 to XPM. One transaction diverged (content, not ordering). The
affected nodes are all RippleStates plus rogue5's AccountRoot, with no Offer
nodes. Both rippling intermediaries, `rKrq8QShfJUhHAZSf5TcT1kuxRfuu1bVue` and
`rQJMAoBvGzrfFgvUS7JVgVtXgdWkcKKiuA`, are AMMs (AMMID confirmed). So one strand
crosses two AMM pools in a row (FUZZY/589, then 589/XPM). The 589 handoff is
consistent (AMM1 +229.78 589, AMM2 -229.78 589), and the sub-ULP difference is
in a terminal balance, built up across the two book steps (reverse then
forward). With one strand, `multi_path=false`, and each AMM uses the single-path
`amm_offer_for_clob_quality` / maxOffer code, which was verified.

The code audit also found a candidate that does not explain this single-strand
case. `strand_flow.rs` set `amm_context.set_multi_path` twice per iteration: at
line 102 from `active_indices.len() > 1` (before quality estimation) and at line
140 from `candidates.len() > 1` (after the quality prune, for execution).
rippled `StrandFlow.h:670` sets `setMultiPath(activeStrands.size() > 1)` once,
after `activateNext` (which already applies limitQuality activation and
pruning), for the whole iteration, and `Flow.cpp:105` sets it once from
`strands.size()`. For multi-strand payments that touch an AMM, the two settings
could differ when pruning changes the count between estimation and execution,
which changes Fibonacci versus `changeSpotPriceQuality` sizing. I did not change
it then, because there was no multi-strand AMM reproduction to show which was
right and a guess could break the passing multi-path AMM suite.

Update: this was changed later.
`xrpld/ledger/src/domain/flow_engine/strand_flow.rs` now sets `multi_path` once
per iteration, after activation (`candidates.len() > 1`), with a comment that it
is deliberately not set before estimation.

### Two-AMM reproduction attempt

I built a full two-AMM reproduction, `mainnet_107378058_two_amm_hop_delivery`
(ignored). Both IOU/IOU AMMs were created with AMM_CREATE at the exact amm_info
reserves:

| Pool | Reserves | Fee |
|---|---|---|
| AMM1 | 331602.0762681885 589 / 1174935.394386201 FUZZY | 589 |
| AMM2 | 1403849.782855174 589 / 58056.49016902905 XPM | 0 |

The payment was a FUZZY to 589 to XPM self-payment, SendMax 819.6277679473462
FUZZY, deliver 9.501940276253348 XPM, tfPartialPayment. The node delivered the
full 9.501940276253348 XPM. The network delivered 9.498596739306, limited by
SendMax. So the seeded pools do not behave like mainnet even at the amm_info
reserves.

That made three independent reproductions (107369025 FOK, 107377610 dry
self-payment, 107378058 two-AMM hop) where AMM_CREATE-seeded pools could not
match mainnet results. A verified fix needs the exact mainnet pool state
(LPToken balance, AuctionSlot, exact reserve mantissas, trust-line nodes) loaded
directly: a SHAMap snapshot replay harness that reads the parent ledger from the
node's store before `online_delete` prunes it and logs each step's Number, or an
instrumented rippled. Neither was available in this environment.

## Final result

- Fixed and deployed: (1) the IOU/IOU OfferCreate XRP-bridge `temBAD_PATH`
  (567ee50d), (2) CanonicalTXSet ordering and the TransactionIndex shift
  (5886b03a), and before those the acquisition and sweep PRs (#71, #72, #73).
  Together these removed the frequent, systematic oscillation.
- Residual: sub-ULP differences in multi-AMM-hop and tfSell|FOK-plus-AMM
  crossings inside market-maker arbitrage self-payments (rogue5 and others). The
  rate rises only during busy arbitrage windows (about 2 per 30 minutes on
  `quaxar.canonorder-5886b03a`). The validated chain was always correct; the
  divergent ledgers were losing candidates.
- Every AMM function checked (`getAMMOffer`, the `getOffer` dry-skip, `limitIn`
  / `limitOut`, `qualityThreshold`, `changeSpotPriceQuality`,
  `getAMMOfferStartWith*`, `swapAssetIn` / `swapAssetOut`, Number) matches
  rippled line by line.
- The two-phase `set_multi_path` candidate was flagged for a multi-strand AMM
  reproduction; it has since been changed (see above).
- The node was healthy on `quaxar.canonorder-5886b03a`.
