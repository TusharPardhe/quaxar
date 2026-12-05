//! rippled 3.5.0 payment-engine and AMM changes gated on fixCleanup3_5_0
//! (sync group "flow"), applied through the full transaction pipeline
//! (preflight, preclaim, apply, invariants).

use std::sync::Arc;

use app::state::application_root::apply_simulated_transaction;
use basics::base_uint::Uint160;
use ledger::{ApplyView, ApplyViewImpl, Fees, Ledger, LedgerHeader, ReadView};
use protocol::{
    AccountID, ApplyFlags, Asset, Currency, IOUAmount, Issue, LedgerEntryType, STAmount, STIssue,
    STLedgerEntry, STObject, STPath, STPathElement, STPathSet, STTx, Ter, TxType, XRPAmount,
    get_field_by_symbol,
};
use shamap::mutation::MutableTree;
use shamap::sync::{SHAMapType, SyncState, SyncTree};

fn sf(name: &str) -> &'static protocol::SField {
    get_field_by_symbol(name)
}

const FEE: i64 = 200_000;
const TF_PARTIAL_PAYMENT: u32 = 0x0002_0000;
const TF_SETF_AUTH: u32 = 0x0001_0000;
const ASF_REQUIRE_AUTH: u32 = 2;
const ASF_DEFAULT_RIPPLE: u32 = 8;

pub(crate) fn xrp(drops: i64) -> STAmount {
    STAmount::from_xrp_amount(XRPAmount::from_drops(drops))
}

pub(crate) fn iou(issuer: AccountID, code: &str, mantissa: i64, exponent: i32) -> STAmount {
    STAmount::from_iou_amount(
        sf("sfAmount"),
        IOUAmount::from_parts(mantissa, exponent).expect("IOU amount"),
        Issue::new(protocol::currency_from_string(code), issuer),
    )
}

/// A minimal `test::jtx::Env`: one open view, accounts created directly,
/// every transaction through the production admission pipeline.
pub(crate) struct Env {
    pub view: ApplyViewImpl<Ledger>,
}

impl Env {
    pub fn new(features: &[&str]) -> Self {
        let header = LedgerHeader {
            seq: 10,
            drops: 100_000_000_000_000_000,
            close_time: 800_000_000,
            parent_close_time: 800_000_000,
            ..LedgerHeader::default()
        };
        let tree = MutableTree::new(1);
        let mut ledger = Ledger::from_maps(
            header,
            SyncTree::from_root_with_type(
                tree.root(),
                SHAMapType::State,
                false,
                1,
                SyncState::Immutable,
            ),
            SyncTree::new_with_type(SHAMapType::Transaction, false, 1),
        );
        ledger.set_fees(Fees {
            base: 10,
            reserve: 1_000_000,
            increment: FEE as u64,
        });
        ledger.set_rules(protocol::Rules::new(
            features.iter().map(|name| protocol::feature_id(name)),
        ));
        Self {
            view: ApplyViewImpl::new(Arc::new(ledger), ApplyFlags::NONE),
        }
    }

    pub fn fund(&mut self, account: AccountID, drops: i64) {
        let mut root = STLedgerEntry::from_type_and_key(
            LedgerEntryType::AccountRoot,
            protocol::account_keylet(Uint160::from_void(account.data())).key,
        );
        root.set_account_id(sf("sfAccount"), account);
        root.set_field_u32(sf("sfSequence"), 1);
        root.set_field_amount(sf("sfBalance"), xrp(drops));
        root.set_field_u32(sf("sfOwnerCount"), 0);
        root.set_field_u32(sf("sfFlags"), 0);
        self.view.insert(Arc::new(root)).expect("fund account");
    }

    fn sequence(&self, account: AccountID) -> u32 {
        self.root(account).get_field_u32(sf("sfSequence"))
    }

    pub fn root(&self, account: AccountID) -> Arc<STLedgerEntry> {
        self.view
            .read(protocol::account_keylet(Uint160::from_void(account.data())))
            .expect("read")
            .expect("account exists")
    }

    pub fn submit(
        &mut self,
        tx_type: TxType,
        account: AccountID,
        init: impl FnOnce(&mut STObject),
    ) -> Ter {
        let sequence = self.sequence(account);
        let tx = STTx::new(tx_type, |tx| {
            tx.set_account_id(sf("sfAccount"), account);
            tx.set_field_amount(sf("sfFee"), xrp(FEE));
            tx.set_field_u32(sf("sfSequence"), sequence);
            init(tx);
        });
        apply_simulated_transaction(&mut self.view, &tx).0
    }

