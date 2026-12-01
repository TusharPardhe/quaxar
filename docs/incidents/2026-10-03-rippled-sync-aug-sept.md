# rippled sync audit, August and September 2026

Branch: `sync/rippled-aug-sept-2026`. rippled ref: develop @ a9027bb997
(2026-10-02).

I checked each consensus-relevant upstream commit one at a time and ported the
ones quaxar was missing. All 90 commits were audited.

Status labels used below:

| Label | Meaning |
|---|---|
| PRESENT | Already in quaxar |
| MISSING | Ported on this branch |
| NA-feature | Amendment or feature quaxar does not implement; out of scope |
| NA-noncore | RPC, peer metric or C++ detail with no consensus effect |

## Verified before this branch

An earlier audit had already checked these:

- #7429 MPT STIssue endianness: PRESENT.
- #7430 AMM auction slot zero-cost: PRESENT.
- #7704 AMM zero clawback MPT rounding: PRESENT.
- #7940 verifyProofPath inner-at-leaf: PRESENT.
- #7941 selectBranch depth clamp: PRESENT.
- #7942 traversal node id from descended branch: PRESENT.
- STPathElement hardened hash: PARTIAL (DoS hardening, non-consensus).
- #8c594c7 CheckCash issuer limit-waiver skip: MISSING (to implement).

## First batch (#1 to #17)

- #1 8461ded, cap untrusted manifests per message: PRESENT
  (`overlay_impl.rs:619-666`, `max_untrusted_manifests` and the "too many
  untrusted manifests" check).
- #5 54cfdda, larger manifest size cap and relay fix: PRESENT
  (`max_manifests_message_size` and "oversized manifest batch").
- #2 97f35add, null check on account object reads: NA-noncore (AccountObjects
  RPC robustness).
- #4 b8451ff, JSON iterators `value_type`: skipped, C++ only.
- #7913 abf5511, sign-check wording in lending messages: skipped, wording only.
- #37 c5dc408, remove `explicit` from hash constructors: skipped, C++ only.
- #11 b19c3c6 (#7971), zero keylet check in credential: PRESENT
  (`credential_helpers.rs:223,437`, `fix_cleanup_3_4_0 && h.is_zero` returns
  `TEC_INTERNAL`).

Two items were reclassified after a closer look:

- #7796 636d2d4, AMMClawback IgnoreReserve: PRESENT.
  `amm_clawback_ignores_recipient_reserve` (`transactor_dispatcher.rs:410`)
  together with the reserve bypass in `amm_prepare_withdraw_holding` (when
  `clawback_issuer` is present and fixCleanup3_4_0 is on) is the equivalent of
  `ReserveHandling::IgnoreReserve`. The first audit missed it because it
  searched for the literal string "IgnoreReserve".
- c8e767 PaymentBurn cross-zero reject (fixCleanup3_4_0): ported. A granular
  PaymentBurn now requires `dstAmount <= held` (or `mayIssue`), so redeeming
  cannot cross zero into minting. The change is in the `payment.rs` facts and
  the `invoke_preclaim` builder.

## Ported on this branch

Nine missing changes were ported:

| # | rippled | Change |
|---|---|---|
| 1 | #8254 0219c01b | SponsorshipTransfer with zero `sfObjectID` returns `TEM_MALFORMED` (fixCleanup3_5_0) |
| 2 | 00eeb0a0 | `decode_vl_length_1` rejects a first byte above 192 (VL-prefix encoder/decoder parity) |
| 3 | #8111 f8fba079 | VaultClawback on a pseudo-holder returns `TEC_PSEUDO_ACCOUNT` (fixCleanup3_4_0) |
| 4 | c8e767af | PaymentBurn cross-zero reject (fixCleanup3_4_0) |
| 5 | 796f2f8f | Loan invariant allows a non-final zero-principal LoanPay |
| 6 | a18839d9 | MPT authorize-cap exception for LoanSet and VaultWithdraw (with test) |
| 7 | #8141 b3b38e44 | ValidVault fee-payer XRP delta for sponsored VaultWithdraw (with test) |
| 8 | 53628b70, eae0a354 | STPathElement seeded hardened dedup hash (non-consensus) |
| 9 | overlay | 6099940c TMGetLedger bound; 9aebb5eb TMTransactions cap; e302e4ee #8220 peer limit total; 7e82b066 #8309 queue tx to requesting peers; 54cfdda0 never truncate trusted manifests for relay. Each has a regression test. |

