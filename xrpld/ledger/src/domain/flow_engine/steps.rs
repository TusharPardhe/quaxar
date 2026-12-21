//! Step execution for the flow engine.
//!
//! A strand is evaluated backwards first and then, when a step limits the
//! request, forwards from that step.  `StepAmount` deliberately carries the
//! ledger asset with the numeric amount: a SendMax in USD must never be
//! compared with a requested XRP delivery.

use super::{AmmContext, SelfCrossCancellation, StepKind};
use crate::domain::ripple_calc::OfferCrossing;
use crate::domain::ripple_state_helpers;
use crate::{ApplyView, ViewError};
use protocol::{
    AccountID, Asset, Issue, Quality, STAmount, Ter, XRPAmount, get_field_by_symbol as sf,
    xrp_account,
};
use std::{cell::Cell, rc::Rc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AmountTag {
    ExactAsset(Asset),
    Currency(protocol::Currency),
}

/// A ledger amount tagged with the identity valid for this step. Book and
/// endpoint quantities retain an exact asset; direct trust-line quantities are
/// deliberately tagged by currency because an issuer representation changes as
/// value ripples across a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepAmount {
    amount: STAmount,
    tag: AmountTag,
}

impl StepAmount {
    pub fn new(amount: STAmount) -> Self {
        Self {
            tag: AmountTag::ExactAsset(amount.asset()),
            amount,
        }
    }

    fn with_currency(amount: STAmount, currency: protocol::Currency) -> Self {
        Self {
            amount,
            tag: AmountTag::Currency(currency),
        }
    }

    pub fn amount(&self) -> &STAmount {
        &self.amount
    }

    pub fn asset(&self) -> Asset {
        self.amount.asset()
    }

    pub fn is_zero(&self) -> bool {
        self.amount.signum() <= 0
    }

    /// `Some` only when both amounts have the same step-valid identity.
    pub fn greater_than(&self, other: &STAmount) -> Option<bool> {
        self.matches_amount(other).then(|| self.amount > *other)
    }

    fn matches_amount(&self, other: &STAmount) -> bool {
        match self.tag {
            AmountTag::ExactAsset(asset) => asset == other.asset(),
            AmountTag::Currency(currency) => {
                if protocol::is_xrp_currency(currency) {
                    other.native()
                } else {
                    !other.native() && other.issue().currency == currency
                }
            }
        }
    }

    pub(crate) fn equivalent(&self, other: &StepAmount) -> bool {
        let same_unit = match (self.tag, other.tag) {
            (AmountTag::ExactAsset(lhs), AmountTag::ExactAsset(rhs)) => lhs == rhs,
            (AmountTag::Currency(currency), _) | (_, AmountTag::Currency(currency)) => {
                self.matches_currency(currency) && other.matches_currency(currency)
            }
        };
        same_unit
            && self.amount.mantissa() == other.amount.mantissa()
            && self.amount.exponent() == other.amount.exponent()
            && self.amount.negative() == other.amount.negative()
    }

    fn matches_book_asset(&self, asset: Asset) -> bool {
        match self.tag {
            AmountTag::ExactAsset(actual) => actual == asset,
            AmountTag::Currency(currency) => match asset {
                Asset::Issue(issue) => !issue.native() && issue.currency == currency,
                Asset::MPTIssue(_) => false,
            },
        }
    }

    fn matches_currency(&self, currency: protocol::Currency) -> bool {
        self.amount.native() == protocol::is_xrp_currency(currency)
            && (self.amount.native() || self.amount.issue().currency == currency)
    }
}

/// Input/output pair returned by every `rev` and `fwd` call.
#[derive(Debug, Clone)]
pub struct StepAmounts {
    pub input: StepAmount,
    pub output: StepAmount,
    direct_src_to_dst: Option<StepAmount>,
    pub offers_used: u32,
    pub inactive: bool,
}

impl StepAmounts {
    fn new(input: STAmount, output: STAmount) -> Self {
        Self {
            input: StepAmount::new(input),
            output: StepAmount::new(output),
            direct_src_to_dst: None,
            offers_used: 0,
            inactive: false,
        }
    }

    fn direct(
        input: STAmount,
        src_to_dst: STAmount,
        output: STAmount,
        currency: protocol::Currency,
    ) -> Self {
        Self {
            input: StepAmount::with_currency(input, currency),
            output: StepAmount::with_currency(output, currency),
            direct_src_to_dst: Some(StepAmount::with_currency(src_to_dst, currency)),
            offers_used: 0,
            inactive: false,
        }
    }

    fn book(input: STAmount, output: STAmount, offers_used: u32) -> Self {
        Self {
            input: StepAmount::new(input),
            output: StepAmount::new(output),
            direct_src_to_dst: None,
            offers_used,
            inactive: offers_used >= crate::domain::ripple_calc::book_step::MAX_OFFERS_TO_CONSUME,
        }
    }
}

/// Immutable execution context shared by a strand's concrete steps.
#[derive(Debug, Clone)]
pub struct StepContext<'a> {
    pub strand_src: &'a AccountID,
    pub strand_dst: &'a AccountID,
    pub strand_deliver: Asset,
    pub offer_crossing: OfferCrossing,
    pub quality_threshold: Option<Quality>,
    /// Present only for direct/default OfferCreate crossings. It is separate
    /// from the flow sandbox so self-offer cancellations survive a dry flow.
    pub self_cross_cancellation: Option<SelfCrossCancellation>,
    pub amm_context: AmmContext,
    /// Sum of each BookStep's offers-used value for the current strand run.
    /// The runner resets this between the discarded reverse probe and replay.
    pub offer_usage: Rc<Cell<u32>>,
    /// Set when a book step of the strand consumed the per-step offer cap,
    /// which makes the strand inactive (rippled `BookStep::inactive_`).
    pub step_inactive: Rc<Cell<bool>>,
    /// Debt direction immediately before the currently executing step.
    pub previous_redeems: Rc<Cell<bool>>,
    /// `lineQualityIn()` of the immediately preceding step.
    pub previous_line_quality_in: Rc<Cell<u32>>,
    /// `BookStep::checkMPTDEX` distinguishes an issuer-starting strand, a
    /// preceding BookStep, and a preceding endpoint/direct step.  Debt
    /// direction alone cannot recover that consensus-significant shape.
    pub has_previous_step: Rc<Cell<bool>>,
    pub previous_step_is_book: Rc<Cell<bool>>,
    /// rippled `prevStep->directStepSrcAcct()`: the source of a preceding
    /// DirectStepI / MPTEndpointStep, used by BookOfferCrossingStep's
    /// `getOfrInRate` to waive the transfer fee on the taker's own offer.
    pub previous_direct_src: Rc<Cell<Option<AccountID>>>,
    pub is_last_step: Rc<Cell<bool>>,
}

