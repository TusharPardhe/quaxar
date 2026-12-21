//! rippled December 2026 sync, ledger / transaction-semantics group, applied
//! through the full transaction pipeline (preflight, preclaim, apply,
//! invariants). Reuses the minimal `Env` of `sync_350_flow`.

use super::sync_350_flow::{Env, account, iou, xrp};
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

// ─── rippled e07602f0a4 / 34ff15a759: persistent deletes across tec resets ──

const TF_FILL_OR_KILL: u32 = 0x0004_0000;

fn owner_count(env: &Env, who: AccountID) -> u32 {
    env.root(who).get_field_u32(sf("sfOwnerCount"))
}

fn balance_drops(env: &Env, who: AccountID) -> i64 {
    env.root(who)
        .get_field_amount(sf("sfBalance"))
        .xrp()
        .drops()
}

fn eur(issuer: AccountID, value: i64) -> STAmount {
    iou(issuer, "EUR", value, 0)
}

fn offer_ter(
    env: &mut Env,
    who: AccountID,
    taker_pays: STAmount,
    taker_gets: STAmount,
    flags: u32,
    offer_sequence: Option<u32>,
) -> Ter {
    env.submit_committed(TxType::OFFER_CREATE, who, |tx| {
        tx.set_field_amount(sf("sfTakerPays"), taker_pays);
        tx.set_field_amount(sf("sfTakerGets"), taker_gets);
        if flags != 0 {
            tx.set_field_u32(sf("sfFlags"), flags);
        }
        if let Some(sequence) = offer_sequence {
            tx.set_field_u32(sf("sfOfferSequence"), sequence);
        }
    })
}

fn features_with(fix: bool) -> Vec<&'static str> {
    let mut features = vec!["fixAMMv1_3", "fixCleanup3_4_0", "fixCleanup3_5_0"];
    if fix {
        features.push("fixCleanup3_6_0");
    }
    features
}

/// rippled Offer_test `createUnfundedOffer`: `owner` offers EUR for USD and
/// then gives its EUR back. Returns the offer's sequence.
fn create_unfunded_offer(env: &mut Env, gw: AccountID, owner: AccountID) -> u32 {
    env.trust(owner, eur(gw, 100));
    env.pay(gw, owner, eur(gw, 10));
    env.offer(owner, usd(gw, 10), eur(gw, 10));
    let sequence = env.last_sequence(owner);
    env.pay(owner, gw, eur(gw, 10));
    sequence
}

/// rippled e07602f0a4 Offer_test "Persistent delete: fill or kill": a killed
/// offer keeps the removal of the unfunded offers that flow found and then
/// reported on failure, whatever the amendment.
#[test]
fn killed_offer_keeps_unfunded_offer_removal() {
    for fix in [false, true] {
        let (gw, alice, bob) = (account(0x81), account(0x82), account(0x83));
        let mut env = Env::new(&features_with(fix));
        for who in [gw, alice, bob] {
            fund(&mut env, who);
        }
        env.trust(alice, usd(gw, 100));
        env.pay(gw, alice, usd(gw, 100));
        let bob_offer = create_unfunded_offer(&mut env, gw, bob);

        assert_eq!(
            offer_ter(
                &mut env,
                alice,
                eur(gw, 10),
                usd(gw, 10),
                TF_FILL_OR_KILL,
                None
            ),
            Ter::TEC_KILLED
        );
        assert!(!env.offer_exists(bob, bob_offer), "fixCleanup3_6_0={fix}");
    }
}