    /// Like `submit`, but applies with ordinary (not dry-run) flags, so the
    /// tec cleanup of `Transactor::operator()` (tecKILLED offer removal) runs.
    pub fn submit_committed(
        &mut self,
        tx_type: TxType,
        account: AccountID,
        init: impl FnOnce(&mut STObject),
    ) -> Ter {
        let sequence = self.sequence(account);
        let tx = STTx::new(tx_type, |tx| {
            tx.set_account_id(sf("sfAccount"), account);
            tx.set_field_amount(sf("sfFee"), xrp(FEE));
            tx.set_field_u32(sf("sfSequence"), sequence);
            init(tx);
        });
        // DRY_RUN only to admit the unsigned transaction at preflight.
        let rules = self.view.rules();
        let preflight = app::state::application_root::transaction_preflight_ter_with_flags(
            &tx,
            &rules,
            ApplyFlags::DRY_RUN,
        );
        if preflight != Ter::TES_SUCCESS {
            return preflight;
        }
        if let Some(preclaim) = app::state::read_view_preclaim::run_read_view_preclaim(
            &self.view,
            &tx,
            tx_type,
            ApplyFlags::NONE,
        ) && preclaim != Ter::TES_SUCCESS
        {
            return preclaim;
        }
        app::state::application_root::apply_submit_transactor_shell(&mut self.view, &tx, tx_type)
    }

    pub fn ok(&mut self, tx_type: TxType, account: AccountID, init: impl FnOnce(&mut STObject)) {
        let ter = self.submit(tx_type, account, init);
        assert_eq!(ter, Ter::TES_SUCCESS, "{tx_type:?} by {account:?}");
    }

    pub fn account_set(&mut self, account: AccountID, set_flag: u32) {
        self.ok(TxType::ACCOUNT_SET, account, |tx| {
            tx.set_field_u32(sf("sfSetFlag"), set_flag);
        });
    }

    pub fn trust(&mut self, account: AccountID, limit: STAmount) {
        self.ok(TxType::TRUST_SET, account, |tx| {
            tx.set_field_amount(sf("sfLimitAmount"), limit);
        });
    }

    /// The issuer authorizes `holder`'s line (`lsfRequireAuth`).
    pub fn authorize(&mut self, issuer: AccountID, holder: AccountID, code: &str) {
        self.ok(TxType::TRUST_SET, issuer, |tx| {
            tx.set_field_amount(sf("sfLimitAmount"), iou(holder, code, 0, 0));
            tx.set_field_u32(sf("sfFlags"), TF_SETF_AUTH);
        });
    }

    pub fn pay(&mut self, from: AccountID, to: AccountID, amount: STAmount) {
        self.ok(TxType::PAYMENT, from, |tx| {
            tx.set_account_id(sf("sfDestination"), to);
            tx.set_field_amount(sf("sfAmount"), amount);
        });
    }

    pub fn offer(&mut self, account: AccountID, taker_pays: STAmount, taker_gets: STAmount) {
        self.ok(TxType::OFFER_CREATE, account, |tx| {
            tx.set_field_amount(sf("sfTakerPays"), taker_pays);
            tx.set_field_amount(sf("sfTakerGets"), taker_gets);
        });
    }

    pub fn amm_create(
        &mut self,
        account: AccountID,
        amount: STAmount,
        amount2: STAmount,
        fee: u16,
    ) {
        self.ok(TxType::AMM_CREATE, account, |tx| {
            tx.set_field_amount(sf("sfAmount"), amount);
            tx.set_field_amount(sf("sfAmount2"), amount2);
            tx.set_field_u16(sf("sfTradingFee"), fee);
        });
    }

    pub fn amm(&self, asset: Asset, asset2: Asset) -> Arc<STLedgerEntry> {
        self.view
            .read(protocol::amm(asset, asset2))
            .expect("read")
            .expect("AMM exists")
    }

    pub fn lp_issue(&self, asset: Asset, asset2: Asset) -> Issue {
        self.amm(asset, asset2)
            .get_field_amount(sf("sfLPTokenBalance"))
            .issue()
    }

    pub fn amm_bid(
        &mut self,
        account: AccountID,
        asset: Asset,
        asset2: Asset,
        bid_min: Option<STAmount>,
    ) -> Ter {
        self.submit(TxType::AMM_BID, account, |tx| {
            tx.set_field_issue(sf("sfAsset"), STIssue::new_with_asset(sf("sfAsset"), asset));
            tx.set_field_issue(
                sf("sfAsset2"),
                STIssue::new_with_asset(sf("sfAsset2"), asset2),
            );
            if let Some(bid_min) = bid_min {
                tx.set_field_amount(sf("sfBidMin"), bid_min);
            }
        })
    }

    /// The balance `holder` has of `issuer`'s `code`, from its side.
    pub fn line_balance(
        &self,
        holder: AccountID,
        issuer: AccountID,
        code: &str,
    ) -> Option<STAmount> {
        self.line_balance_of(holder, issuer, protocol::currency_from_string(code))
    }

