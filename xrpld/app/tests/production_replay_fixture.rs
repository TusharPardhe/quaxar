//! TEST ONLY: immutable production-path replay fixture gate.
//!
//! This integration test is deliberately ignored. It must never read or write
//! the running node's node store. Fixture capture/load tooling supplies an immutable
//! parent snapshot and canonical child payload under a separate directory.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use basics::{base_uint::Uint256, sha_map_hash::SHAMapHash, string_utilities::str_unhex};
use ledger::{Fees, Ledger};
use protocol::{LedgerHeader, Rules, STTx, SerialIter, Serializer};
use shamap::{
    item::SHAMapItem,
    mutation::MutableTree,
    sync::{SHAMapType, SyncState, SyncTree},
    tree_node::SHAMapNodeType,
};

const LIVE_NODE_STATE_COMPONENT: &str = "state/mainnet-probe";
const MAX_FIXTURE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_REPLAY_SECONDS: u64 = 120;

struct ReplayManifest {
    version: u32,
    parent_seq: u32,
    parent_hash: String,
    child_seq: u32,
    child_hash: String,
    transaction_hash: String,
    account_hash: String,
    max_fixture_bytes: u64,
    max_replay_seconds: u64,
}

impl ReplayManifest {
    fn parse(bytes: &[u8]) -> Self {
        let value: serde_json::Value =
            serde_json::from_slice(bytes).expect("parse fixture manifest");
        let field = |name: &str| {
            value[name]
                .as_str()
                .unwrap_or_else(|| panic!("missing string field {name}"))
                .to_owned()
        };
        let number = |name: &str| {
            value[name]
                .as_u64()
                .unwrap_or_else(|| panic!("missing integer field {name}"))
        };
        Self {
            version: number("version") as u32,
            parent_seq: number("parent_seq") as u32,
            parent_hash: field("parent_hash"),
            child_seq: number("child_seq") as u32,
            child_hash: field("child_hash"),
            transaction_hash: field("transaction_hash"),
            account_hash: field("account_hash"),
            max_fixture_bytes: number("max_fixture_bytes"),
            max_replay_seconds: number("max_replay_seconds"),
        }
    }
}

fn fixture_size(path: &Path) -> u64 {
    fs::read_dir(path)
        .expect("fixture directory must be readable")
        .filter_map(Result::ok)
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                fixture_size(&path)
            } else {
                entry.metadata().expect("fixture entry metadata").len()
            }
        })
        .sum()
}

#[test]
#[ignore = "TEST ONLY: requires an explicitly captured immutable parent snapshot"]
fn production_replay_fixture_is_isolated_and_bounded() {
    let root = PathBuf::from(
        std::env::var("QUAXAR_PRODUCTION_REPLAY_FIXTURE")
            .expect("set QUAXAR_PRODUCTION_REPLAY_FIXTURE to an immutable fixture directory"),
    );
    let rendered = root.to_string_lossy();
    assert!(
        !rendered.contains(LIVE_NODE_STATE_COMPONENT),
        "TEST ONLY fixture must not point at the running node state directory"
    );

    let manifest = ReplayManifest::parse(
        &fs::read(root.join("manifest.json")).expect("read fixture manifest"),
    );
    assert_eq!(manifest.version, 1, "unsupported fixture version");
    assert_eq!(manifest.child_seq, manifest.parent_seq + 1);
    for hash in [
        &manifest.parent_hash,
        &manifest.child_hash,
        &manifest.transaction_hash,
        &manifest.account_hash,
    ] {
        assert_eq!(hash.len(), 64, "fixture hashes must be 256-bit hex");
    }
    assert!(
        root.join("parent.snapshot").is_file(),
        "missing parent snapshot"
    );
    assert!(
        root.join("child.json").is_file(),
        "missing canonical child payload"
    );

    let bytes = fixture_size(&root);
    assert!(bytes <= MAX_FIXTURE_BYTES);
    assert!(bytes <= manifest.max_fixture_bytes);
    assert!(manifest.max_replay_seconds <= MAX_REPLAY_SECONDS);

    // The actual replay is intentionally enabled only after the capture tool
    // materializes a full parent snapshot. Keeping this gate separate ensures
    // no production code path can accidentally use live node-store state.
    let _bounded_budget = Duration::from_secs(manifest.max_replay_seconds);
}

