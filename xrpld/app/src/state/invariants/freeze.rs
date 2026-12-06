use std::collections::BTreeMap;

use ledger::{ApplyView, FlowSandbox, ReadView};
use protocol::{AccountID, Issue, LedgerEntryType, STLedgerEntry};

use super::common::{raw_account_id, sf};

#[derive(Clone, Copy)]
pub(crate) struct LoanDefaultFreezeExemptAccounts {
    pub(crate) issuer: AccountID,
    pub(crate) broker: AccountID,
    pub(crate) vault: AccountID,
    pub(crate) asset: protocol::Asset,
}

/// Resolve the only accounts and asset that may ignore freeze/lock during a
/// fixCleanup3_4_0 LoanManage default. Missing chain objects fail closed: the
/// normal invariant remains in force.
pub(crate) fn loan_default_freeze_exempt_accounts<V: ApplyView + ?Sized>(
    view: &FlowSandbox<V>,
    loan_default: bool,
    loan_id: Option<basics::base_uint::Uint256>,
) -> Result<Option<LoanDefaultFreezeExemptAccounts>, ledger::ViewError> {
    if !loan_default || !view.rules().enabled(&protocol::fix_cleanup_3_4_0()) {
        return Ok(None);
    }
    let Some(loan_id) = loan_id else {
        return Ok(None);
    };
    let Some(loan) = view.read(protocol::loan_keylet_from_key(loan_id))? else {
        return Ok(None);
    };
    let Some(broker) = view.read(protocol::loan_broker_keylet_from_key(
        loan.get_field_h256(sf("sfLoanBrokerID")),
    ))?
    else {
        return Ok(None);
    };
    let Some(vault) = view.read(protocol::vault_keylet_from_key(
        broker.get_field_h256(sf("sfVaultID")),
    ))?
    else {
        return Ok(None);
    };
    let asset = vault.get_field_issue(sf("sfAsset")).asset();
    Ok(Some(LoanDefaultFreezeExemptAccounts {
        issuer: match asset {
            protocol::Asset::Issue(issue) => issue.account,
            protocol::Asset::MPTIssue(issue) => issue.issuer(),
        },
        broker: broker.get_account_id(sf("sfAccount")),
        vault: vault.get_account_id(sf("sfAccount")),
        asset,
    }))
}

#[derive(Clone)]
struct BalanceChange {
    line: STLedgerEntry,
    sign: i8,
}

#[derive(Default)]
struct IssuerChanges {
    senders: Vec<BalanceChange>,
    receivers: Vec<BalanceChange>,
    /// rippled f9714cc747 `hasIssuerLeg`: the group's account owed the
    /// counterparty (was the issuer) on at least one of these lines before
    /// or after the change.
    has_issuer_leg: bool,
}

#[derive(Default)]
pub(super) struct FreezeState {
    issuers: BTreeMap<AccountID, STLedgerEntry>,
    changes: BTreeMap<Issue, IssuerChanges>,
}

pub(super) const fn freeze_override_allowed(
    has_override_privilege: bool,
    fix_cleanup_3_4_0: bool,
    is_amm_line: bool,
    global_freeze: bool,
) -> bool {
    has_override_privilege && (fix_cleanup_3_4_0 || !is_amm_line || global_freeze)
}

fn line_issue(line: &STLedgerEntry, field: &str, currency: protocol::Currency) -> Issue {
    Issue::new(currency, line.get_field_amount(sf(field)).issue().account)
}