    pub fn line_balance_of(
        &self,
        holder: AccountID,
        issuer: AccountID,
        currency: Currency,
    ) -> Option<STAmount> {
        let line = self
            .view
            .read(protocol::line(holder, issuer, currency))
            .expect("read")?;
        let mut balance = line.get_field_amount(sf("sfBalance"));
        if holder > issuer {
            balance.negate();
        }
        balance.set_issuer(issuer);
        Some(balance)
    }

    pub fn offer_exists(&self, owner: AccountID, sequence: u32) -> bool {
        self.view
            .read(protocol::offer_keylet(
                Uint160::from_void(owner.data()),
                sequence,
            ))
            .expect("read")
            .is_some()
    }

    pub fn last_sequence(&self, account: AccountID) -> u32 {
        self.sequence(account) - 1
    }
}

pub(crate) fn account(fill: u8) -> AccountID {
    AccountID::from_array([fill; 20])
}

fn issue_asset(issuer: AccountID, code: &str) -> Asset {
    Asset::Issue(Issue::new(protocol::currency_from_string(code), issuer))
}

fn xrp_asset() -> Asset {
    Asset::Issue(protocol::xrp_issue())
}

fn lp_amount(issue: Issue, mantissa: i64, exponent: i32) -> STAmount {
    STAmount::from_iou_amount(
        sf("sfBidMin"),
        IOUAmount::from_parts(mantissa, exponent).expect("LP amount"),
        issue,
    )
}

fn amm_fixture(features: &[&str], trading_fee: u16) -> (Env, AccountID, AccountID) {
    let gw = account(0x20);
    let alice = account(0x30);
    let mut env = Env::new(features);
    env.fund(gw, 2_000_000_000);
    env.fund(alice, 2_000_000_000);
    env.account_set(gw, ASF_DEFAULT_RIPPLE);
    env.trust(alice, iou(gw, "USD", 2_000, 0));
    env.pay(gw, alice, iou(gw, "USD", 2_000, 0));
    // XRP(1'000)/USD(1'000): 1'000'000 LPTokens.
    env.amm_create(
        gw,
        xrp(1_000_000_000),
        iou(gw, "USD", 1_000, 0),
        trading_fee,
    );
    (env, gw, alice)
}

/// rippled 291be0270e AMM_test "burn all the LPTokens through a AMMBid":
/// burning 999'999 of 1'000'000 LPTokens leaves 1, below the floor of
/// sqrt(1e9 * 1e3) / 10'000 = 100. Pre-fixCleanup3_5_0 the bid succeeds.
#[test]
fn amm_bid_burn_below_lp_token_floor_fails_only_with_fix_cleanup_3_5_0() {
    for fix in [false, true] {
        let mut features = vec!["fixAMMv1_3", "fixCleanup3_4_0", "AMMClawback"];
        if fix {
            features.push("fixCleanup3_5_0");
        }
        let (mut env, gw, _) = amm_fixture(&features, 1_000);
        let usd = issue_asset(gw, "USD");
        let lp = env.lp_issue(xrp_asset(), usd);
        let before = env
            .amm(xrp_asset(), usd)
            .get_field_amount(sf("sfLPTokenBalance"));
        assert_eq!(before, lp_amount(lp, 1_000_000, 0));

        let ter = env.amm_bid(gw, xrp_asset(), usd, Some(lp_amount(lp, 999_999, 0)));
        let after = env
            .amm(xrp_asset(), usd)
            .get_field_amount(sf("sfLPTokenBalance"));
        if fix {
            assert_eq!(ter, Ter::TEC_AMM_FAILED);
            assert_eq!(after, before, "a failed bid burns nothing");
        } else {
            assert_eq!(ter, Ter::TES_SUCCESS);
            assert_eq!(after, lp_amount(lp, 1, 0));
        }
    }
}

/// A bid that leaves the balance at the floor still succeeds.
#[test]
fn amm_bid_burn_down_to_the_lp_token_floor_succeeds() {
    let features = ["fixAMMv1_3", "fixCleanup3_4_0", "fixCleanup3_5_0"];
    let (mut env, gw, _) = amm_fixture(&features, 1_000);
    let usd = issue_asset(gw, "USD");
    let lp = env.lp_issue(xrp_asset(), usd);
    assert_eq!(
        env.amm_bid(gw, xrp_asset(), usd, Some(lp_amount(lp, 999_900, 0))),
        Ter::TES_SUCCESS
    );
    assert_eq!(
        env.amm(xrp_asset(), usd)
            .get_field_amount(sf("sfLPTokenBalance")),
        lp_amount(lp, 100, 0)
    );
}