fn json_u64(value: &serde_json::Value, field: &str) -> u64 {
    value[field]
        .as_u64()
        .or_else(|| value[field].as_str().and_then(|value| value.parse().ok()))
        .unwrap_or_else(|| panic!("missing integer field {field}"))
}

fn json_hash(value: &serde_json::Value, field: &str) -> Uint256 {
    Uint256::from_hex(value[field].as_str().expect("hash string"))
        .unwrap_or_else(|_| panic!("invalid 256-bit field {field}"))
}

/// Replays a canonical multi-transaction close over captured parent SLEs.
/// Sparse fixtures can expose metadata mismatches for their supplied view but
/// cannot reproduce the untouched branches of the canonical state SHAMap.
/// A fixture directory may instead provide a full parent snapshot in ordered
/// JSONL shards and set `full_parent_state`; that mode verifies both parent and
/// child state roots as well as every serialized transaction metadata blob.
#[test]
#[ignore = "TEST ONLY: requires QUAXAR_SPARSE_REPLAY_JSONL"]
fn sparse_production_close_matches_every_canonical_metadata_blob() {
    run_sparse_replay(PathBuf::from(
        std::env::var("QUAXAR_SPARSE_REPLAY_JSONL")
            .expect("set QUAXAR_SPARSE_REPLAY_JSONL to a captured fixture"),
    ));
}

/// Mainnet fork at 108635597 (2026-11-28) and six earlier ledgers: inner
/// Batch NFTokenMint transactions signed through a Delegate. The delegate
/// pays the fee, which is zero for an inner transaction, so rippled's
/// `Transactor::payFee` returns before writing it. quaxar wrote the delegate
/// AccountRoot back unchanged; owner threading for the minted offer's
/// Destination (the same account) then emitted a ModifiedNode with
/// FinalFields where rippled has a thread-only node.
#[test]
fn mainnet_108635597_batch_delegate_zero_fee_payer_is_not_modified() {
    run_sparse_replay(Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/sparse_replay/mainnet_108635597_batch_delegate_zero_fee_payer.jsonl",
    ));
}

/// Testnet fork at 21427256 (2026-10-10): an ALL_OR_NOTHING Batch whose last
/// inner AccountDelete removes 8 Tickets. Quaxar's ticket deleter left
/// `sfTicketCount` on the account and dropped empty owner-directory roots,
/// so the DeletedNode metadata and state diverged from rippled
/// `Transactor::ticketDelete`. Captured with scripts/capture_sparse_replay.py.
#[test]
fn testnet_21427256_batch_account_delete_matches_network() {
    run_sparse_replay(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21427256_batch_account_delete.jsonl"),
    );
}

/// Testnet fork at 21534114 (2026-10-14): a FillOrKill OfferCreate (tx index
/// 44, tecKILLED) consumed a partially funded XRP offer to zero in its first
/// liquidity pass. On the next pass rippled's OfferStream compares the owner's
/// funds with the strand's `afView` (the flow sandbox including the first
/// pass), finds them equal, and permanently removes the offer; the killed
/// transaction then deletes it. quaxar compared against the transaction's
/// pristine view, kept the offer, and forked.
#[test]
fn testnet_21534114_fill_or_kill_removes_offer_unfunded_by_earlier_pass() {
    run_sparse_replay(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21534114_fok_unfunded_offer.jsonl"),
    );
}

/// Testnet fork at 21540882 (2026-10-14): a tfSell|tfImmediateOrCancel
/// OfferCreate (tx index 8) sold RLUSD across nine liquidity passes. rippled
/// records every trust-line transfer in the PaymentSandbox deferred-credit
/// table and `accountHolds` bounds the taker's spendable balance by
/// `origBalance - sum(debits)`; on the last pass that is 446.436933219075,
/// 5e-13 below the line balance. quaxar recorded no IOU deferred credits,
/// spent the full line balance, and left the issuer-owned offer one ulp
/// smaller.
#[test]
fn testnet_21540882_spendable_balance_uses_deferred_debits() {
    run_sparse_replay(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21540882_deferred_credit_balance.jsonl"),
    );
}

