//! rippled December 2026 sync, ledger / transaction-semantics group, applied
//! through the full transaction pipeline (preflight, preclaim, apply,
//! invariants). Reuses the minimal `Env` of `sync_350_flow`.

use super::sync_350_flow::{Env, account, iou};
use protocol::{AccountID, STAmount, Ter, TxType, get_field_by_symbol};

fn sf(name: &str) -> &'static protocol::SField {
    get_field_by_symbol(name)
}

const TF_PARTIAL_PAYMENT: u32 = 0x0002_0000;
const ASF_REQUIRE_AUTH: u32 = 2;
const ASF_DEFAULT_RIPPLE: u32 = 8;

/// `jtx::Env::fund`: funds the account and sets asfDefaultRipple.
fn fund(env: &mut Env, who: AccountID) {
    env.fund(who, 1_000_000_000);
    env.account_set(who, ASF_DEFAULT_RIPPLE);
}

fn usd(issuer: AccountID, value: i64) -> STAmount {
    iou(issuer, "USD", value, 0)
}

fn pay_ter(
    env: &mut Env,
    from: AccountID,
    to: AccountID,
    amount: STAmount,
    send_max: Option<STAmount>,
    flags: u32,
) -> Ter {
    env.submit(TxType::PAYMENT, from, |tx| {
        tx.set_account_id(sf("sfDestination"), to);
        tx.set_field_amount(sf("sfAmount"), amount);
        if let Some(send_max) = send_max {
            tx.set_field_amount(sf("sfSendMax"), send_max);
        }
        if flags != 0 {
            tx.set_field_u32(sf("sfFlags"), flags);
        }
    })
}

/// rippled SetAuth_test `setupIssuerHoldsHolderIOU`: `gw` requires auth and
/// never authorizes `holder`, but holds 5 of `holder`'s USD on their shared
/// line, which `holder` could issue because `holder` requires no
/// authorization.
fn setup_issuer_holds_holder_iou(features: &[&str], gw: AccountID, holder: AccountID) -> Env {
    let mut env = Env::new(features);
    fund(&mut env, holder);
    fund(&mut env, gw);
    env.account_set(gw, ASF_REQUIRE_AUTH);
    env.trust(gw, usd(holder, 1_000));
    env.trust(holder, usd(gw, 1_000));
    env.pay(holder, gw, usd(holder, 5));
    env
}

/// rippled 1684db7a00 (#8650) SetAuth_test `testZeroCrossing`: a payment
/// crossing zero cannot create an unauthorized balance.
#[test]
fn payment_crossing_zero_cannot_create_unauthorized_balance_with_fix_cleanup_3_6_0() {
    let g1 = account(0x71);
    let a1 = account(0x72);
    for fix in [false, true] {
        let mut features = vec!["fixCleanup3_5_0"];
        if fix {
            features.push("fixCleanup3_6_0");
        }
        let mut env = setup_issuer_holds_holder_iou(&features, g1, a1);
        if fix {
            // Only the 5 redeemable units can flow, so a full payment of 10
            // fails without touching the balance.
            assert_eq!(
                pay_ter(&mut env, g1, a1, usd(g1, 10), None, 0),
                Ter::TEC_PATH_PARTIAL
            );
            // A redeem within what g1 holds needs no authorization.
            assert_eq!(
                pay_ter(&mut env, g1, a1, usd(g1, 3), None, 0),
                Ter::TES_SUCCESS
            );
            assert_eq!(env.line_balance(a1, g1, "USD"), Some(usd(g1, -2)));
            // A partial payment delivers the other 2 and stops at zero.
            assert_eq!(
                pay_ter(&mut env, g1, a1, usd(g1, 10), None, TF_PARTIAL_PAYMENT),
                Ter::TES_SUCCESS
            );
            assert_eq!(env.line_balance(a1, g1, "USD"), Some(usd(g1, 0)));
            // Nothing is left to redeem: the empty unauthorized line refuses.
            assert_eq!(
                pay_ter(&mut env, g1, a1, usd(g1, 1), None, 0),
                Ter::TEC_PATH_DRY
            );
            // Clearing RequireAuth lets the line receive at once.
            env.ok(TxType::ACCOUNT_SET, g1, |tx| {
                tx.set_field_u32(sf("sfClearFlag"), ASF_REQUIRE_AUTH);
            });
            assert_eq!(
                pay_ter(&mut env, g1, a1, usd(g1, 10), None, 0),
                Ter::TES_SUCCESS
            );
            assert_eq!(env.line_balance(a1, g1, "USD"), Some(usd(g1, 10)));
        } else {
            // The payment crosses zero and leaves the unauthorized a1 holding
            // 5 USD.
            assert_eq!(
                pay_ter(&mut env, g1, a1, usd(g1, 10), None, 0),
                Ter::TES_SUCCESS
            );
            assert_eq!(env.line_balance(a1, g1, "USD"), Some(usd(g1, 5)));
        }
    }
}

/// rippled 1684db7a00 (#8650) SetAuth_test
/// `testUnauthorizedBalanceCannotGrow`: an unauthorized account in the middle
/// of a path cannot receive more.
#[test]
fn unauthorized_balance_in_path_cannot_grow_with_fix_cleanup_3_6_0() {
    let g1 = account(0x73);
    let a1 = account(0x74);
    let a2 = account(0x75);
    let bob = account(0x76);
    for fix in [false, true] {
        let mut features = vec!["fixCleanup3_5_0"];
        if fix {
            features.push("fixCleanup3_6_0");
        }
        let mut env = setup_issuer_holds_holder_iou(&features, g1, a2);
        fund(&mut env, a1);
        fund(&mut env, bob);
        env.trust(a1, usd(g1, 1_000));
        env.authorize(g1, a1, "USD");
        env.trust(bob, usd(a2, 100));
        env.pay(g1, a1, usd(g1, 100));
        if fix {
            // Fixture state: a2 already crossed zero before the amendment
            // and holds 10 of g1's USD without authorization.
            assert_eq!(
                ledger::ripple_state_helpers::account_send(&mut env.view, &g1, &a2, &usd(g1, 15)),
                Ter::TES_SUCCESS
            );
        } else {
            env.pay(g1, a2, usd(g1, 15));
        }
        assert_eq!(env.line_balance(a2, g1, "USD"), Some(usd(g1, 10)));

        // The strand is a1 -> g1 -> a2 -> bob. The g1 -> a2 step in the
        // middle would add to a2's unauthorized balance.
        assert_eq!(
            pay_ter(&mut env, a1, bob, usd(a2, 5), Some(usd(g1, 5)), 0),
            if fix {
                Ter::TEC_PATH_PARTIAL
            } else {
                Ter::TES_SUCCESS
            },
            "fixCleanup3_6_0={fix}"
        );
        assert_eq!(
            env.line_balance(a2, g1, "USD"),
            Some(usd(g1, if fix { 10 } else { 15 }))
        );
        assert_eq!(
            env.line_balance(bob, a2, "USD"),
            Some(usd(a2, if fix { 0 } else { 5 }))
        );

        // RequireAuth governs holding, not sending: a2 can still spend the
        // balance and return the rest to the issuer.
        env.pay(a2, a1, usd(g1, 4));
        env.pay(a2, g1, usd(g1, if fix { 6 } else { 11 }));
        assert_eq!(env.line_balance(a2, g1, "USD"), Some(usd(g1, 0)));
    }
}