/// rippled f342fbfbf6: on a zero-fee pool without fixCleanup3_4_0's price
/// floor the slot price is zero. Pre-fixCleanup3_5_0 the bidder gets the slot
/// for free and nothing is burned; post-fixCleanup3_5_0 it is
/// tecPRECISION_LOSS.
#[test]
fn amm_bid_zero_price_is_tec_precision_loss_only_with_fix_cleanup_3_5_0() {
    for fix in [false, true] {
        let mut features = vec!["fixAMMv1_3"];
        if fix {
            features.push("fixCleanup3_5_0");
        }
        let (mut env, gw, alice) = amm_fixture(&features, 0);
        let usd = issue_asset(gw, "USD");
        // alice becomes an LP so that she can bid.
        env.ok(TxType::AMM_DEPOSIT, alice, |tx| {
            tx.set_field_issue(
                sf("sfAsset"),
                STIssue::new_with_asset(sf("sfAsset"), xrp_asset()),
            );
            tx.set_field_issue(sf("sfAsset2"), STIssue::new_with_asset(sf("sfAsset2"), usd));
            tx.set_field_amount(sf("sfAmount"), iou(gw, "USD", 100, 0));
            tx.set_field_u32(sf("sfFlags"), 0x0008_0000); // tfSingleAsset
        });
        let before = env
            .amm(xrp_asset(), usd)
            .get_field_amount(sf("sfLPTokenBalance"));

        let ter = env.amm_bid(alice, xrp_asset(), usd, None);
        let amm = env.amm(xrp_asset(), usd);
        let slot = amm.get_field_object(sf("sfAuctionSlot"));
        if fix {
            assert_eq!(ter, Ter::TEC_PRECISION_LOSS);
            assert_eq!(slot.get_account_id(sf("sfAccount")), gw, "slot unchanged");
        } else {
            assert_eq!(ter, Ter::TES_SUCCESS);
            assert_eq!(slot.get_account_id(sf("sfAccount")), alice);
            assert_eq!(slot.get_field_amount(sf("sfPrice")).signum(), 0);
            assert_eq!(amm.get_field_amount(sf("sfLPTokenBalance")), before);
        }
    }
}

// ─── rippled 9660c6069a / 0641a6607a: LPToken authorization ─────────────────

/// gw issues USD with RequireAuth and owns an XRP/USD AMM. `alice` holds
/// LPTokens but no USD line, so she is not authorized for a pool asset.
/// `bob` is authorized for USD.
struct LpAuthFixture {
    env: Env,
    gw: AccountID,
    alice: AccountID,
    bob: AccountID,
    lp: Issue,
}

fn lp_auth_fixture(fix: bool) -> LpAuthFixture {
    let gw = account(0x21);
    let alice = account(0x31);
    let bob = account(0x41);
    let mut features = vec!["fixAMMv1_3", "fixCleanup3_4_0"];
    if fix {
        features.push("fixCleanup3_5_0");
    }
    let mut env = Env::new(&features);
    for who in [gw, alice, bob] {
        env.fund(who, 2_000_000_000);
    }
    env.account_set(gw, ASF_REQUIRE_AUTH);
    env.account_set(gw, ASF_DEFAULT_RIPPLE);
    env.trust(bob, iou(gw, "USD", 1_000, 0));
    env.authorize(gw, bob, "USD");
    env.pay(gw, bob, iou(gw, "USD", 100, 0));
    env.amm_create(gw, xrp(1_000_000_000), iou(gw, "USD", 1_000, 0), 1_000);
    let lp = env.lp_issue(xrp_asset(), issue_asset(gw, "USD"));
    // Fixture state: move LPTokens to alice directly, as an earlier
    // pre-amendment transfer would have.
    let to_alice = STAmount::from_iou_amount(
        sf("sfAmount"),
        IOUAmount::from_parts(10_000, 0).expect("LP"),
        lp,
    );
    assert_eq!(
        ledger::ripple_state_helpers::account_send(&mut env.view, &gw, &alice, &to_alice),
        Ter::TES_SUCCESS
    );
    assert!(env.line_balance(alice, gw, "USD").is_none());
    LpAuthFixture {
        env,
        gw,
        alice,
        bob,
        lp,
    }
}

fn lp_tokens(lp: Issue, value: i64) -> STAmount {
    STAmount::from_iou_amount(
        sf("sfAmount"),
        IOUAmount::from_parts(value, 0).expect("LP"),
        lp,
    )
}

/// AMMBid preclaim: an account not authorized for both pool assets may not
/// spend its LPTokens.
#[test]
fn amm_bid_requires_pool_asset_authorization_with_fix_cleanup_3_5_0() {
    for fix in [false, true] {
        let mut f = lp_auth_fixture(fix);
        let usd = issue_asset(f.gw, "USD");
        let ter = f.env.amm_bid(f.alice, xrp_asset(), usd, None);
        assert_eq!(
            ter,
            if fix {
                Ter::TEC_NO_LINE
            } else {
                Ter::TES_SUCCESS
            },
            "fixCleanup3_5_0={fix}"
        );
    }
}