/// rippled e07602f0a4 Offer_test "Persistent delete: limit": with
/// fixCleanup3_6_0 a tec keeps at most MAX_PERSISTENT_DELETES persistent
/// deletes. Before it, the offer limit is UNFUNDED_OFFER_REMOVE_LIMIT.
#[test]
fn persistent_delete_limit_with_fix_cleanup_3_6_0() {
    const OFFER_COUNT: u32 = protocol::MAX_PERSISTENT_DELETES as u32 + 88;
    const _: () = assert!((OFFER_COUNT as usize) < protocol::UNFUNDED_OFFER_REMOVE_LIMIT);
    for fix in [false, true] {
        let (gw, alice, bob) = (account(0x84), account(0x85), account(0x86));
        let mut env = Env::new(&features_with(fix));
        for who in [gw, alice, bob] {
            env.fund(who, 100_000_000_000);
            env.account_set(who, ASF_DEFAULT_RIPPLE);
        }
        env.trust(alice, usd(gw, 100));
        env.pay(gw, alice, usd(gw, 100));
        env.trust(bob, eur(gw, 1_000));
        env.pay(gw, bob, eur(gw, 10));
        for _ in 0..OFFER_COUNT {
            env.offer(bob, usd(gw, 10), eur(gw, 10));
        }
        env.pay(bob, gw, eur(gw, 10));
        assert_eq!(owner_count(&env, bob), OFFER_COUNT + 1);

        assert_eq!(
            offer_ter(
                &mut env,
                alice,
                eur(gw, 10),
                usd(gw, 10),
                TF_FILL_OR_KILL,
                None
            ),
            Ter::TEC_KILLED
        );
        // Bob's trust line remains, plus the offers past the limit.
        let remaining = if fix {
            OFFER_COUNT - protocol::MAX_PERSISTENT_DELETES as u32
        } else {
            0
        };
        assert_eq!(
            owner_count(&env, bob),
            remaining + 1,
            "fixCleanup3_6_0={fix}"
        );
    }
}

/// rippled e07602f0a4 / 34ff15a759 Offer_test "Persistent delete:
/// insufficient reserve": an OfferSequence cancel is never kept. Before
/// fixCleanup3_6_0 a tecINSUF_RESERVE_OFFER keeps no deletions; with it,
/// every tec reset keeps the recorded unfunded offer removals, and only
/// those.
#[test]
fn insufficient_reserve_offer_keeps_only_recorded_unfunded_removals() {
    for fix in [false, true] {
        let (gw, alice, bob) = (account(0x87), account(0x88), account(0x89));
        let mut env = Env::new(&features_with(fix));
        for who in [gw, alice, bob] {
            fund(&mut env, who);
        }
        env.trust(alice, usd(gw, 100));
        env.pay(gw, alice, usd(gw, 100));

        // Leave alice enough XRP for one more offer, but not for a second.
        let fee = 200_000;
        let reserve_2 = 1_000_000 + 2 * 200_000;
        let target = reserve_2 + fee - 1;
        let pay = balance_drops(&env, alice) - fee - target;
        env.pay(alice, gw, xrp(pay));

        env.offer(alice, xrp(1_000_000), usd(gw, 1));
        let alice_offer = env.last_sequence(alice);
        let bob_offer = create_unfunded_offer(&mut env, gw, bob);

        assert_eq!(
            offer_ter(
                &mut env,
                alice,
                eur(gw, 10),
                usd(gw, 10),
                0,
                Some(alice_offer)
            ),
            Ter::TEC_INSUF_RESERVE_OFFER
        );
        assert!(env.offer_exists(alice, alice_offer));
        assert_eq!(
            env.offer_exists(bob, bob_offer),
            !fix,
            "fixCleanup3_6_0={fix}"
        );
    }
}

/// rippled 34ff15a759 Offer_test "Persistent delete: fill or kill with
/// OfferSequence": a killed offer that cancels one of its own offers keeps
/// the removal of the unfunded offers that flow found, but not the explicit
/// cancel.
#[test]
fn killed_offer_keeps_unfunded_removal_but_not_offer_sequence_cancel() {
    for fix in [false, true] {
        let (gw, alice, bob) = (account(0x8A), account(0x8B), account(0x8C));
        let mut env = Env::new(&features_with(fix));
        for who in [gw, alice, bob] {
            fund(&mut env, who);
        }
        env.trust(alice, usd(gw, 100));
        env.pay(gw, alice, usd(gw, 100));
        env.offer(alice, xrp(1_000_000), usd(gw, 1));
        let alice_offer = env.last_sequence(alice);
        let bob_offer = create_unfunded_offer(&mut env, gw, bob);

        assert_eq!(
            offer_ter(
                &mut env,
                alice,
                eur(gw, 10),
                usd(gw, 10),
                TF_FILL_OR_KILL,
                Some(alice_offer)
            ),
            Ter::TEC_KILLED
        );
        assert!(!env.offer_exists(bob, bob_offer), "fixCleanup3_6_0={fix}");
        assert!(
            env.offer_exists(alice, alice_offer),
            "fixCleanup3_6_0={fix}"
        );
    }
}