/// The Rust counterpart to rippled's `Step`.  Both directions mutate only the
/// sandbox supplied by the caller and return typed input/output quantities.
pub trait FlowStep {
    fn rev<V: ApplyView>(
        &self,
        view: &mut V,
        requested_out: &StepAmount,
        context: &StepContext<'_>,
    ) -> Result<StepAmounts, Ter>;

    fn fwd<V: ApplyView>(
        &self,
        view: &mut V,
        requested_in: &StepAmount,
        reverse_cache: &StepAmounts,
        context: &StepContext<'_>,
    ) -> Result<StepAmounts, Ter>;
}

impl FlowStep for StepKind {
    fn rev<V: ApplyView>(
        &self,
        view: &mut V,
        requested_out: &StepAmount,
        context: &StepContext<'_>,
    ) -> Result<StepAmounts, Ter> {
        match self {
            StepKind::Direct { src, dst, currency } => {
                if !requested_out.matches_currency(*currency) {
                    return Err(Ter::TEF_INTERNAL);
                }
                let (input, src_to_dst, output) = execute_direct_step(
                    view,
                    src,
                    dst,
                    requested_out.amount(),
                    context.offer_crossing != OfferCrossing::No,
                    context.offer_crossing != OfferCrossing::No && dst == context.strand_dst,
                    context.previous_redeems.get(),
                    context.previous_line_quality_in.get(),
                    context.has_previous_step.get(),
                    context.is_last_step.get(),
                    DirectRunDirection::Reverse,
                    None,
                )?;
                Ok(StepAmounts::direct(input, src_to_dst, output, *currency))
            }
            StepKind::XrpEndpoint {
                account,
                is_last,
                reserve_reduction,
            } => {
                if !requested_out.amount().native() {
                    return Err(Ter::TEF_INTERNAL);
                }
                let (input, output) = execute_xrp_endpoint_fwd(
                    view,
                    account,
                    *is_last,
                    *reserve_reduction,
                    requested_out.amount(),
                )?;
                Ok(StepAmounts::new(input, output))
            }
            StepKind::MptEndpoint {
                src,
                dst,
                issue,
                is_first,
                is_last,
                offer_crossing,
            } => {
                if requested_out.asset() != Asset::MPTIssue(*issue) {
                    return Err(Ter::TEF_INTERNAL);
                }
                let (input, output) = execute_mpt_endpoint(
                    view,
                    src,
                    dst,
                    issue,
                    requested_out.amount(),
                    *is_first,
                    *is_last,
                    *offer_crossing,
                    context.previous_redeems.get(),
                    context.strand_src,
                    context.strand_dst,
                    context.strand_deliver,
                    true,
                )?;
                Ok(StepAmounts::new(input, output))
            }
            StepKind::Book {
                book_in,
                book_out,
                domain,
                owner_pays_transfer_fee,
                remove_self_crossing,
            } => {
                let in_asset = *book_in;
                let out_asset = *book_out;
                if !requested_out.matches_book_asset(out_asset) {
                    return Err(Ter::TEF_INTERNAL);
                }
                let book = crate::domain::ripple_calc::book_step::Book {
                    r#in: in_asset,
                    out: out_asset,
                    domain: *domain,
                };
                // Reverse book execution asks for output and supplies an
                // effectively unbounded input.  The book consumes only the
                // input required to produce the requested output.
                let requested_out = normalize_amount_asset(requested_out.amount(), out_asset);
                let result = crate::domain::ripple_calc::book_step::execute_book_step_with_options(
                    view,
                    &book,
                    &unlimited_amount(in_asset),
                    &requested_out,
                    crate::domain::ripple_calc::book_step::BookStepOptions {
                        pass: crate::domain::ripple_calc::book_step::BookStepPass::Reverse,
                        reverse_input: None,
                        owner_pays_transfer_fee: *owner_pays_transfer_fee,
                        taker: Some(context.strand_src),
                        quality_threshold: context.quality_threshold,
                        remove_self_crossing: *remove_self_crossing,
                        self_cross_cancellation: context.self_cross_cancellation.clone(),
                        amm_context: Some(context.amm_context.clone()),
                        previous_redeems: context.previous_redeems.get(),
                        has_previous_step: context.has_previous_step.get(),
                        previous_step_is_book: context.previous_step_is_book.get(),
                        previous_direct_src: context.previous_direct_src.get(),
                        strand_dst: Some(context.strand_dst),
                        strand_deliver: Some(context.strand_deliver),
                        enforce_quality_threshold: *remove_self_crossing,
                        reverse_input_unbounded: true,
                    },
                );
                context.offer_usage.set(
                    context
                        .offer_usage
                        .get()
                        .saturating_add(result.offers_consumed),
                );
                if result.offers_consumed
                    >= crate::domain::ripple_calc::book_step::MAX_OFFERS_TO_CONSUME
                {
                    context.step_inactive.set(true);
                }
                if result.ter != Ter::TES_SUCCESS {
                    return Err(result.ter);
                }
                let amount_out = reverse_book_output(&requested_out, result.amount_out);
                Ok(StepAmounts::book(
                    result.amount_in,
                    amount_out,
                    result.offers_consumed,
                ))
            }
        }
    }