/// OfferCreate checkAcceptAsset: an unauthorized account can't acquire an
/// LPToken. tecNO_LINE (terNO_LINE only with TapRetry).
#[test]
fn offer_create_acquiring_lp_token_requires_pool_asset_authorization() {
    for fix in [false, true] {
        let mut f = lp_auth_fixture(fix);
        let carol = account(0x51);
        f.env.fund(carol, 1_000_000_000);
        let lp = f.lp;
        let ter = f.env.submit(TxType::OFFER_CREATE, carol, |tx| {
            tx.set_field_amount(sf("sfTakerPays"), lp_tokens(lp, 100));
            tx.set_field_amount(sf("sfTakerGets"), xrp(1_000_000));
        });
        assert_eq!(
            ter,
            if fix {
                Ter::TEC_NO_LINE
            } else {
                Ter::TES_SUCCESS
            },
            "fixCleanup3_5_0={fix}"
        );
    }
}

/// DirectStepI::check: an unauthorized holder may not receive the LPToken
/// from the AMM.
#[test]
fn payment_of_lp_token_to_unauthorized_holder_fails_with_fix_cleanup_3_5_0() {
    for fix in [false, true] {
        let mut f = lp_auth_fixture(fix);
        let carol = account(0x52);
        f.env.fund(carol, 1_000_000_000);
        let lp = f.lp;
        f.env.ok(TxType::TRUST_SET, carol, |tx| {
            tx.set_field_amount(sf("sfLimitAmount"), lp_tokens(lp, 1_000));
        });
        let (gw, amount) = (f.gw, lp_tokens(lp, 10));
        let ter = f.env.submit(TxType::PAYMENT, gw, |tx| {
            tx.set_account_id(sf("sfDestination"), carol);
            tx.set_field_amount(sf("sfAmount"), amount);
        });
        assert_eq!(
            ter,
            if fix {
                Ter::TEC_NO_LINE
            } else {
                Ter::TES_SUCCESS
            },
            "fixCleanup3_5_0={fix}"
        );
    }
}

/// OfferStream: an offer whose owner is not authorized for the LPToken's
/// pool assets is removed instead of crossed.
#[test]
fn offer_stream_removes_lp_token_offer_of_unauthorized_owner() {
    for fix in [false, true] {
        let mut f = lp_auth_fixture(fix);
        let lp = f.lp;
        // alice sells LPTokens for XRP (TakerPays XRP needs no authorization).
        f.env.offer(f.alice, xrp(1_000_000), lp_tokens(lp, 100));
        let alice_offer = f.env.last_sequence(f.alice);
        assert!(f.env.offer_exists(f.alice, alice_offer));
        // bob, authorized for USD, buys LPTokens for XRP.
        f.env.offer(f.bob, lp_tokens(lp, 100), xrp(1_000_000));
        let bob_offer = f.env.last_sequence(f.bob);
        if fix {
            assert!(!f.env.offer_exists(f.alice, alice_offer), "removed");
            assert!(f.env.offer_exists(f.bob, bob_offer), "bob's offer rests");
            assert_eq!(
                f.env.line_balance(f.bob, f.gw, "USD"),
                Some(iou(f.gw, "USD", 100, 0))
            );
            assert!(
                f.env
                    .line_balance_of(f.bob, f.lp.account, f.lp.currency)
                    .is_none_or(|balance| balance.signum() == 0),
                "bob received no LPTokens"
            );
        } else {
            assert!(!f.env.offer_exists(f.alice, alice_offer), "consumed");
            assert!(!f.env.offer_exists(f.bob, bob_offer), "fully crossed");
        }
    }
}

// ─── rippled 5bdfe63291: BookStep step-sum overflow ─────────────────────────

fn path_through(currency: &str, issuer: AccountID) -> STPathSet {
    let mut path = STPath::new();
    path.push_back(STPathElement::from_optionals(
        None,
        Some(protocol::currency_from_string(currency).into()),
        Some(issuer),
    ));
    let mut paths = STPathSet::new(sf("sfPaths"));
    paths.push_back(path);
    paths
}