/// Testnet fork at 21558891 (2026-10-15): a CheckCash with DeliverMin where
/// the casher is the PCH issuer (tx index 9). Before fixCleanup3_4_0 rippled
/// waives the high limit of the check writer's line to the issuer, so flow
/// redeems the writer's 1 PCH and then issues 5 more of the writer's own IOU,
/// delivering the full 6 PCH SendMax. quaxar applied no waiver for an issuer
/// casher, delivered 1 PCH and forked.
#[test]
fn testnet_21558891_issuer_cashing_check_waives_limit_before_fix_cleanup_3_4_0() {
    run_sparse_replay(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21558891_issuer_cashes_check.jsonl"),
    );
}

/// Testnet fork at 21568551 (2026-10-16 02:25 UTC): same 19 transactions
/// and close time, different metadata hash. Captured with
/// scripts/capture_sparse_replay.py.
#[test]
fn sparse_testnet_21568551_fork_matches_network_metadata() {
    run_sparse_replay(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21568551_fork.jsonl"),
    );
}

/// Testnet fork at 21588856 (2026-10-16 21:24 UTC). OfferCreate 7B25D6F0 (IOC,
/// sells AUROOS, which carries a transfer fee, for XRP) crosses a CLOB offer,
/// then a single-path AMM. Since fixAMMv1_1 was retired, rippled always
/// composes the incoming transfer rate into the single-path AMM quality
/// function, for offer crossing too, so limitOut sizes the second AMM pass
/// to 59647682 drops. quaxar dropped the rate for offer crossing and took
/// 62212738, failed the pass and forked.
#[test]
fn sparse_testnet_21588856_amm_transfer_rate_matches_network_metadata() {
    run_sparse_replay(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21588856_amm_transfer_rate.jsonl"),
    );
}

/// Testnet fork at 21592544 (2026-10-17 00:50 UTC): another IOC IOU-selling
/// crossing through CLOB offers and a single-path AMM, fixed by the same
/// transfer-rate rule as 21588856.
#[test]
fn sparse_testnet_21592544_amm_transfer_rate_matches_network_metadata() {
    run_sparse_replay(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21592544_amm_transfer_rate.jsonl"),
    );
}

/// Testnet fork at 21598425 (2026-10-17 06:18 UTC): CheckCash with
/// DeliverMin by the IOU issuer. rippled's finishFlow re-tags the delivered
/// total with the requested asset (DeliverMin names the casher as issuer);
/// quaxar kept the last step's issuer (the check writer) in DeliveredAmount.
#[test]
fn sparse_testnet_21598425_checkcash_delivered_issuer_matches_network_metadata() {
    run_sparse_replay(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21598425_checkcash_delivered_issuer.jsonl"),
    );
}

/// Testnet forks 21603107, 21603465, 21603899, 21604683 (2026-10-17). IOC
/// crossings of RLUSD offers owned by the RLUSD issuer, which charges a
/// 0.39% transfer fee. rippled treats an issuer-owned IOU offer as funded at
/// ownerGives (TOffer::isFunded), so the offer is consumed in full; quaxar
/// limited it by its TakerGets and left the fee fraction behind.
#[test]
fn sparse_testnet_21604683_issuer_owned_offer_matches_network_metadata() {
    run_sparse_replay(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21604683_issuer_owned_offer.jsonl"),
    );
}

/// Testnet fork at 21632948 (2026-10-18): IOU EscrowCreate of 1 USD from a
/// holder with a 1e16 balance. rippled's escrowLockPreclaimHelper rejects it
/// with canAdd (precision) as tecPRECISION_LOSS; quaxar only checked
/// overflow, passed preclaim and failed later with tecNO_PERMISSION.
#[test]
fn sparse_testnet_21632948_escrow_iou_precision_matches_network_metadata() {
    run_sparse_replay(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21632948_escrow_iou_precision.jsonl"),
    );
}