pub(super) fn record_freeze_state(
    state: &mut FreezeState,
    is_delete: bool,
    before: Option<&STLedgerEntry>,
    after: &STLedgerEntry,
) {
    if after.get_type() == LedgerEntryType::AccountRoot {
        state
            .issuers
            .insert(after.get_account_id(sf("sfAccount")), after.clone());
        return;
    }
    if after.get_type() != LedgerEntryType::RippleState
        || before.is_some_and(|sle| sle.get_type() != LedgerEntryType::RippleState)
    {
        return;
    }

    let template = after.get_field_amount(sf("sfBalance"));
    let before_balance = before
        .map(|sle| sle.get_field_amount(sf("sfBalance")))
        .unwrap_or_else(|| template.zeroed());
    let after_balance = if is_delete {
        template.zeroed()
    } else {
        template.clone()
    };
    // rippled f9714cc747: the balance is stored from the Low account's
    // perspective, so Low was ever an issuer iff a balance was negative and
    // High iff a balance was positive.
    let low_is_issuer = before_balance.signum() < 0 || after_balance.signum() < 0;
    let high_is_issuer = before_balance.signum() > 0 || after_balance.signum() > 0;
    let sign = after_balance - before_balance;
    let sign = sign.signum();
    if sign == 0 {
        return;
    }
    let sign = sign as i8;
    let currency = template.issue().currency;
    for (issue, direction, is_issuer_leg) in [
        (
            line_issue(after, "sfHighLimit", currency),
            sign,
            high_is_issuer,
        ),
        (
            line_issue(after, "sfLowLimit", currency),
            -sign,
            low_is_issuer,
        ),
    ] {
        let change = BalanceChange {
            line: after.clone(),
            sign: direction,
        };
        let changes = state.changes.entry(issue).or_default();
        changes.has_issuer_leg |= is_issuer_leg;
        if direction < 0 {
            changes.senders.push(change);
        } else {
            changes.receivers.push(change);
        }
    }
}