/// rippled FlowMPT_test `testStepInputSumOverflow`: the sum of the offers'
/// IOU inputs in a BookStep is not representable, though each input is. With
/// fixCleanup3_5_0 the strand fails (tecPATH_DRY); without it the payment
/// fails with tecINTERNAL. Nothing changes either way.
#[test]
fn book_step_input_sum_overflow_fails_the_strand_with_fix_cleanup_3_5_0() {
    for (features, expected) in [
        (
            vec!["fixCleanup3_5_0", "MPTokensV1", "MPTokensV2"],
            Ter::TEC_PATH_DRY,
        ),
        (vec!["fixCleanup3_5_0"], Ter::TEC_PATH_DRY),
        (vec![], Ter::TEC_INTERNAL),
    ] {
        let gw = account(0x60);
        let eur_gw = account(0x61);
        let maker1 = account(0x62);
        let maker2 = account(0x63);
        let alice = account(0x64);
        let bob = account(0x65);
        let small: Vec<AccountID> = (0..8).map(|i| account(0x70 + i)).collect();
        let mut env = Env::new(&features);
        for who in [gw, eur_gw, maker1, maker2, alice, bob]
            .into_iter()
            .chain(small.iter().copied())
        {
            env.fund(who, 10_000_000_000);
        }
        // jtx `Env::fund` sets asfDefaultRipple.
        env.account_set(gw, ASF_DEFAULT_RIPPLE);
        env.account_set(eur_gw, ASF_DEFAULT_RIPPLE);
        let usd = |m: i64, e: i32| iou(gw, "USD", m, e);
        let eur = |v: i64| iou(eur_gw, "EUR", v, 0);
        let usd_max = usd(9_999_999_999_999_999, 80);
        // Same quality. usd_big + usd_big is not representable.
        let usd_big = usd(6, 95);
        let usd_small = usd(3, 94);

        for who in [maker1, maker2, alice] {
            env.trust(who, usd_max.clone());
        }
        for who in [maker1, maker2, bob] {
            env.trust(who, eur(1_000));
        }
        for maker in &small {
            env.trust(*maker, usd_max.clone());
            env.trust(*maker, eur(1_000));
        }
        env.pay(gw, alice, usd_max.clone());
        env.pay(eur_gw, maker1, eur(100));
        env.pay(eur_gw, maker2, eur(100));
        env.offer(maker1, usd_big.clone(), eur(100));
        env.offer(maker2, usd_big.clone(), eur(100));
        for maker in &small {
            env.pay(eur_gw, *maker, eur(5));
            env.offer(*maker, usd_small.clone(), eur(5));
        }

        let (paths, send_max) = (path_through("EUR", eur_gw), usd_max.clone());
        let ter = env.submit(TxType::PAYMENT, alice, |tx| {
            tx.set_account_id(sf("sfDestination"), bob);
            tx.set_field_amount(sf("sfAmount"), eur(1_000));
            tx.set_field_amount(sf("sfSendMax"), send_max);
            tx.set_field_path_set(sf("sfPaths"), paths);
            tx.set_field_u32(sf("sfFlags"), TF_PARTIAL_PAYMENT);
        });
        assert_eq!(ter, expected, "{features:?}");

        // Nothing changes.
        assert_eq!(env.line_balance(bob, eur_gw, "EUR"), Some(eur(0)));
        assert_eq!(env.line_balance(alice, gw, "USD"), Some(usd_max.clone()));
        assert_eq!(env.line_balance(maker1, eur_gw, "EUR"), Some(eur(100)));
        assert_eq!(env.line_balance(maker2, eur_gw, "EUR"), Some(eur(100)));
        for maker in [maker1, maker2].iter().chain(small.iter()) {
            assert!(
                env.offer_exists(*maker, env.last_sequence(*maker)),
                "{features:?}"
            );
        }
    }
}

// ─── rippled 7307ec8041: strand fills consistent with strand ranking ────────

/// Two strands deliver USD for XRP: the default XRP->USD book and a path
/// through EUR. The XRP->USD tip is an unfunded offer at an excellent price,
/// so the default strand is ranked first; behind the tip is a funded offer
/// at 2 XRP/USD, worse than the EUR path's 1 XRP/USD.
///
/// Pre-fixCleanup3_5_0 the ranked strand removes the tip and fills at the
/// worse offer. With fixCleanup3_5_0 it fills nothing in that pass, the tip
/// is removed, the strands are ranked again and the EUR path fills first.
#[test]
fn ranked_strand_does_not_fill_past_a_removed_tip_with_fix_cleanup_3_5_0() {
    for fix in [false, true] {
        let gw = account(0x80);
        let [stale, worse, xrp_eur, eur_usd, alice, bob] =
            [0x81, 0x82, 0x83, 0x84, 0x85, 0x86].map(account);
        let mut features = vec!["fixAMMv1_3", "fixCleanup3_4_0"];
        if fix {
            features.push("fixCleanup3_5_0");
        }
        let mut env = Env::new(&features);
        for who in [gw, stale, worse, xrp_eur, eur_usd, alice, bob] {
            env.fund(who, 10_000_000_000);
        }
        env.account_set(gw, ASF_DEFAULT_RIPPLE);
        let usd = |v: i64| iou(gw, "USD", v, 0);
        let eur = |v: i64| iou(gw, "EUR", v, 0);
        for who in [stale, worse, eur_usd, bob] {
            env.trust(who, usd(1_000));
        }
        for who in [xrp_eur, eur_usd] {
            env.trust(who, eur(1_000));
        }
        env.pay(gw, stale, usd(10));
        env.pay(gw, worse, usd(10));
        env.pay(gw, xrp_eur, eur(10));
        env.pay(gw, eur_usd, usd(10));
        // The tip: 0.1 XRP/USD, then unfunded.
        env.offer(stale, xrp(1_000_000), usd(10));
        let stale_offer = env.last_sequence(stale);
        env.pay(stale, gw, usd(10));
        // Behind it: 2 XRP/USD.
        env.offer(worse, xrp(20_000_000), usd(10));
        let worse_offer = env.last_sequence(worse);
        // The EUR path: 1 XRP/EUR and 1 EUR/USD.
        env.offer(xrp_eur, xrp(10_000_000), eur(10));
        env.offer(eur_usd, eur(10), usd(10));

        let paths = path_through("EUR", gw);
        let ter = env.submit(TxType::PAYMENT, alice, |tx| {
            tx.set_account_id(sf("sfDestination"), bob);
            tx.set_field_amount(sf("sfAmount"), usd(10));
            tx.set_field_amount(sf("sfSendMax"), xrp(100_000_000));
            tx.set_field_path_set(sf("sfPaths"), paths);
        });
        assert_eq!(ter, Ter::TES_SUCCESS, "fixCleanup3_5_0={fix}");
        assert_eq!(env.line_balance(bob, gw, "USD"), Some(usd(10)));
        assert!(
            !env.offer_exists(stale, stale_offer),
            "the unfunded tip is removed"
        );
        if fix {
            assert!(
                env.offer_exists(worse, worse_offer),
                "the worse offer waits"
            );
            assert_eq!(env.line_balance(worse, gw, "USD"), Some(usd(10)));
            assert_eq!(env.line_balance(eur_usd, gw, "USD"), Some(usd(0)));
        } else {
            assert!(!env.offer_exists(worse, worse_offer), "filled past the tip");
            assert_eq!(env.line_balance(worse, gw, "USD"), Some(usd(0)));
            assert_eq!(env.line_balance(eur_usd, gw, "USD"), Some(usd(10)));
        }
    }
}