/// Mainnet fork at 107858924 (2026-10-23): IOU EscrowFinish submitted by the
/// escrow's destination into an existing trust line with limit 0. rippled's
/// `createAsset = destID == accountID_` skips the line-limit check; quaxar
/// skipped it only when it had just created the line and returned
/// tecLIMIT_EXCEEDED. Trimmed to the one transaction (TransactionIndex 0).
#[test]
fn sparse_mainnet_107858924_escrow_finish_destination_skips_line_limit() {
    run_sparse_replay(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/sparse_replay/mainnet_107858924_escrow_finish_destination_limit.jsonl",
    ));
}

/// Mainnet fork at 108184801 (2026-11-08): AMMWithdraw FF64E0E7... where
/// the account is the issuer of one pool asset (Xru) and withdraws both
/// sides. rippled's `sufficientReserve` treats the asset as missing when
/// `keylet::trustLine(account, issue)` does not exist, with no issuer
/// exception; the issuer has no line to itself, so it is reserve-checked and
/// fails tecINSUFFICIENT_RESERVE (2,505,412 drops < 2,600,000). quaxar skipped
/// the check for the issuer and succeeded. Trimmed to the one transaction
/// (TransactionIndex 0) from the state just before it.
#[test]
fn sparse_mainnet_108184801_amm_withdraw_issuer_is_reserve_checked() {
    run_sparse_replay(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/sparse_replay/mainnet_108184801_amm_withdraw_issuer_reserve.jsonl",
    ));
}

/// Mainnet fork at 108328631 (2026-11-14): a Batch's inner self-payment
/// (7EFCDA7C...) routes BTC -> xOracleGG -> XRP through the near-empty AMM
/// rGKeSkN5 (2 drops after its first slice) and a 0.001 CLOB offer. rippled
/// `changeSpotPriceQuality` rounds takerGets down to 0 drops, returns that
/// zero-output offer (quality rate 0 passes the target check) and
/// `AMMLiquidity::getOffer` drops it, so the next slice goes to the CLOB
/// offer. quaxar treated the zero swap as an error, fell back to `maxOffer`
/// and took a last drop from the AMM. Trimmed to the Batch and its two inner
/// transactions from the state just before the Batch.
#[test]
fn sparse_mainnet_108328631_amm_zero_output_offer_is_not_replaced_by_max_offer() {
    run_sparse_replay(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/sparse_replay/mainnet_108328631_batch_amm_zero_output_spot_price_offer.jsonl",
    ));
}

/// Mainnet fork at 108321532 (2026-11-14), same route, starting from a pool
/// of 7.6e-14 xOracleGG / 3,813,138 drops. The spot-price quadratic loses the
/// `I*O/q` term to cancellation and proposes the whole pool; rippled
/// `swapAssetOut` prices an output that empties the pool at `toMaxAmount`,
/// so the quality check fails and `reduceOffer` retries 0.01% smaller.
/// quaxar returned no offer, fell back to `maxOffer` (99% of the pool) and
/// split the AMM input differently by 2.15e-11 xOracleGG (also 108321579).
#[test]
fn sparse_mainnet_108321532_amm_offer_that_drains_pool_is_reduced() {
    run_sparse_replay(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/sparse_replay/mainnet_108321532_batch_amm_drained_pool_spot_price_offer.jsonl",
    ));
}

/// Mainnet fork at 108127746 (2026-11-05): an all-or-nothing Batch
/// (D8C5350D...) sets a 1e96 ETH trust line, then self-pays 1e96 ETH with
/// SendMax 883 drops through CHROOPS and PLX. ETH's issuer charges 0.3%, so
/// the last DirectStep needs 1e96 * 1.003 ETH, past the IOU range. rippled's
/// mulRatio throws, RippleCalc returns tecINTERNAL and the Batch fails, so no
/// inner transaction is included. quaxar's mul_ratio swallowed the overflow,
/// rounded the zero up to 1e-81, and 1 drop bought 1e96 ETH: three extra inner
/// transactions entered the ledger. Trimmed to the Batch (TransactionIndex 0)
/// from the state just before it.
#[test]
fn sparse_mainnet_108127746_direct_step_overflow_fails_the_batch() {
    run_sparse_replay(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/sparse_replay/mainnet_108127746_batch_direct_step_overflow.jsonl",
    ));
}