    fn fwd<V: ApplyView>(
        &self,
        view: &mut V,
        requested_in: &StepAmount,
        reverse_cache: &StepAmounts,
        context: &StepContext<'_>,
    ) -> Result<StepAmounts, Ter> {
        match self {
            StepKind::Direct { src, dst, currency } => {
                if !requested_in.matches_currency(*currency) {
                    return Err(Ter::TEF_INTERNAL);
                }
                let (input, src_to_dst, output) = execute_direct_step(
                    view,
                    src,
                    dst,
                    requested_in.amount(),
                    context.offer_crossing != OfferCrossing::No,
                    context.offer_crossing != OfferCrossing::No && dst == context.strand_dst,
                    context.previous_redeems.get(),
                    context.previous_line_quality_in.get(),
                    context.has_previous_step.get(),
                    context.is_last_step.get(),
                    DirectRunDirection::Forward,
                    Some(reverse_cache),
                )?;
                Ok(StepAmounts::direct(input, src_to_dst, output, *currency))
            }
            StepKind::XrpEndpoint {
                account,
                is_last,
                reserve_reduction,
            } => {
                if !requested_in.amount().native() {
                    return Err(Ter::TEF_INTERNAL);
                }
                let (input, output) = execute_xrp_endpoint_fwd(
                    view,
                    account,
                    *is_last,
                    *reserve_reduction,
                    requested_in.amount(),
                )?;
                Ok(StepAmounts::new(input, output))
            }
            StepKind::MptEndpoint {
                src,
                dst,
                issue,
                is_first,
                is_last,
                offer_crossing,
            } => {
                if requested_in.asset() != Asset::MPTIssue(*issue) {
                    return Err(Ter::TEF_INTERNAL);
                }
                let (input, output) = execute_mpt_endpoint(
                    view,
                    src,
                    dst,
                    issue,
                    requested_in.amount(),
                    *is_first,
                    *is_last,
                    *offer_crossing,
                    context.previous_redeems.get(),
                    context.strand_src,
                    context.strand_dst,
                    context.strand_deliver,
                    false,
                )?;
                Ok(StepAmounts::new(input, output))
            }
            StepKind::Book {
                book_in,
                book_out,
                domain,
                owner_pays_transfer_fee,
                remove_self_crossing,
            } => {
                let in_asset = *book_in;
                let out_asset = *book_out;
                if !requested_in.matches_book_asset(in_asset)
                    || !reverse_cache.output.matches_book_asset(out_asset)
                {
                    return Err(Ter::TEF_INTERNAL);
                }
                let book = crate::domain::ripple_calc::book_step::Book {
                    r#in: in_asset,
                    out: out_asset,
                    domain: *domain,
                };
                let requested_in = normalize_amount_asset(requested_in.amount(), in_asset);
                let reverse_out = normalize_amount_asset(reverse_cache.output.amount(), out_asset);
                let result = crate::domain::ripple_calc::book_step::execute_book_step_with_options(
                    view,
                    &book,
                    &requested_in,
                    &reverse_out,
                    crate::domain::ripple_calc::book_step::BookStepOptions {
                        pass: crate::domain::ripple_calc::book_step::BookStepPass::Forward,
                        reverse_input: Some(normalize_amount_asset(
                            reverse_cache.input.amount(),
                            in_asset,
                        )),
                        owner_pays_transfer_fee: *owner_pays_transfer_fee,
                        taker: Some(context.strand_src),
                        quality_threshold: context.quality_threshold,
                        remove_self_crossing: *remove_self_crossing,
                        self_cross_cancellation: context.self_cross_cancellation.clone(),
                        amm_context: Some(context.amm_context.clone()),
                        previous_redeems: context.previous_redeems.get(),
                        has_previous_step: context.has_previous_step.get(),
                        previous_step_is_book: context.previous_step_is_book.get(),
                        previous_direct_src: context.previous_direct_src.get(),
                        strand_dst: Some(context.strand_dst),
                        strand_deliver: Some(context.strand_deliver),
                        enforce_quality_threshold: *remove_self_crossing,
                        reverse_input_unbounded: true,
                    },
                );
                context.offer_usage.set(
                    context
                        .offer_usage
                        .get()
                        .saturating_add(result.offers_consumed),
                );
                if result.offers_consumed
                    >= crate::domain::ripple_calc::book_step::MAX_OFFERS_TO_CONSUME
                {
                    context.step_inactive.set(true);
                }
                if result.ter != Ter::TES_SUCCESS {
                    return Err(result.ter);
                }
                Ok(StepAmounts::book(
                    result.amount_in,
                    result.amount_out,
                    result.offers_consumed,
                ))
            }
        }
    }
}

impl StepKind {
    /// Current theoretical quality used to order ActiveStrands.  The boolean
    /// carries rippled's previous-step DebtDirection (`true` = Redeems).
    pub(crate) fn quality_upper_bound<V: ApplyView>(
        &self,
        view: &mut V,
        previous_redeems: bool,
        context: &StepContext<'_>,
    ) -> Result<Option<(Quality, bool)>, ViewError> {
        match self {
            StepKind::XrpEndpoint { .. } => Ok(Some((quality_one(), false))),
            StepKind::MptEndpoint { src, issue, .. } => {
                let issuing = *src == issue.issuer();
                let rate = if issuing && previous_redeems {
                    crate::mptoken_helpers::transfer_rate_mpt(view, issue.mpt_id())?.value
                } else {
                    protocol::PARITY_RATE.value
                };
                let input = STAmount::from_mpt_amount(
                    sf("sfAmount"),
                    protocol::MPTAmount::from_value(i64::from(rate)),
                    *issue,
                );
                let output = STAmount::from_mpt_amount(
                    sf("sfAmount"),
                    protocol::MPTAmount::from_value(i64::from(protocol::PARITY_RATE.value)),
                    *issue,
                );
                Ok(Some((
                    Quality::from_amounts(&protocol::Amounts::new(input, output)),
                    !issuing,
                )))
            }
            StepKind::Direct { src, dst, currency } => {
                use crate::domain::ripple_calc::direct_step::{
                    DebtDirection, qualities_src_issues, qualities_src_redeems,
                };
                let (_, direction) = crate::domain::ripple_calc::direct_step::max_payment_flow(
                    view, src, dst, *currency,
                )?;
                let redeeming = direction == DebtDirection::Redeems;
                // rippled constructs DirectIOfferCrossingStep rather than the
                // payment DirectStep. It ignores trust-line quality fields but
                // still propagates the actual debt direction to a following
                // BookStep for transfer-rate handling.
                if context.offer_crossing != OfferCrossing::No {
                    return Ok(Some((quality_one(), redeeming)));
                }
                let (quality_out, quality_in) = if redeeming {
                    qualities_src_redeems(
                        view,
                        src,
                        dst,
                        *currency,
                        context
                            .has_previous_step
                            .get()
                            .then(|| context.previous_line_quality_in.get()),
                    )?
                } else {
                    qualities_src_issues(view, src, dst, *currency, previous_redeems)?
                };
                let quality_in = if context.is_last_step.get() && quality_in > protocol::QUALITY_ONE
                {
                    protocol::QUALITY_ONE
                } else {
                    quality_in
                };
                let issue = Issue::new(*currency, *src);
                let input = STAmount::from_iou_amount(
                    sf("sfAmount"),
                    match protocol::IOUAmount::from_parts(i64::from(quality_out), 0) {
                        Ok(amount) => amount,
                        Err(_) => return Ok(None),
                    },
                    issue,
                );
                let output = STAmount::from_iou_amount(
                    sf("sfAmount"),
                    match protocol::IOUAmount::from_parts(i64::from(quality_in), 0) {
                        Ok(amount) => amount,
                        Err(_) => return Ok(None),
                    },
                    issue,
                );
                Ok(Some((
                    Quality::from_amounts(&protocol::Amounts::new(input, output)),
                    redeeming,
                )))
            }
            StepKind::Book {
                book_in,
                book_out,
                domain,
                owner_pays_transfer_fee,
                ..
            } => {
                let book = crate::domain::ripple_calc::book_step::Book {
                    r#in: *book_in,
                    out: *book_out,
                    domain: *domain,
                };
                crate::domain::ripple_calc::book_step::book_quality_upper_bound(
                    view,
                    &book,
                    context.quality_threshold,
                    &context.amm_context,
                    *owner_pays_transfer_fee,
                    previous_redeems,
                    context.strand_dst,
                    context.strand_deliver,
                )
                .map(|quality| {
                    quality.map(|quality| (quality, book_step_redeems(*owner_pays_transfer_fee)))
                })
            }
        }
    }
}