/// `alice` holds USD and EUR and has an offer selling EUR for USD.
fn self_cross_fixture(fix: bool, gw: AccountID, alice: AccountID) -> (Env, u32) {
    let mut env = Env::new(&features_with(fix));
    for who in [gw, alice] {
        fund(&mut env, who);
    }
    env.trust(alice, usd(gw, 100));
    env.trust(alice, eur(gw, 100));
    env.pay(gw, alice, usd(gw, 100));
    env.pay(gw, alice, eur(gw, 100));
    env.offer(alice, usd(gw, 10), eur(gw, 10));
    let alice_offer = env.last_sequence(alice);
    (env, alice_offer)
}

/// rippled 34ff15a759 Offer_test "Persistent delete: self cross": offer
/// crossing removes the taker's own crossed offer only because of this
/// transaction. If the new offer then has no reserve to rest on the book,
/// the old offer stays.
#[test]
fn self_crossed_offer_survives_insufficient_reserve() {
    for fix in [false, true] {
        let (gw, alice) = (account(0x8D), account(0x8E));
        let (mut env, alice_offer) = self_cross_fixture(fix, gw, alice);
        assert_eq!(owner_count(&env, alice), 3);
        // Leave alice 1 drop below the reserve for her 3 objects.
        let fee = 200_000;
        let reserve_3 = 1_000_000 + 3 * 200_000;
        let pay = balance_drops(&env, alice) - fee - (reserve_3 - 1);
        env.pay(alice, gw, xrp(pay));
        assert_eq!(balance_drops(&env, alice), reserve_3 - 1);

        assert_eq!(
            offer_ter(&mut env, alice, eur(gw, 10), usd(gw, 10), 0, None),
            Ter::TEC_INSUF_RESERVE_OFFER
        );
        assert!(
            env.offer_exists(alice, alice_offer),
            "fixCleanup3_6_0={fix}"
        );
    }
}

/// rippled 34ff15a759: a fill-or-kill offer that only crosses its owner's
/// own offer is killed. Before fixCleanup3_6_0 the tecKILLED cleanup keeps
/// every offer removal whose TakerPays is unchanged, including the
/// self-crossed one; with it, a self-crossed removal is not persistent and
/// the old offer stays.
#[test]
fn self_crossed_offer_survives_killed_offer_with_fix_cleanup_3_6_0() {
    for fix in [false, true] {
        let (gw, alice) = (account(0x8F), account(0x90));
        let (mut env, alice_offer) = self_cross_fixture(fix, gw, alice);
        assert_eq!(
            offer_ter(
                &mut env,
                alice,
                eur(gw, 10),
                usd(gw, 10),
                TF_FILL_OR_KILL,
                None
            ),
            Ter::TEC_KILLED
        );
        assert_eq!(
            env.offer_exists(alice, alice_offer),
            fix,
            "fixCleanup3_6_0={fix}"
        );
    }
}

fn credential_key(subject: AccountID, issuer: AccountID, cred_type: &[u8]) -> protocol::Keylet {
    protocol::credential_keylet(
        basics::base_uint::Uint160::from_void(subject.data()),
        basics::base_uint::Uint160::from_void(issuer.data()),
        cred_type,
    )
}