/// Mainnet fork at 108115745 (2026-11-04), the first after fixCleanup3_4_0
/// was enabled: EscrowFinish 6653DA5D... finishes a 100 XRP escrow whose
/// owner is also its destination. With fixCleanup3_4_0 the owner count is
/// decremented before the XRP credit (recycleReserve). In rippled the owner
/// and destination are the same peeked SLE, so the credit keeps the
/// decrement; quaxar credited a stale copy of the destination and wrote
/// OwnerCount back to 2. Trimmed to the one transaction (TransactionIndex 0).
#[test]
fn sparse_mainnet_108115745_escrow_finish_self_escrow_keeps_recycled_owner_count() {
    run_sparse_replay(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/sparse_replay/mainnet_108115745_escrow_finish_self_recycle_reserve.jsonl",
    ));
}

/// Mainnet fork at 108108176 (2026-11-04): NFTokenAcceptOffer 3D751F3F...
/// pays a buy offer of 808.019389960004 SOLO; the issuer charges a 0.01%
/// transfer rate. rippled's accountSend computes the sender's cost as
/// `multiply(amount, transferRate)`, rounded to nearest (808.100191899).
/// quaxar rounded it up (mulRatio roundUp, as in the payment engine's
/// DirectStep) and debited 808.1001918990001. Trimmed to the one
/// transaction (TransactionIndex 0) from the state just before it.
#[test]
fn sparse_mainnet_108108176_account_send_transfer_fee_rounds_to_nearest() {
    run_sparse_replay(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/sparse_replay/mainnet_108108176_nft_accept_iou_transfer_fee.jsonl",
    ));
}

/// Mainnet fork at 108071418 (2026-11-02): an all-or-nothing Batch whose
/// second inner Payment (E04EE641..., XZBCN to XRP to self, two strands) runs
/// while the XRP/XPR AMM holds only 1014 drops. The multi-path Fibonacci slice
/// from that pool rounds to zero output. rippled's AMMLiquidity::getOffer
/// returns an AMM offer only when both amounts are positive; quaxar returned
/// the zero offer, whose rate-0 quality ranks best, so the dead XPR strand sat
/// first and dropped out on its first pass. The payment then switched to a
/// single path one pass early and delivered 68337 drops instead of 68334.
/// Trimmed to the Batch and its two inner transactions (TransactionIndex 0..2),
/// starting from the state just before the Batch.
#[test]
fn sparse_mainnet_108071418_batch_amm_zero_fib_offer_is_not_liquidity() {
    run_sparse_replay(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/sparse_replay/mainnet_108071418_batch_amm_zero_fib_offer.jsonl",
    ));
}

/// Mainnet fork at 108066553 (2026-11-02): single-asset AMMDeposit
/// (tfSingleAsset, 555501.0345044557 LUMOS). The deposit counterpart of
/// 108014599: adjustAssetInByTokens computes `amount - (assetAdj - amount)`
/// as two STAmount subtractions, and quaxar's Number expression
/// `2 * amount - assetAdj` minted LP tokens one unit off. Trimmed to the one
/// transaction (TransactionIndex 0).
#[test]
fn sparse_mainnet_108066553_amm_single_deposit_subtracts_in_two_steps() {
    run_sparse_replay(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/sparse_replay/mainnet_108066553_amm_single_deposit_adjusted_amount.jsonl",
    ));
}