// ─── rippled 4f1af6369d: keep offers drained only by an earlier pass ────────

/// A FillOrKill OfferCreate (EUR for USD) crosses two books: offer A of
/// `maker` in EUR->USD and, through XRP, offer B of the same `maker` in
/// XRP->USD. Both are funded by the maker's 10 USD. The first pass takes A
/// and all 10 USD, so in the second pass B is found unfunded. The crossing
/// then fails (tecKILLED) and rolls the first pass back, which leaves B
/// funded. Pre-fixCleanup3_5_0 B is removed anyway; with fixCleanup3_5_0 it
/// stays.
#[test]
fn offer_unfunded_only_by_an_earlier_pass_survives_a_failed_crossing() {
    for fix in [false, true] {
        let gw = account(0x90);
        let maker = account(0x91);
        let taker = account(0x92);
        let xrp_seller = account(0x93);
        let mut features = vec!["fixAMMv1_3", "fixCleanup3_4_0"];
        if fix {
            features.push("fixCleanup3_5_0");
        }
        let mut env = Env::new(&features);
        for who in [gw, maker, taker, xrp_seller] {
            env.fund(who, 10_000_000_000);
        }
        env.account_set(gw, ASF_DEFAULT_RIPPLE);
        let usd = |v: i64| iou(gw, "USD", v, 0);
        let eur = |v: i64| iou(gw, "EUR", v, 0);
        for who in [maker, taker] {
            env.trust(who, usd(1_000));
        }
        for who in [maker, taker, xrp_seller] {
            env.trust(who, eur(1_000));
        }
        env.pay(gw, maker, usd(10));
        env.pay(gw, taker, eur(100));
        // A: 1 EUR/USD.
        env.offer(maker, eur(10), usd(10));
        let offer_a = env.last_sequence(maker);
        // B: 2 XRP/USD, behind the XRP bridge (1 EUR/XRP): 2 EUR/USD.
        env.offer(maker, xrp(20_000_000), usd(10));
        let offer_b = env.last_sequence(maker);
        env.offer(xrp_seller, eur(100), xrp(100_000_000));

        let ter = env.submit_committed(TxType::OFFER_CREATE, taker, |tx| {
            tx.set_field_amount(sf("sfTakerPays"), usd(20));
            tx.set_field_amount(sf("sfTakerGets"), eur(100));
            tx.set_field_u32(sf("sfFlags"), 0x0004_0000); // tfFillOrKill
        });
        assert_eq!(ter, Ter::TEC_KILLED, "fixCleanup3_5_0={fix}");
        assert!(env.offer_exists(maker, offer_a), "rolled back");
        assert_eq!(env.line_balance(maker, gw, "USD"), Some(usd(10)));
        assert_eq!(
            env.offer_exists(maker, offer_b),
            fix,
            "fixCleanup3_5_0={fix}: B is funded after the rollback"
        );
    }
}

// ─── rippled 2e915e0476: transfer-fee overflow ──────────────────────────────