fn quality_one() -> Quality {
    let one = STAmount::from_xrp_amount(XRPAmount::from_drops(1));
    Quality::from_amounts(&protocol::Amounts::new(one.clone(), one))
}

fn normalize_amount_asset(amount: &STAmount, asset: Asset) -> STAmount {
    if amount.asset() == asset {
        return amount.clone();
    }
    STAmount::new_with_asset(
        sf("sfAmount"),
        asset,
        amount.mantissa(),
        amount.exponent(),
        amount.negative(),
    )
}

fn reverse_book_output(requested_out: &STAmount, actual_out: STAmount) -> STAmount {
    // BookStep.cpp revImp forces result.out to the requested output when the
    // remaining amount normalizes to zero. Without this correction Flow sees
    // a false limiting step even though the BookStep satisfied the request.
    let remaining_out = requested_out.clone() - actual_out.clone();
    if remaining_out.signum() == 0 {
        requested_out.clone()
    } else {
        actual_out
    }
}

fn unlimited_amount(asset: Asset) -> STAmount {
    if asset.native() {
        // The maximum valid XRPAmount is well above any practical ledger
        // balance and avoids a cross-asset sentinel.
        STAmount::from_xrp_amount(XRPAmount::from_drops(
            protocol::ST_AMOUNT_MAX_NATIVE_NETWORK as i64,
        ))
    } else if let Asset::MPTIssue(issue) = asset {
        STAmount::from_mpt_amount(
            sf("sfAmount"),
            protocol::MPTAmount::from_value(protocol::MAX_MP_TOKEN_AMOUNT),
            issue,
        )
    } else {
        // Reverse BookStep is output-driven. Use the largest legal IOU so the
        // implementation does not impose the old ~9.22e18 synthetic cap on
        // assets whose canonical range extends to approximately 1e96.
        STAmount::new_with_asset(
            sf("sfAmount"),
            asset,
            protocol::ST_AMOUNT_MAX_MANTISSA,
            protocol::ST_AMOUNT_MAX_OFFSET,
            false,
        )
    }
}