/// Mainnet fork at 108014599 (2026-10-31): single-asset AMMWithdraw
/// (tfSingleAsset, 9814699.872277027 MILK). adjustAssetOutByTokens computes
/// `amount - (assetAdj - amount)` as two STAmount subtractions; quaxar used
/// the Number expression `2 * amount - assetAdj`, which rounds `2 * amount`
/// to 16 digits first, so the LP tokens burned came out one unit off.
/// Trimmed to the one transaction (TransactionIndex 0).
#[test]
fn sparse_mainnet_108014599_amm_single_withdraw_subtracts_in_two_steps() {
    run_sparse_replay(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/sparse_replay/mainnet_108014599_amm_single_withdraw_adjusted_amount.jsonl",
    ));
}

/// Mainnet fork at 107998578 (2026-10-30): an all-or-nothing Batch whose
/// inner Payment 8026A065... sells GALAXY for XRP to its own account with
/// Amount = 10^17 drops. The XRP endpoint's reverse probe credits the virtual
/// kMaxNative to that account, so its sandbox balance exceeds the network
/// maximum; the next leg then debits the same account. rippled's accountSend
/// reads and writes native balances with the unchecked int64 constructor;
/// quaxar re-canonicalized the stored balance, threw, and recorded
/// tecINTERNAL, dropping the whole Batch. Trimmed to the Batch and its two
/// inner transactions (TransactionIndex 0..2).
#[test]
fn sparse_mainnet_107998578_batch_self_payment_survives_virtual_xrp_credit() {
    run_sparse_replay(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
        "tests/fixtures/sparse_replay/mainnet_107998578_batch_self_payment_virtual_xrp_credit.jsonl",
    ));
}

/// Testnet fork at 21633206 (2026-10-18): AMMDeposit by LPTokenOut far
/// beyond the depositor's IOU balances. rippled's AMMDeposit::deposit checks
/// accountFunds before each send (tecUNFUNDED_AMM); quaxar only checked XRP,
/// so the IOU deposit succeeded with a negative balance.
#[test]
fn sparse_testnet_21633206_amm_deposit_unfunded_matches_network_metadata() {
    run_sparse_replay(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21633206_amm_deposit_unfunded.jsonl"),
    );
}

/// Testnet fork at 21633429 (2026-10-18): withdraw-all by the issuer LP whose
/// LPToken line exceeds the AMM's LPTokenBalance by rounding while another
/// LP's empty LPToken line remains. rippled returns tecINTERNAL ("unexpected
/// LP tokens"); quaxar lacked that guard and returned tecAMM_BALANCE.
#[test]
fn sparse_testnet_21633429_amm_withdraw_lp_excess_matches_network_metadata() {
    run_sparse_replay(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21633429_amm_withdraw_lp_excess.jsonl"),
    );
}

/// Testnet fork at 21636525 (2026-10-18): same AMMWithdraw case as 21633429
/// on a pool with a 0.5% trading fee.
#[test]
fn sparse_testnet_21636525_amm_withdraw_lp_excess_matches_network_metadata() {
    run_sparse_replay(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21636525_amm_withdraw_lp_excess.jsonl"),
    );
}

/// Testnet fork at 21660851 (2026-10-19): AccountDelete by the delegatee of
/// a Delegate entry. quaxar removed the entry from the deleted account's
/// directory instead of the delegator's and returned tefBAD_LEDGER.
#[test]
fn sparse_testnet_21660851_account_delete_delegatee_matches_network_metadata() {
    run_sparse_replay(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21660851_account_delete_delegatee.jsonl"),
    );
}

/// Testnet fork at 21661277 (2026-10-19): equal AMMWithdraw from a pool with
/// a 1e90 side. rippled computes the fraction as an STAmount quotient
/// (16 digits); quaxar used a Number quotient and withdrew 1e-13 too much.
#[test]
fn sparse_testnet_21661277_amm_withdraw_frac_precision_matches_network_metadata() {
    run_sparse_replay(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21661277_amm_withdraw_frac_precision.jsonl"),
    );
}

/// Testnet fork at 21661304 (2026-10-19): same AMMWithdraw fraction case.
#[test]
fn sparse_testnet_21661304_amm_withdraw_frac_precision_matches_network_metadata() {
    run_sparse_replay(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21661304_amm_withdraw_frac_precision.jsonl"),
    );
}