## Skipped

These were skipped on the owner's instruction to port only what has a meaningful
Rust equivalent:

- C++ only: b8451ff JSON iterator `value_type`; c5dc408 remove `explicit`;
  4f88195 assorted cleanup; ddbc5f1a IntrusivePointer leak; 0db7b766 protobuf
  DiscardUnknownFields (prost already discards unknown fields); abf5511 message
  wording.
- RPC handler robustness with no consensus effect, already
  `Option`/`Result`-safe in Rust: 97f35add account-object null; 798e889e oracle
  dedup; 4173f7e4 account_lines peer type; 639943 nft buy/sell flag; d43e5ac
  gateway_balances type; 1a4a40eb noripple_check; 8f4e9c25 CTID in ledger
  expanded txns; 04eca6d6 book_offers running-balance rounding.
- Telemetry: 768aef30 and 53246e5b cluster-traffic counting.
- Amendments or transaction types quaxar does not implement: d5bfe94f, 7f55dd39,
  8b1a2282 ConfidentialMPT key rotation and MirrorUpdate; 028783 SmartEscrow
  `.macro`; 646d2ce6 Cosign v1 TransactionProposalCreate. `feature.rs` registers
  these as unsupported.

## Already present

The remaining ~60 commits were already in quaxar, each confirmed with file:line
evidence in the batch A/B/C audit. They include SHAMap #7940/#7941/#7942, MPT
STIssue #7429, AMM #7430/#7704/#7373, the Vault and Lending consensus fixes
#7863/#8004/#8013/#8014/#8055/#8057/#8075/#8119/#8140/#8143/#8144/#8151/#8153/#8154,
credential #7971/#6827, escrow #8142, sig-prefixes #8162, calculateBaseFee
#3e4e56, simulate dry-run #ea6226, amendment registrations #8125/#8174/#8185 and
manifest caps #8461ded. #7977 (vault withdrawal destination checks) and #7796
(AMMClawback IgnoreReserve, reclassified above) are also present.

## Operating-mode churn fix

This was mode churn, not chain oscillation.

`server_info` `state_accounting` showed `full` with 54 transitions over about
11.7 hours of uptime. The node spent 98.8% of the time in `full`, and each dip
lasted 2 to 7 seconds. The journal showed repeated full, syncing, tracking, full
cycles with the reasons `coordinator-syncing` and `coordinator-connected`.

The validated LCL only ever moved forward, with no backward or competing-hash
movement, so consensus was fine. The problem was the acquisition phase state
machine. It had `(Full, TargetRequired) => Syncing` and `(Tracking,
PreferredLclDivergence)`. A plain `TargetRequired{reason=Consensus}`, emitted to
fetch the agreed next ledger, therefore demoted the whole service out of `full`
whenever that ledger had to come from peers.

rippled's NetworkOPs has no transition from omFULL to omSYNCING on acquisition.
`endConsensus` only raises the mode (CONNECTED or SYNCING to TRACKING to FULL).
The only ways down from FULL or TRACKING are `consensusViewChange` (to
CONNECTED), a proven preferred-LCL divergence, a blocked or stale state, or loss
of quorum or peers.

The fix, in `xrpld/acquisition/src/phase.rs`, makes a bare `TargetRequired`
phase-neutral for Full and Tracking; acquisition continues in the background.
`PreferredLclDivergence`, `ConsensusViewChange`, `BlockedWithNoTarget` and
quorum or peer loss still demote as before. Because the change is in the shared
transition function, it covers every place that emits the fact. The 250
acquisition unit tests and 7 operating_mode tests pass.