fn create_and_accept_credential(
    env: &mut Env,
    issuer: AccountID,
    subject: AccountID,
    cred_type: &[u8],
) {
    env.ok(TxType::CREDENTIAL_CREATE, issuer, |tx| {
        tx.set_account_id(sf("sfSubject"), subject);
        tx.set_field_vl(sf("sfCredentialType"), cred_type);
    });
    env.ok(TxType::CREDENTIAL_ACCEPT, subject, |tx| {
        tx.set_account_id(sf("sfIssuer"), issuer);
        tx.set_field_vl(sf("sfCredentialType"), cred_type);
    });
}

/// rippled e07602f0a4 / 34ff15a759 PermissionedDEX_test "Expired credential
/// after a path failure": a domain payment passes the domain check with one
/// credential while a second one has expired (and is deleted), then fails
/// on the path. With fixCleanup3_6_0 the expired credential deletion is
/// kept; before it, only tecEXPIRED keeps credential deletions.
#[test]
fn expired_credential_deletion_is_kept_after_path_failure_with_fix_cleanup_3_6_0() {
    use protocol::{STArray, STObject as Obj, STPath, STPathElement, STPathSet};
    for fix in [false, true] {
        let (gw, alice, issuer, devin) =
            (account(0x91), account(0x92), account(0x93), account(0x94));
        let mut features = features_with(fix);
        features.extend(["Credentials", "PermissionedDomains", "PermissionedDEX"]);
        let mut env = Env::new(&features);
        for who in [gw, alice, issuer, devin] {
            fund(&mut env, who);
        }
        env.trust(alice, usd(gw, 1_000));

        let (valid, expiring) = (b"valid".as_slice(), b"expiring".as_slice());
        let domain_sequence = env.root(issuer).get_field_u32(sf("sfSequence"));
        env.ok(TxType::PERMISSIONED_DOMAIN_SET, issuer, |tx| {
            let mut accepted = STArray::new(sf("sfAcceptedCredentials"));
            for cred_type in [valid, expiring] {
                let mut credential = Obj::make_inner_object(sf("sfCredential"));
                credential.set_account_id(sf("sfIssuer"), issuer);
                credential.set_field_vl(sf("sfCredentialType"), cred_type);
                accepted.push_back(credential);
            }
            tx.set_field_array(sf("sfAcceptedCredentials"), accepted);
        });
        let domain = protocol::permissioned_domain_keylet(
            basics::base_uint::Uint160::from_void(issuer.data()),
            domain_sequence,
        )
        .key;

        for who in [alice, devin] {
            create_and_accept_credential(&mut env, issuer, who, valid);
        }
        create_and_accept_credential(&mut env, issuer, devin, expiring);
        // Fixture state: the credential expired before the ledger the payment
        // applies to.
        let expired_key = credential_key(devin, issuer, expiring);
        let sle = ledger::ApplyView::peek(&mut env.view, expired_key)
            .expect("read")
            .expect("credential");
        let mut expired = protocol::STLedgerEntry::from_stobject(sle.clone_as_object(), *sle.key());
        expired.set_field_u32(sf("sfExpiration"), 1);
        ledger::ApplyView::update(&mut env.view, std::sync::Arc::new(expired)).expect("update");

        // The domain has no offers, so the payment fails on the path.
        let ter = env.submit_committed(TxType::PAYMENT, devin, |tx| {
            tx.set_account_id(sf("sfDestination"), alice);
            tx.set_field_amount(sf("sfAmount"), usd(gw, 10));
            tx.set_field_amount(sf("sfSendMax"), xrp(10_000_000));
            tx.set_field_h256(sf("sfDomainID"), domain);
            let mut path = STPath::new();
            path.push_back(STPathElement::from_optionals(
                None,
                Some(protocol::currency_from_string("USD").into()),
                Some(gw),
            ));
            let mut paths = STPathSet::new(sf("sfPaths"));
            paths.push_back(path);
            tx.set_field_path_set(sf("sfPaths"), paths);
        });
        assert_eq!(ter, Ter::TEC_PATH_PARTIAL, "fixCleanup3_6_0={fix}");
        let exists = ledger::ReadView::read(&env.view, expired_key)
            .expect("read")
            .is_some();
        assert_eq!(exists, !fix, "fixCleanup3_6_0={fix}");
    }
}