/// With `QUAXAR_REPLAY_TRACE` set (an env-filter directive such as
/// `lcl_audit=debug,ledger=warn`), print the close loop's per-transaction
/// results to stderr, to see why a transaction was retried or rejected.
fn init_replay_trace() {
    if let Ok(filter) = std::env::var("QUAXAR_REPLAY_TRACE") {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_writer(std::io::stderr)
            .try_init();
    }
}

fn run_sparse_replay(path: PathBuf) {
    init_replay_trace();
    let rendered = path.to_string_lossy();
    assert!(
        !rendered.contains(LIVE_NODE_STATE_COMPONENT),
        "sparse replay fixture must not reference live node state"
    );
    let fixture_bytes = if path.is_dir() {
        fixture_size(&path)
    } else {
        fs::metadata(&path)
            .expect("stat sparse replay fixture")
            .len()
    };
    assert!(
        fixture_bytes <= MAX_FIXTURE_BYTES,
        "sparse replay fixture exceeds the test-only size cap"
    );
    let (manifest, lines): (
        serde_json::Value,
        Box<dyn Iterator<Item = std::io::Result<String>>>,
    ) = if path.is_dir() {
        let manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(path.join("manifest.json")).expect("read replay manifest"),
        )
        .expect("parse replay manifest");
        let mut state_paths = fs::read_dir(&path)
            .expect("read replay fixture directory")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|entry| entry.extension().is_some_and(|ext| ext == "jsonl"))
            .collect::<Vec<_>>();
        state_paths.sort();
        assert!(
            !state_paths.is_empty(),
            "fixture directory has no parent SLE shards"
        );
        let rows = state_paths.into_iter().flat_map(|state_path| {
            BufReader::new(fs::File::open(state_path).expect("open parent SLE shard")).lines()
        });
        (manifest, Box::new(rows))
    } else {
        let file = fs::File::open(&path).expect("open sparse replay fixture");
        let mut lines = BufReader::new(file).lines();
        let manifest: serde_json::Value = serde_json::from_str(
            &lines
                .next()
                .expect("manifest row")
                .expect("read manifest row"),
        )
        .expect("parse manifest row");
        (manifest, Box::new(lines))
    };
    assert_eq!(manifest["kind"], "manifest");
    let full_parent_state = manifest["full_parent_state"].as_bool() == Some(true);

    let parent_json = &manifest["parent"];
    let parent_seq = json_u64(parent_json, "ledger_index") as u32;
    let mut state = MutableTree::new(parent_seq);
    for line in lines {
        let row: serde_json::Value =
            serde_json::from_str(&line.expect("read SLE row")).expect("parse SLE row");
        assert_eq!(row["kind"], "sle");
        let key = json_hash(&row, "index");
        let bytes =
            str_unhex(row["data"].as_str().expect("serialized SLE")).expect("valid serialized SLE");
        state
            .add_item(SHAMapNodeType::AccountState, SHAMapItem::new(key, bytes))
            .expect("unique sparse SLE");
    }
    let mut state_map = SyncTree::from_root_with_type(
        state.root(),
        SHAMapType::State,
        false,
        parent_seq,
        SyncState::Modifying,
    );
    if full_parent_state {
        assert_eq!(
            state_map.hash().as_uint256(),
            &json_hash(parent_json, "account_hash"),
            "captured SLEs must reconstruct the exact canonical parent state root"
        );
    }
    let tx_map = SyncTree::new_with_type(SHAMapType::Transaction, false, parent_seq);
    let header = LedgerHeader {
        seq: parent_seq,
        drops: json_u64(parent_json, "total_coins"),
        hash: SHAMapHash::new(json_hash(parent_json, "ledger_hash")),
        parent_hash: SHAMapHash::new(json_hash(parent_json, "parent_hash")),
        tx_hash: SHAMapHash::new(json_hash(parent_json, "transaction_hash")),
        account_hash: SHAMapHash::new(json_hash(parent_json, "account_hash")),
        parent_close_time: json_u64(parent_json, "parent_close_time") as u32,
        close_time: json_u64(parent_json, "close_time") as u32,
        close_time_resolution: json_u64(parent_json, "close_time_resolution") as u8,
        close_flags: json_u64(parent_json, "close_flags") as u8,
        validated: true,
        accepted: true,
    };
    let mut parent = Ledger::from_maps(header, state_map, tx_map);
    parent.set_fees(Fees {
        base: json_u64(&manifest["fees"], "base"),
        reserve: json_u64(&manifest["fees"], "reserve"),
        increment: json_u64(&manifest["fees"], "increment"),
    });
    parent.set_rules(Rules::new(
        manifest["enabled_amendments"]
            .as_array()
            .expect("enabled amendments")
            .iter()
            .map(|value| Uint256::from_hex(value.as_str().expect("amendment ID")).unwrap()),
    ));

    let transactions = manifest["transactions"].as_array().expect("transactions");
    let txs = transactions
        .iter()
        .map(|row| {
            let bytes = str_unhex(row["tx_hex"].as_str().expect("transaction blob"))
                .expect("valid transaction blob");
            Arc::new(STTx::from_serial_iter(&mut SerialIter::new(&bytes)))
        })
        .collect::<Vec<_>>();
    let child = &manifest["child"];
    let root = app::state::application_root::ApplicationRoot::with_options(
        app::state::application_root::ApplicationRootOptions {
            io_threads: 0,
            job_queue_threads: 1,
            network_id: json_u64(&manifest, "network_id") as u32,
            ..Default::default()
        },
    )
    .expect("sparse replay application");
    root.on_closed_ledger(Arc::new(parent));
    root.accept_ledger_with_txns(
        json_u64(child, "ledger_index") as u32,
        json_u64(child, "close_time") as u32,
        json_u64(child, "close_time_resolution") as u8,
        json_u64(child, "close_flags") == 0,
        json_u64(&manifest["fees"], "base"),
        txs,
    )
    .expect("replay canonical close");
    let built = root.closed_ledger().expect("built child");

    for expected in transactions {
        let tx_id = json_hash(expected, "hash");
        let (_, mut meta) = built
            .tx_read(tx_id)
            .expect("read transaction map")
            .unwrap_or_else(|| panic!("transaction {tx_id} was not accepted"));
        let mut bytes = Serializer::default();
        let result = meta.get_result_ter();
        let index = meta.get_index();
        meta.add_raw(&mut bytes, result, index);
        let actual = basics::str_hex::str_hex(bytes.data());
        assert_eq!(
            actual,
            expected["metadata_hex"]
                .as_str()
                .expect("canonical metadata"),
            "serialized metadata mismatch for transaction {tx_id} at index {index}"
        );
    }
    assert_eq!(
        *built.header().tx_hash.as_uint256(),
        json_hash(child, "transaction_hash"),
        "canonical transaction/metadata SHAMap root"
    );
    if full_parent_state {
        assert_eq!(
            *built.header().account_hash.as_uint256(),
            json_hash(child, "account_hash"),
            "canonical post-execution state SHAMap root"
        );
    }
}

/// Testnet fork at 21714828 (2026-10-21): an auto-bridged OfferCreate crosses
/// the taker's own offer reached straight from its DirectStepI. rippled's
/// BookOfferCrossingStep::getOfrInRate waives the issuer transfer fee for
/// that offer; quaxar charged it and moved the taker's LNK line.
#[test]
fn sparse_testnet_21714828_own_offer_transfer_rate_matches_network_metadata() {
    run_sparse_replay(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21714828_own_offer_transfer_rate.jsonl"),
    );
}

/// Testnet fork at 21710926 (2026-10-21): same own-offer transfer-rate waiver.
#[test]
fn sparse_testnet_21710926_own_offer_transfer_rate_matches_network_metadata() {
    run_sparse_replay(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/sparse_replay/testnet_21710926_own_offer_transfer_rate.jsonl"),
    );
}