/// An IOU offer priced at the limit of the representable range on a book
/// whose input issuer charges a transfer fee: grossing up the offer's input
/// overflows. Pre-fixCleanup3_5_0 the payment fails with tecINTERNAL; with
/// fixCleanup3_5_0 the offer is unusable and the strand is dry.
#[test]
fn transfer_fee_overflow_on_an_offer_is_not_tec_internal_with_fix_cleanup_3_5_0() {
    for fix in [false, true] {
        let gw = account(0xA0);
        let eur_gw = account(0xA1);
        let maker = account(0xA2);
        let alice = account(0xA3);
        let bob = account(0xA4);
        let mut features = vec!["fixAMMv1_3", "fixCleanup3_4_0"];
        if fix {
            features.push("fixCleanup3_5_0");
        }
        let mut env = Env::new(&features);
        for who in [gw, eur_gw, maker, alice, bob] {
            env.fund(who, 10_000_000_000);
        }
        env.account_set(gw, ASF_DEFAULT_RIPPLE);
        env.account_set(eur_gw, ASF_DEFAULT_RIPPLE);
        // gw charges a 100% transfer fee.
        env.ok(TxType::ACCOUNT_SET, gw, |tx| {
            tx.set_field_u32(sf("sfTransferRate"), 2_000_000_000);
        });
        let usd_max = iou(gw, "USD", 9_999_999_999_999_999, 80);
        let eur = |v: i64| iou(eur_gw, "EUR", v, 0);
        env.trust(maker, usd_max.clone());
        env.trust(alice, usd_max.clone());
        env.trust(maker, eur(1_000));
        env.trust(bob, eur(1_000));
        env.pay(gw, alice, iou(gw, "USD", 1, 90));
        env.pay(eur_gw, maker, eur(100));
        // TakerPays 9e95 USD: twice that is not representable.
        env.offer(maker, iou(gw, "USD", 9, 95), eur(1));
        let offer = env.last_sequence(maker);

        let (paths, send_max) = (path_through("EUR", eur_gw), iou(gw, "USD", 1, 90));
        let ter = env.submit(TxType::PAYMENT, alice, |tx| {
            tx.set_account_id(sf("sfDestination"), bob);
            tx.set_field_amount(sf("sfAmount"), eur(1));
            tx.set_field_amount(sf("sfSendMax"), send_max);
            tx.set_field_path_set(sf("sfPaths"), paths);
            tx.set_field_u32(sf("sfFlags"), TF_PARTIAL_PAYMENT);
        });
        assert_eq!(
            ter,
            if fix {
                Ter::TEC_PATH_DRY
            } else {
                Ter::TEC_INTERNAL
            },
            "fixCleanup3_5_0={fix}"
        );
        assert_eq!(env.line_balance(bob, eur_gw, "EUR"), Some(eur(0)));
        assert!(
            env.offer_exists(maker, offer),
            "a failed payment keeps the offer"
        );
    }
}

/// A passive OfferCreate whose own price is not representable (its rate is
/// zero). Before fixCleanup3_5_0 rippled's `++threshold` wraps the zero
/// threshold around to the worst quality (quaxar used to abort here); with
/// fixCleanup3_5_0 the zero threshold admits no offer.
#[test]
fn passive_offer_with_unrepresentable_price_keeps_a_zero_threshold() {
    for fix in [false, true] {
        let gw = account(0xB0);
        let taker = account(0xB1);
        let mut features = vec!["fixAMMv1_3", "fixCleanup3_4_0"];
        if fix {
            features.push("fixCleanup3_5_0");
        }
        let mut env = Env::new(&features);
        env.fund(gw, 10_000_000_000);
        env.fund(taker, 10_000_000_000);
        env.account_set(gw, ASF_DEFAULT_RIPPLE);
        env.trust(taker, iou(gw, "USD", 1_000, 0));
        env.pay(gw, taker, iou(gw, "USD", 1, 0));
        // TakerGets / TakerPays = 1e-81 / 1e17 underflows: rate zero.
        let ter = env.submit(TxType::OFFER_CREATE, taker, |tx| {
            tx.set_field_amount(sf("sfTakerPays"), xrp(100_000_000_000_000_000));
            tx.set_field_amount(
                sf("sfTakerGets"),
                iou(gw, "USD", 1_000_000_000_000_000, -96),
            );
            tx.set_field_u32(sf("sfFlags"), 0x0001_0000); // tfPassive
        });
        assert_eq!(ter, Ter::TES_SUCCESS, "fixCleanup3_5_0={fix}");
    }
}

/// nft::checkTrustlineAuthorized: an LPToken can only be paid to an account
/// authorized for both pool assets.
#[test]
fn nftoken_lp_token_payment_requires_pool_asset_authorization() {
    for fix in [false, true] {
        let f = lp_auth_fixture(fix);
        let check = |who: AccountID| {
            ledger::nftoken_helpers::check_trustline_authorized(&f.env.view, &who, &f.lp)
                .expect("read")
        };
        assert_eq!(check(f.bob), Ter::TES_SUCCESS);
        assert_eq!(
            check(f.alice),
            if fix {
                Ter::TEC_NO_LINE
            } else {
                Ter::TES_SUCCESS
            },
            "fixCleanup3_5_0={fix}"
        );
    }
}