/// Execute the issuer boundary used by MPT payment strands.  MPTs do not
/// ripple through arbitrary accounts: every endpoint is holder<->issuer and
/// holder-to-holder delivery is represented by two endpoint steps.  When the
/// second step follows a redeem, its input includes the issuance transfer fee
/// while its output is the amount credited to the destination.
#[allow(clippy::too_many_arguments)]
fn execute_mpt_endpoint<V: ApplyView>(
    view: &mut V,
    src: &AccountID,
    dst: &AccountID,
    issue: &protocol::MPTIssue,
    requested: &STAmount,
    is_first: bool,
    is_last: bool,
    offer_crossing: bool,
    previous_redeems: bool,
    strand_src: &AccountID,
    strand_dst: &AccountID,
    strand_deliver: Asset,
    reverse: bool,
) -> Result<(STAmount, STAmount), Ter> {
    let issuer = issue.issuer();
    if src == dst || ((*src != issuer) == (*dst != issuer)) {
        return Err(Ter::TEM_BAD_PATH);
    }
    if view
        .read(protocol::account_keylet(
            basics::base_uint::Uint160::from_void(src.data()),
        ))
        .map_err(|_| Ter::TEF_BAD_LEDGER)?
        .is_none()
    {
        return Err(Ter::TER_NO_ACCOUNT);
    }

    // A one-step pure issue/redeem is allowed through a global lock.  On a
    // multi-step path the source endpoint observes global+individual lock,
    // while the destination endpoint observes only its individual lock.
    // rippled #8478: on both endpoints a vault share also inherits the freeze
    // of the vault's underlying asset.
    if !(is_first && is_last) {
        let account = if is_first { src } else { dst };
        let locked = (is_first
            && crate::mptoken_helpers::is_global_frozen_mpt(view, issue)
                .map_err(|_| Ter::TEF_BAD_LEDGER)?)
            || crate::mptoken_helpers::is_individual_frozen_mpt(view, account, issue)
                .map_err(|_| Ter::TEF_BAD_LEDGER)?
            || crate::mptoken_helpers::is_vault_pseudo_account_frozen(view, account, issue, 0)
                .map_err(|_| Ter::TEF_BAD_LEDGER)?;
        if locked {
            return Err(Ter::TEC_LOCKED);
        }
    }

    if !offer_crossing
        && strand_deliver == Asset::MPTIssue(*issue)
        && *strand_src != issuer
        && *strand_dst != issuer
    {
        let transfer =
            crate::mptoken_helpers::can_transfer_mpt(view, issue, strand_src, strand_dst)
                .map_err(|_| Ter::TEF_BAD_LEDGER)?;
        if transfer != Ter::TES_SUCCESS {
            return Err(transfer);
        }
    }

    if offer_crossing && *dst != issuer {
        let key = protocol::mptoken_keylet_from_mptid(
            issue.mpt_id(),
            basics::base_uint::Uint160::from_void(dst.data()),
        );
        if view.read(key).map_err(|_| Ter::TEF_BAD_LEDGER)?.is_none() {
            let created = crate::mptoken_helpers::check_create_mpt(view, issue, dst)
                .map_err(|_| Ter::TEF_BAD_LEDGER)?;
            if created != Ter::TES_SUCCESS && created != Ter::TEC_DUPLICATE {
                return Err(created);
            }
        }
    }

    for account in [src, dst] {
        if *account != issuer {
            let auth_type = if offer_crossing {
                // Offer crossing may create the destination MPToken above;
                // rippled's holding-creating paths use WeakAuth rather than
                // weakening requireAuth's default Legacy contract.
                crate::mptoken_helpers::MPTAuthType::Weak
            } else {
                crate::mptoken_helpers::MPTAuthType::Legacy
            };
            let auth =
                crate::mptoken_helpers::require_auth_mpt_with_type(view, issue, account, auth_type)
                    .map_err(|_| Ter::TEF_BAD_LEDGER)?;
            if auth != Ter::TES_SUCCESS {
                return Err(auth);
            }
        }
    }

    let requested_value = requested.mpt().value().max(0);
    let issuing_with_fee = *src == issuer && previous_redeems;
    let rate = if issuing_with_fee {
        crate::mptoken_helpers::transfer_rate_mpt(view, issue.mpt_id())
            .map_err(|_| Ter::TEF_BAD_LEDGER)?
    } else {
        protocol::PARITY_RATE
    };
    // Reverse evaluation quotes a net destination amount. Cap it before the
    // rounded-up fee conversion, otherwise a representable net MPT amount can
    // produce an unrepresentable gross input at the issuance boundary.
    let requested_output = if reverse && issuing_with_fee {
        protocol::mpt_amount::mul_ratio(
            protocol::MPTAmount::from_value(protocol::MAX_MP_TOKEN_AMOUNT),
            protocol::QUALITY_ONE,
            rate.value,
            false,
        )
        .map_err(|_| Ter::TEC_INTERNAL)?
        .value()
        .min(requested_value)
    } else {
        requested_value
    };

    let (mut input_value, mut output_value) = if reverse {
        let input = if issuing_with_fee {
            protocol::multiply_round(
                &STAmount::from_mpt_amount(
                    sf("sfAmount"),
                    protocol::MPTAmount::from_value(requested_output),
                    *issue,
                ),
                rate,
                true,
            )
            .mpt()
            .value()
        } else {
            requested_output
        };
        (input, requested_output)
    } else {
        let output = if issuing_with_fee {
            protocol::divide_round(requested, rate, false).mpt().value()
        } else {
            requested_value
        };
        (requested_value, output)
    };

    let issuance = view
        .read(protocol::mpt_issuance_keylet_from_mptid(issue.mpt_id()))
        .map_err(|_| Ter::TEF_BAD_LEDGER)?
        .ok_or(Ter::TEC_OBJECT_NOT_FOUND)?;
    let available = if *src == issuer {
        // During reverse evaluation a preceding holder -> issuer endpoint will
        // redeem supply before this endpoint issues it again.  rippled quotes
        // that non-initial issuer endpoint against MaximumAmount rather than
        // today's issuance headroom, preventing a maxed-out issuance from
        // incorrectly making holder -> issuer -> holder strands dry.
        if is_first {
            crate::mptoken_helpers::available_mpt_amount(&issuance)
        } else {
            crate::mptoken_helpers::max_mpt_amount(&issuance)
        }
    } else {
        view.read(protocol::mptoken_keylet_from_mptid(
            issue.mpt_id(),
            basics::base_uint::Uint160::from_void(src.data()),
        ))
        .map_err(|_| Ter::TEF_BAD_LEDGER)?
        .map_or(0, |token| token.get_field_u64(sf("sfMPTAmount")) as i64)
    };
    if output_value > available && *src == issuer {
        output_value = available.max(0);
        input_value = if issuing_with_fee {
            let limited = STAmount::from_mpt_amount(
                sf("sfAmount"),
                protocol::MPTAmount::from_value(output_value),
                *issue,
            );
            protocol::multiply_round(&limited, rate, true).mpt().value()
        } else {
            output_value
        };
    } else if input_value > available && *src != issuer {
        input_value = available.max(0);
        output_value = input_value;
    }
    if input_value <= 0 || output_value <= 0 {
        return Ok((requested.zeroed(), requested.zeroed()));
    }

    let input = STAmount::from_mpt_amount(
        sf("sfAmount"),
        protocol::MPTAmount::from_value(input_value),
        *issue,
    );
    let output = STAmount::from_mpt_amount(
        sf("sfAmount"),
        protocol::MPTAmount::from_value(output_value),
        *issue,
    );
    let sent = ripple_state_helpers::account_send_allow_mpt_overflow(view, src, dst, &output);
    if sent != Ter::TES_SUCCESS {
        return Err(sent);
    }
    Ok((input, output))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectRunDirection {
    Reverse,
    Forward,
}

/// Returns whether a BookStep redeems (`true`) or issues (`false`).
/// Offer crossing sets `owner_pays_transfer_fee`, matching rippled's `Issues`;
/// payment books leave it clear, matching `Redeems`.
pub const fn book_step_redeems(owner_pays_transfer_fee: bool) -> bool {
    !owner_pays_transfer_fee
}

fn direct_qualities<V: ApplyView>(
    view: &mut V,
    src: &AccountID,
    dst: &AccountID,
    currency: protocol::Currency,
    debt_direction: crate::domain::ripple_calc::direct_step::DebtDirection,
    offer_crossing: bool,
    previous_redeems: bool,
    previous_line_quality_in: u32,
    has_previous_step: bool,
    is_last_step: bool,
) -> Result<(u32, u32), Ter> {
    use crate::domain::ripple_calc::direct_step::{DebtDirection, QualityDirection, get_quality};
    let (src_quality_out, mut dst_quality_in) = match debt_direction {
        DebtDirection::Redeems if !has_previous_step => {
            (protocol::QUALITY_ONE, protocol::QUALITY_ONE)
        }
        DebtDirection::Redeems => {
            let own_quality = if offer_crossing {
                crate::domain::ripple_calc::direct_step::offer_crossing_quality(
                    protocol::QUALITY_ONE,
                )
            } else {
                get_quality(view, src, dst, currency, QualityDirection::Out)
                    .map_err(|_| Ter::TEF_BAD_LEDGER)?
            };
            (
                previous_line_quality_in.max(own_quality),
                protocol::QUALITY_ONE,
            )
        }
        DebtDirection::Issues => {
            let src_quality = if previous_redeems {
                ripple_state_helpers::try_transfer_rate(view, src)
                    .map_err(|_| Ter::TEF_BAD_LEDGER)?
            } else {
                protocol::QUALITY_ONE
            };
            let dst_quality = if offer_crossing {
                crate::domain::ripple_calc::direct_step::offer_crossing_quality(
                    protocol::QUALITY_ONE,
                )
            } else {
                get_quality(view, dst, src, currency, QualityDirection::In)
                    .map_err(|_| Ter::TEF_BAD_LEDGER)?
            };
            (src_quality, dst_quality)
        }
    };
    if is_last_step && dst_quality_in > protocol::QUALITY_ONE {
        dst_quality_in = protocol::QUALITY_ONE;
    }
    Ok((src_quality_out, dst_quality_in))
}

/// rippled #8650 (`DirectIPaymentStep::maxFlow`, fixCleanup3_6_0): the strand
/// builder's `check()` only refuses an unauthorized line that is empty. A line
/// where `src` holds `dst`'s IOU passes it because redeeming needs no
/// authorization, but once that balance runs out the step would start issuing
/// `src`'s own IOU to `dst`, and a line where `dst` already holds `src`'s IOU
/// would keep growing. When the step issues and `dst` is not authorized to hold
/// `src`'s IOU, the step goes dry. Pseudo-accounts (e.g. an AMM account) are
/// treated as authorized, as in `requireAuth`. Offer-crossing direct steps are
/// not affected.
fn direct_payment_issue_unauthorized<V: ApplyView>(
    view: &V,
    src: &AccountID,
    dst: &AccountID,
    currency: protocol::Currency,
    debt_dir: crate::domain::ripple_calc::direct_step::DebtDirection,
) -> Result<bool, ViewError> {
    if debt_dir != crate::domain::ripple_calc::direct_step::DebtDirection::Issues
        || !view.rules().enabled(&protocol::fix_cleanup_3_6_0())
    {
        return Ok(false);
    }
    let auth = crate::domain::mptoken_helpers::require_auth_iou(
        view,
        Issue {
            currency,
            account: *src,
        },
        dst,
        crate::domain::mptoken_helpers::MPTAuthType::Strong,
    )?;
    if auth == Ter::TES_SUCCESS {
        return Ok(false);
    }
    let dst_is_pseudo = view
        .read(protocol::account_keylet(
            basics::base_uint::Uint160::from_void(dst.data()),
        ))?
        .is_some_and(|root| crate::is_pseudo_account(&root));
    Ok(!dst_is_pseudo)
}

/// Executes the arithmetic and no-fee ledger mutation of rippled's
/// `DirectStepI::{revImp,fwdImp}`.
fn execute_direct_step<V: ApplyView>(
    view: &mut V,
    src: &AccountID,
    dst: &AccountID,
    input: &STAmount,
    offer_crossing: bool,
    final_offer_crossing: bool,
    previous_redeems: bool,
    previous_line_quality_in: u32,
    has_previous_step: bool,
    is_last_step: bool,
    direction: DirectRunDirection,
    reverse_cache: Option<&StepAmounts>,
) -> Result<(STAmount, STAmount, STAmount), Ter> {
    if input.signum() <= 0 {
        return Ok((input.zeroed(), input.zeroed(), input.zeroed()));
    }

    if input.native() {
        let result = ripple_state_helpers::account_send(view, src, dst, input);
        if result != Ter::TES_SUCCESS {
            return Err(result);
        }
        return Ok((input.clone(), input.clone(), input.clone()));
    }

    let currency = input.issue().currency;
    let cached_src_to_dst = reverse_cache
        .and_then(|cache| cache.direct_src_to_dst.as_ref())
        .map(|amount| amount.amount().iou());
    let (max_flow, debt_dir) = if final_offer_crossing {
        // DirectIOfferCrossingStep::maxFlow: a final issuer-to-taker step
        // deliberately ignores a pre-existing trust-line limit. During the
        // forward pass rippled uses the exact reverse-cache srcToDst as its
        // desired amount, not the forward input.
        crate::domain::ripple_calc::direct_step::final_offer_crossing_max_flow(
            cached_src_to_dst.unwrap_or_else(|| input.iou()),
        )
    } else {
        let flow =
            crate::domain::ripple_calc::direct_step::max_payment_flow(view, src, dst, currency)
                .map_err(|_| Ter::TEF_BAD_LEDGER)?;
        if !offer_crossing
            && direct_payment_issue_unauthorized(view, src, dst, currency, flow.1)
                .map_err(|_| Ter::TEF_BAD_LEDGER)?
        {
            (protocol::IOUAmount::new(), flow.1)
        } else {
            flow
        }
    };
    if max_flow.is_zero() || max_flow.signum() <= 0 {
        return Ok((input.zeroed(), input.zeroed(), input.zeroed()));
    }

    let requested = input.iou();
    let step_issue = Issue {
        currency,
        account: if debt_dir == crate::domain::ripple_calc::direct_step::DebtDirection::Redeems {
            *dst
        } else {
            *src
        },
    };
    let (src_quality_out, dst_quality_in) = direct_qualities(
        view,
        src,
        dst,
        currency,
        debt_dir,
        offer_crossing,
        previous_redeems,
        previous_line_quality_in,
        has_previous_step,
        is_last_step,
    )?;

    let (consumed, mut delivered, mut src_to_dst) = match direction {
        DirectRunDirection::Reverse => {
            let wanted = crate::domain::mul_ratio::mul_ratio(
                requested,
                protocol::QUALITY_ONE,
                dst_quality_in,
                true,
            );
            let transfer = wanted.min(max_flow);
            let consumed = crate::domain::mul_ratio::mul_ratio(
                transfer,
                src_quality_out,
                protocol::QUALITY_ONE,
                true,
            );
            let delivered = if wanted <= max_flow {
                requested
            } else {
                crate::domain::mul_ratio::mul_ratio(
                    transfer,
                    dst_quality_in,
                    protocol::QUALITY_ONE,
                    false,
                )
            };
            (consumed, delivered, transfer)
        }
        DirectRunDirection::Forward => {
            let wanted = crate::domain::mul_ratio::mul_ratio(
                requested,
                protocol::QUALITY_ONE,
                src_quality_out,
                false,
            );
            let transfer = wanted.min(max_flow);
            let consumed = if wanted <= max_flow {
                requested
            } else {
                crate::domain::mul_ratio::mul_ratio(
                    transfer,
                    src_quality_out,
                    protocol::QUALITY_ONE,
                    true,
                )
            };
            let delivered = crate::domain::mul_ratio::mul_ratio(
                transfer,
                dst_quality_in,
                protocol::QUALITY_ONE,
                false,
            );
            (consumed, delivered, transfer)
        }
    };

    // `setCacheLimiting`: never let forward rounding exceed reverse.
    if let Some(cache) = reverse_cache {
        let cached_in = cache.input.amount().iou();
        let use_unbounded_forward_values = if consumed > cached_in {
            let difference = consumed - cached_in;
            let small_difference = protocol::IOUAmount::from_parts(1, -9)
                .expect("DirectStep small-difference constant");
            difference > small_difference
                && (consumed.exponent() != cached_in.exponent()
                    || cached_in.mantissa() == 0
                    || (consumed.mantissa() as f64 / cached_in.mantissa() as f64) > 1.01)
        } else {
            false
        };
        if !use_unbounded_forward_values {
            delivered = delivered.min(cache.output.amount().iou());
            let cached_transfer = cached_src_to_dst.ok_or(Ter::TEF_INTERNAL)?;
            src_to_dst = src_to_dst.min(cached_transfer);
        }
    }

    if consumed.signum() <= 0 || delivered.signum() <= 0 || src_to_dst.signum() <= 0 {
        return Ok((input.zeroed(), input.zeroed(), input.zeroed()));
    }
    let transfer = STAmount::from_iou_amount(sf("sfAmount"), src_to_dst, step_issue);
    let consumed = STAmount::from_iou_amount(sf("sfAmount"), consumed, step_issue);
    let delivered = STAmount::from_iou_amount(sf("sfAmount"), delivered, step_issue);
    let result = ripple_state_helpers::account_send(view, src, dst, &transfer);
    if result != Ter::TES_SUCCESS {
        return Err(result);
    }
    Ok((consumed, transfer, delivered))
}

fn execute_xrp_endpoint_fwd<V: ApplyView>(
    view: &mut V,
    account: &AccountID,
    is_last: bool,
    reserve_reduction: i32,
    input: &STAmount,
) -> Result<(STAmount, STAmount), Ter> {
    let drops = input.xrp().drops();
    if drops <= 0 {
        let zero = STAmount::from_xrp_amount(XRPAmount::from_drops(0));
        return Ok((zero.clone(), zero));
    }
    let actual_drops = if !is_last {
        drops.min(
            xrp_liquid(view, account, reserve_reduction).map_err(|_| Ter::TEF_BAD_LEDGER)?,
        )
    } else {
        drops
    };
    if actual_drops <= 0 {
        let zero = STAmount::from_xrp_amount(XRPAmount::from_drops(0));
        return Ok((zero.clone(), zero));
    }
    let sender = if is_last { xrp_account() } else { *account };
    let receiver = if is_last { *account } else { xrp_account() };
    let ter = ripple_state_helpers::transfer_xrp(
        view,
        &sender,
        &receiver,
        XRPAmount::from_drops(actual_drops),
    );
    if ter != Ter::TES_SUCCESS {
        return Err(ter);
    }
    // XRPEndpointStep is typed as XRPAmount in rippled.  Its reverse pass may
    // carry OfferCreate's internal kMaxNative sentinel, which is intentionally
    // larger than the network-serializable STAmount limit.  Keep that probe
    // value raw; the limiting forward pass constrains it before commit.
    let amount = STAmount::new_native(actual_drops.unsigned_abs(), actual_drops < 0);
    Ok((amount.clone(), amount))
}

/// rippled `xrpLiquid(view, id, ownerCountAdj)`: balance minus the reserve
/// for `confineOwnerCount(ownerCount, ownerCountAdj)` owners.
fn xrp_liquid<V: ApplyView>(
    view: &mut V,
    account: &AccountID,
    owner_count_adj: i32,
) -> Result<i64, ViewError> {
    let acct_keylet =
        protocol::account_keylet(basics::base_uint::Uint160::from_void(account.data()));
    let Some(sle) = view.peek(acct_keylet)? else {
        return Ok(0);
    };
    let balance = view
        .balance_hook_iou(
            *account,
            xrp_account(),
            sle.get_field_amount(sf("sfBalance")),
        )
        .xrp()
        .drops();
    let reserve = if crate::is_pseudo_account(&sle) {
        0
    } else {
        let owner_count = view
            .owner_count_hook(*account, crate::OwnerCounts::from_sle(&sle))
            .count();
        crate::effective_account_reserve_with_owner_count(
            view.fees(),
            &sle,
            owner_count,
            owner_count_adj,
            0,
        ) as i64
    };
    Ok((balance - reserve).max(0))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use protocol::{ApplyFlags, LedgerEntryType, STLedgerEntry};

    use super::*;
    use crate::{ApplyViewImpl, Ledger, RawView, ReadView};

    #[test]
    fn reverse_iou_book_input_uses_the_full_legal_amount_range() {
        let issuer = AccountID::from_array([0x41; 20]);
        let issue = Issue::new(protocol::currency_from_string("USD"), issuer);
        let unlimited = unlimited_amount(Asset::Issue(issue));

        assert_eq!(unlimited.mantissa(), protocol::ST_AMOUNT_MAX_MANTISSA);
        assert_eq!(unlimited.exponent(), protocol::ST_AMOUNT_MAX_OFFSET);
        assert!(
            unlimited > STAmount::new_with_asset(sf("sfAmount"), issue, u64::MAX / 2, 0, false,)
        );
    }

    #[test]
    fn reverse_book_output_forces_requested_value_when_remainder_normalizes_to_zero() {
        let issuer = AccountID::from_array([0x42; 20]);
        let issue = Issue::new(protocol::currency_from_string("USD"), issuer);
        let requested = STAmount::new_with_asset(
            sf("sfAmount"),
            issue,
            1_000_000_000_000_009,
            protocol::ST_AMOUNT_MIN_OFFSET,
            false,
        );
        let summed = STAmount::new_with_asset(
            sf("sfAmount"),
            issue,
            1_000_000_000_000_000,
            protocol::ST_AMOUNT_MIN_OFFSET,
            false,
        );

        assert_eq!((requested.clone() - summed.clone()).signum(), 0);
        assert_ne!(summed, requested);
        assert_eq!(reverse_book_output(&requested, summed), requested);
    }

    #[test]
    fn mpt_holder_to_holder_endpoints_allow_temporary_maximum_overflow() {
        let issuer = AccountID::from_array([0x51; 20]);
        let sender = AccountID::from_array([0x52; 20]);
        let receiver = AccountID::from_array([0x53; 20]);
        let issue = protocol::MPTIssue::new(protocol::make_mpt_id(1, issuer));
        let amount =
            STAmount::from_mpt_amount(sf("sfAmount"), protocol::MPTAmount::from_value(10), issue);
        let account = |id: AccountID| {
            let mut sle = STLedgerEntry::new(protocol::account_keylet(
                basics::base_uint::Uint160::from_void(id.data()),
            ));
            sle.set_account_id(sf("sfAccount"), id);
            sle.set_field_amount(
                sf("sfBalance"),
                STAmount::from_xrp_amount(XRPAmount::from_drops(100_000_000)),
            );
            sle.set_field_u32(sf("sfSequence"), 1);
            sle.set_field_u32(sf("sfOwnerCount"), 1);
            sle
        };
        let token = |holder: AccountID, balance: u64| {
            let mut sle = STLedgerEntry::new(protocol::mptoken_keylet_from_mptid(
                issue.mpt_id(),
                basics::base_uint::Uint160::from_void(holder.data()),
            ));
            sle.set_account_id(sf("sfAccount"), holder);
            sle.set_field_h192(sf("sfMPTokenIssuanceID"), issue.mpt_id());
            sle.set_field_u64(sf("sfMPTAmount"), balance);
            sle.set_field_u32(sf("sfFlags"), 0);
            sle.set_field_u64(sf("sfOwnerNode"), 0);
            sle
        };
        let mut issuance =
            STLedgerEntry::new(protocol::mpt_issuance_keylet_from_mptid(issue.mpt_id()));
        issuance.set_account_id(sf("sfIssuer"), issuer);
        issuance.set_field_u32(sf("sfSequence"), 1);
        issuance.set_field_u32(sf("sfFlags"), protocol::lsfMPTCanTransfer);
        issuance.set_field_u64(sf("sfOutstandingAmount"), 100);
        issuance.set_field_u64(sf("sfMaximumAmount"), 100);
        issuance.set_field_u64(sf("sfOwnerNode"), 0);

        let mut base = Ledger::from_ledger_seq_and_close_time(1, 1, false);
        base.set_rules(crate::Rules::new([protocol::feature_id("MPTokensV2")]));
        for sle in [
            account(issuer),
            account(sender),
            account(receiver),
            issuance,
            token(sender, 100),
            token(receiver, 0),
        ] {
            base.raw_insert(Arc::new(sle))
                .expect("seed MPT flow fixture");
        }
        let mut view = ApplyViewImpl::new(Arc::new(base), ApplyFlags::NONE);

        // Reverse endpoint order issues to the destination before the matching
        // source redemption. OutstandingAmount is temporarily 110, then the
        // holder-to-issuer endpoint restores it to MaximumAmount.
        let issued = execute_mpt_endpoint(
            &mut view,
            &issuer,
            &receiver,
            &issue,
            &amount,
            false,
            true,
            false,
            true,
            &sender,
            &receiver,
            Asset::MPTIssue(issue),
            true,
        )
        .expect("destination endpoint permits temporary overflow");
        assert_eq!(issued, (amount.clone(), amount.clone()));
        assert_eq!(
            view.read(protocol::mpt_issuance_keylet_from_mptid(issue.mpt_id()))
                .expect("read issuance")
                .expect("issuance exists")
                .get_field_u64(sf("sfOutstandingAmount")),
            110,
        );

        let redeemed = execute_mpt_endpoint(
            &mut view,
            &sender,
            &issuer,
            &issue,
            &amount,
            true,
            false,
            false,
            false,
            &sender,
            &receiver,
            Asset::MPTIssue(issue),
            true,
        )
        .expect("source endpoint redeems matching amount");
        assert_eq!(redeemed, (amount.clone(), amount.clone()));
        assert_eq!(
            view.read(protocol::mpt_issuance_keylet_from_mptid(issue.mpt_id()))
                .expect("read final issuance")
                .expect("issuance exists")
                .get_field_u64(sf("sfOutstandingAmount")),
            100,
        );
        assert_eq!(
            view.read(protocol::mptoken_keylet_from_mptid(
                issue.mpt_id(),
                basics::base_uint::Uint160::from_void(sender.data()),
            ))
            .expect("read sender token")
            .expect("sender token exists")
            .get_field_u64(sf("sfMPTAmount")),
            90,
        );
        assert_eq!(
            view.read(protocol::mptoken_keylet_from_mptid(
                issue.mpt_id(),
                basics::base_uint::Uint160::from_void(receiver.data()),
            ))
            .expect("read receiver token")
            .expect("receiver token exists")
            .get_field_u64(sf("sfMPTAmount")),
            10,
        );
    }

    #[test]
    fn direct_qualities_charge_each_transfer_fee_at_the_rippled_boundary() {
        use crate::domain::ripple_calc::direct_step::DebtDirection;

        let issuer = AccountID::from_array([0x31; 20]);
        let holder = AccountID::from_array([0x42; 20]);
        let currency = protocol::currency_from_string("USD");
        let mut issuer_root = STLedgerEntry::from_type_and_key(
            LedgerEntryType::AccountRoot,
            protocol::account_keylet(basics::base_uint::Uint160::from_void(issuer.data())).key,
        );
        issuer_root.set_field_u32(sf("sfTransferRate"), 1_005_000_000);
        let mut base = Ledger::from_ledger_seq_and_close_time(1, 1, false);
        base.raw_insert(Arc::new(issuer_root))
            .expect("seed issuer transfer rate");
        let mut view = ApplyViewImpl::new(Arc::new(base), ApplyFlags::NONE);

        // OfferCreate starts by redeeming holder IOUs into the issuer. In
        // rippled a first DirectStep has no previous step, so it is parity
        // quality and must not charge the issuer rate here.
        assert_eq!(
            direct_qualities(
                &mut view,
                &holder,
                &issuer,
                currency,
                DebtDirection::Redeems,
                true,
                false,
                protocol::QUALITY_ONE,
                false,
                false,
            )
            .expect("OfferCreate DirectStep qualities"),
            (protocol::QUALITY_ONE, protocol::QUALITY_ONE)
        );

        // A payment BookStep reports Redeems. The following issuer DirectStep
        // therefore charges the rate exactly once at its source-quality
        // boundary: gross input 1.005 becomes net output 1.0.
        assert_eq!(
            direct_qualities(
                &mut view,
                &issuer,
                &holder,
                currency,
                DebtDirection::Issues,
                false,
                true,
                protocol::QUALITY_ONE,
                true,
                true,
            )
            .expect("payment post-book DirectStep qualities"),
            (1_005_000_000, protocol::QUALITY_ONE)
        );
    }

    #[test]
    fn offer_crossing_direct_quality_preserves_redeeming_direction() {
        let src = AccountID::from_array([0x11; 20]);
        let dst = AccountID::from_array([0x22; 20]);
        let currency = protocol::currency_from_string("USD");
        let line_keylet = protocol::line(src, dst, currency);
        let mut line =
            STLedgerEntry::from_type_and_key(LedgerEntryType::RippleState, line_keylet.key);
        line.set_field_amount(
            sf("sfBalance"),
            STAmount::from_iou_amount(
                sf("sfAmount"),
                protocol::IOUAmount::from_parts(25, 0).expect("positive redeeming balance"),
                Issue::new(currency, src),
            ),
        );
        let mut base = Ledger::from_ledger_seq_and_close_time(1, 1, false);
        base.raw_insert(Arc::new(line)).expect("seed trust line");
        let mut view = ApplyViewImpl::new(Arc::new(base), ApplyFlags::NONE);
        let step = StepKind::Direct { src, dst, currency };
        let context = StepContext {
            strand_src: &src,
            strand_dst: &dst,
            strand_deliver: Asset::Issue(Issue::new(currency, dst)),
            offer_crossing: OfferCrossing::Yes,
            quality_threshold: None,
            self_cross_cancellation: None,
            amm_context: AmmContext::new(src, false),
            offer_usage: Rc::new(Cell::new(0)),
            step_inactive: Rc::new(Cell::new(false)),
            previous_redeems: Rc::new(Cell::new(false)),
            previous_line_quality_in: Rc::new(Cell::new(protocol::QUALITY_ONE)),
            has_previous_step: Rc::new(Cell::new(false)),
            previous_step_is_book: Rc::new(Cell::new(false)),
            previous_direct_src: Rc::new(Cell::new(None)),
            is_last_step: Rc::new(Cell::new(true)),
        };

        let (quality, redeeming) = step
            .quality_upper_bound(&mut view, false, &context)
            .expect("read Direct quality")
            .expect("Direct quality is available");
        assert_eq!(quality, quality_one());
        assert!(
            redeeming,
            "unit offer-crossing quality must retain debt direction"
        );
    }

    #[test]
    fn tagged_amount_rejects_cross_asset_send_max_comparison() {
        let issuer = AccountID::from_array([9; 20]);
        let usd = protocol::currency_from_string("USD");
        let required = StepAmount::new(STAmount::from_iou_amount(
            sf("sfAmount"),
            protocol::IOUAmount::from_parts(10, 0).expect("valid iou"),
            Issue::new(usd, issuer),
        ));
        let xrp_send_max = STAmount::from_xrp_amount(XRPAmount::from_drops(1_000_000));

        assert_eq!(required.greater_than(&xrp_send_max), None);
    }

    #[test]
    fn book_step_reaching_offer_cap_marks_strand_inactive() {
        let input = STAmount::from_xrp_amount(XRPAmount::from_drops(1));
        let output = STAmount::from_xrp_amount(XRPAmount::from_drops(1));
        assert!(!StepAmounts::book(input.clone(), output.clone(), 999).inactive);
        let capped = StepAmounts::book(input, output, 1000);
        assert!(capped.inactive);
        assert_eq!(capped.offers_used, 1000);
    }
}