pub(super) fn validates_transfers_not_frozen<V: ApplyView + ?Sized>(
    view: &FlowSandbox<V>,
    txn_type: protocol::TxType,
    loan_default_accounts: Option<&LoanDefaultFreezeExemptAccounts>,
    state: &FreezeState,
) -> Result<bool, ledger::ViewError> {
    let enforce = view.rules().enabled(&protocol::feature_id("DeepFreeze"));
    if !enforce {
        return Ok(true);
    }
    let override_freeze = txn_type == protocol::TxType::AMM_CLAWBACK;
    let fix_override = view
        .rules()
        .enabled(&protocol::feature_id("fixCleanup3_4_0"));
    let fix_issuer_grouping = view.rules().enabled(&protocol::fix_cleanup_3_5_0());

    for (issue, changes) in &state.changes {
        let issuer = if let Some(issuer) = state.issuers.get(&issue.account) {
            Some(issuer.clone())
        } else {
            view.read(protocol::account_keylet(raw_account_id(issue.account)))?
                .map(|sle| (*sle).clone())
        };
        let Some(issuer) = issuer else {
            return Ok(false);
        };
        // rippled f9714cc747 (fixCleanup3_5_0): an account that is only a
        // holder on every line in its group issues nothing here, so its own
        // freeze flags do not restrict these movements.
        if fix_issuer_grouping && !changes.has_issuer_leg {
            continue;
        }
        if changes.senders.is_empty() || changes.receivers.is_empty() {
            continue;
        }
        let global = issuer.is_flag(protocol::lsfGlobalFreeze);
        let valid =
            changes
                .senders
                .iter()
                .chain(changes.receivers.iter())
                .all(|change| {
                    let high = change
                        .line
                        .get_field_amount(sf("sfLowLimit"))
                        .issue()
                        .account
                        == issue.account;
                    let freeze = change.sign < 0
                        && change.line.is_flag(if high {
                            protocol::lsfLowFreeze
                        } else {
                            protocol::lsfHighFreeze
                        });
                    let deep = change.line.is_flag(if high {
                        protocol::lsfLowDeepFreeze
                    } else {
                        protocol::lsfHighDeepFreeze
                    });
                    if !(global || deep || freeze) {
                        return true;
                    }
                    let loan_default_exempt = loan_default_accounts.is_some_and(|accounts| {
                    matches!(accounts.asset, protocol::Asset::Issue(expected) if expected == *issue)
                        && ((change.line.get_field_amount(sf("sfLowLimit")).issue().account
                            == accounts.issuer
                            && change.line.get_field_amount(sf("sfHighLimit")).issue().account
                                == accounts.broker)
                            || (change.line.get_field_amount(sf("sfHighLimit")).issue().account
                                == accounts.issuer
                                && change.line.get_field_amount(sf("sfLowLimit")).issue().account
                                    == accounts.broker)
                            || (change.line.get_field_amount(sf("sfLowLimit")).issue().account
                                == accounts.issuer
                                && change.line.get_field_amount(sf("sfHighLimit")).issue().account
                                    == accounts.vault)
                            || (change.line.get_field_amount(sf("sfHighLimit")).issue().account
                                == accounts.issuer
                                && change.line.get_field_amount(sf("sfLowLimit")).issue().account
                                    == accounts.vault))
                });
                    if loan_default_exempt {
                        return true;
                    }
                    let amm_line = change.line.is_flag(protocol::lsfAMMNode);
                    freeze_override_allowed(override_freeze, fix_override, amm_line, global)
                });
        if !valid {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ledger::{FlowSandbox, Ledger, LedgerHeader, Sandbox};
    use protocol::{
        AccountID, ApplyFlags, IOUAmount, Issue, LedgerEntryType, Rules, STAmount, STLedgerEntry,
        currency_from_string,
    };

    use super::{FreezeState, record_freeze_state, validates_transfers_not_frozen};
    use crate::state::invariants::common::sf;

    fn usd(issuer: AccountID, value: i64) -> STAmount {
        STAmount::from_iou_amount(
            sf("sfBalance"),
            IOUAmount::from_parts(value, 0).expect("amount"),
            Issue::new(currency_from_string("USD"), issuer),
        )
    }

    fn account_root(account: AccountID) -> STLedgerEntry {
        let mut sle = STLedgerEntry::new(protocol::account_keylet(super::raw_account_id(account)));
        sle.set_account_id(sf("sfAccount"), account);
        sle
    }

    /// low < high; `balance` is from the low account's perspective.
    fn line(low: AccountID, high: AccountID, balance: i64, flags: u32) -> STLedgerEntry {
        let mut sle = STLedgerEntry::from_type_and_key(
            LedgerEntryType::RippleState,
            basics::base_uint::Uint256::from_array([low.data()[0] ^ high.data()[0]; 32]),
        );
        sle.set_field_amount(
            sf("sfBalance"),
            usd(AccountID::from_array([0; 20]), balance),
        );
        sle.set_field_amount(sf("sfLowLimit"), usd(low, 1_000));
        sle.set_field_amount(sf("sfHighLimit"), usd(high, 1_000));
        sle.set_field_u32(sf("sfFlags"), flags);
        sle
    }

    /// rippled f9714cc747 / d04440b932 (fixCleanup3_5_0): a group whose
    /// account is only a holder on every line is skipped. X ripples USD from
    /// G2 to G1 while X's own freeze bit is set on the G2 line. Before the
    /// fix X is treated as an issuer with a frozen sender, and the invariant
    /// fails.
    #[test]
    fn holder_only_group_is_skipped_with_issuer_grouping() {
        let g1 = AccountID::from_array([0x10; 20]);
        let g2 = AccountID::from_array([0x20; 20]);
        let x = AccountID::from_array([0x50; 20]);

        let run = |rules: Rules, x_also_issues: bool| {
            let mut ledger = Ledger::new(LedgerHeader::default(), false);
            ledger.set_rules(rules);
            let mut parent = Sandbox::new(Arc::new(ledger), ApplyFlags::NONE);
            let view = FlowSandbox::new(&mut parent);
            let mut state = FreezeState::default();
            for account in [g1, g2, x] {
                record_freeze_state(&mut state, false, None, &account_root(account));
            }
            // G1 owes X (X holds G1's USD); X sends 50 back to G1.
            let (before, after) = if x_also_issues {
                // X owes G1 (X issues to G1) and owes 50 more after.
                (line(g1, x, 20, 0), line(g1, x, 70, 0))
            } else {
                (line(g1, x, -100, 0), line(g1, x, -50, 0))
            };
            record_freeze_state(&mut state, false, Some(&before), &after);
            // X receives 50 more of G2's USD, with X's own (high) freeze bit
            // set on the line.
            let before = line(g2, x, 0, protocol::lsfHighFreeze);
            let after = line(g2, x, -50, protocol::lsfHighFreeze);
            record_freeze_state(&mut state, false, Some(&before), &after);
            validates_transfers_not_frozen(&view, protocol::TxType::PAYMENT, None, &state)
                .expect("view reads")
        };
        let deep_freeze = protocol::feature_id("DeepFreeze");
        let with_fix = Rules::new([deep_freeze, protocol::fix_cleanup_3_5_0()]);
        let without_fix = Rules::new([deep_freeze]);

        assert!(
            run(with_fix.clone(), false),
            "a holder-only group is skipped"
        );
        assert!(
            !run(without_fix.clone(), false),
            "pre-fix the group is checked"
        );
        // With an issuer leg the group, including its holder lines, is still
        // checked.
        assert!(!run(with_fix, true));
        assert!(!run(without_fix, true));
    }
}
