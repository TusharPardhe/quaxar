//! Full reference the reference source parity — DEX order book crossing.
//!
//! BookStep iterates offers in an order book and consumes them to convert
//! between two assets. Handles transfer fees, funding limits, quality thresholds.

use std::sync::Arc;

use crate::domain::flow_engine::SelfCrossCancellation;
use crate::domain::ripple_state_helpers;
use crate::{ApplyView, ViewError};
use basics;
use basics::{
    base_uint::{Uint160, Uint256},
    number::{NumberParts as RuntimeNumber, NumberRoundModeGuard, RoundingMode},
};
use protocol::{
    AccountID, Amounts, Asset, IOUAmount, MPTAmount, Quality, QualityFunction,
    QualityFunctionAmmTag, QualityFunctionClobLikeTag, STAmount, STLedgerEntry, Ter,
    get_field_by_symbol as sf,
};

/// `BookStep::kMaxOffersToConsume` in rippled.  Reaching the cap marks the
/// containing strand inactive; flow has a separate 1500-offer aggregate cap.
pub(crate) const MAX_OFFERS_TO_CONSUME: u32 = 1000;
const QUALITY_ONE: u32 = 1_000_000_000;

/// Book: represents an order book (pair of assets to trade)
#[derive(Debug, Clone)]
pub struct Book {
    pub r#in: Asset,
    pub out: Asset,
    pub domain: Option<Uint256>,
}

/// Quality uses XRPL's reversed stored-rate ordering; `>=` means an offer is
/// at least as favorable to the taker as the requested threshold.
pub(crate) fn quality_satisfies_threshold(
    offer_quality: Quality,
    threshold: Option<Quality>,
) -> bool {
    threshold.is_none_or(|minimum| offer_quality >= minimum)
}

fn rejects_step_quality(enforce: bool, offer_quality: Quality, threshold: Option<Quality>) -> bool {
    enforce && !quality_satisfies_threshold(offer_quality, threshold)
}

fn effective_strand_dst<'a>(
    strand_dst: Option<&'a AccountID>,
    taker: Option<&'a AccountID>,
) -> Option<&'a AccountID> {
    strand_dst.or(taker)
}

fn accepts_step_quality(first: &mut Option<Quality>, candidate: Quality) -> bool {
    match *first {
        Some(quality) => quality == candidate,
        None => {
            *first = Some(candidate);
            true
        }
    }
}

/// One offer paired with the quality encoded by the traversed directory root.
/// BookTip gets this from `firstPage`, not from the offer's sfBookDirectory:
/// before fixCleanup3_2_0 a permissioned offer may retain its open-book pointer
/// while being visited through a domain book's different quality root.
struct TraversedOffer {
    sle: STLedgerEntry,
    quality: Quality,
}

/// OfferStream also steps over directory indexes whose Offer SLE is missing.
/// Keep those holes in traversal order so execution can erase and count them
/// at the same point rippled does.
enum TraversedBookEntry {
    Offer(TraversedOffer),
    Missing {
        directory_page: protocol::Keylet,
        offer_key: basics::base_uint::Uint256,
        quality: Quality,
    },
}

impl TraversedBookEntry {
    /// BookTip exposes the traversed directory quality even when its current
    /// offer SLE is missing. Estimation must therefore not discard a hole.
    fn quality(&self) -> Quality {
        match self {
            Self::Offer(offer) => offer.quality,
            Self::Missing { quality, .. } => *quality,
        }
    }
}

fn insert_sorted_amount(amounts: &mut Vec<STAmount>, amount: STAmount) {
    let index = amounts.partition_point(|saved| saved <= &amount);
    amounts.insert(index, amount);
}

/// rippled BookStep `sum` with `checkedStepAdd` (578224f2e6, 5bdfe63291):
/// `None` when an integral aggregate overflows, or an issued aggregate
/// overflows and `check_iou` (fixCleanup3_5_0) is set. rippled throws
/// FlowException(tecPATH_DRY).
fn sum_sorted_amounts(amounts: &[STAmount], zero: &STAmount, check_iou: bool) -> Option<STAmount> {
    let Some((first, rest)) = amounts.split_first() else {
        return Some(zero.zeroed());
    };
    rest.iter().try_fold(first.clone(), |sum, amount| {
        protocol::checked_step_add(&sum, amount, check_iou)
    })
}

/// rippled `BookStep` `qualityThreshold(lobQuality)`. Only
/// `BookOfferCrossingStep` drops the CLOB tip target (single path, limit
/// above the tip) so the AMM is not blocked by a worse CLOB offer;
/// `BookPaymentStep` always targets the tip. In quaxar the book step's
/// `owner_pays_transfer_fee` is set exactly for offer crossing.
fn amm_target_quality(
    clob: Option<Quality>,
    threshold: Option<Quality>,
    multi_path: bool,
    offer_crossing: bool,
) -> Option<Quality> {
    match (clob, threshold) {
        (Some(tip), Some(limit)) if offer_crossing && !multi_path && limit > tip => None,
        (tip, _) => tip,
    }
}

fn is_self_crossing_offer(
    remove_self_crossing: bool,
    strand_src: Option<&AccountID>,
    strand_dst: Option<&AccountID>,
    owner: &AccountID,
    offer_quality: Quality,
    quality_threshold: Option<Quality>,
) -> bool {
    remove_self_crossing
        && strand_src.is_some_and(|source| source == owner)
        && strand_dst.is_some_and(|destination| destination == owner)
        && quality_threshold
            .is_some_and(|threshold| quality_satisfies_threshold(offer_quality, Some(threshold)))
}

fn offer_owner_authorized<V: ApplyView>(
    view: &V,
    asset: &Asset,
    owner: &AccountID,
) -> Result<bool, ViewError> {
    match asset {
        Asset::Issue(issue) if issue.native() || issue.issuer() == *owner => Ok(true),
        Asset::Issue(issue) => {
            let issuer_id =
                Uint160::from_slice(issue.issuer().data()).expect("account width should match");
            let Some(issuer) = view.read(protocol::account_keylet(issuer_id))? else {
                return Ok(false);
            };
            if !issuer.is_flag(protocol::lsfRequireAuth) {
                return Ok(true);
            }
            let Some(line) = view.read(protocol::line(*owner, issue.issuer(), issue.currency))?
            else {
                return Ok(false);
            };
            let flag = if *owner > issue.issuer() {
                protocol::lsfLowAuth
            } else {
                protocol::lsfHighAuth
            };
            if line.is_flag(flag) {
                return Ok(true);
            }
            // fixCleanup3_4_0 makes every metadata-marked pseudo account
            // implicitly authorized for IOUs, matching generic requireAuth.
            if view.rules().enabled(&protocol::fix_cleanup_3_4_0())
                && view
                    .read(protocol::account_keylet(Uint160::from_void(owner.data())))?
                    .is_some_and(|account| crate::is_pseudo_account(&account))
            {
                return Ok(true);
            }
            Ok(false)
        }
        Asset::MPTIssue(issue) => crate::mptoken_helpers::require_auth_mpt_with_type(
            view,
            issue,
            owner,
            crate::mptoken_helpers::MPTAuthType::Weak,
        )
        .map(|ter| ter == Ter::TES_SUCCESS),
    }
}

/// rippled OfferStream `lpTokenPoolAssets` (9660c6069a): the pool assets of
/// a book side that is an AMM's LPToken, resolved once per step. `Ok(None)`
/// for any other asset or without fixCleanup3_5_0; `Err` (tecINTERNAL) if the
/// LPToken issuer's AMM is missing.
type LpTokenPoolAssets = Result<Option<(Asset, Asset)>, Ter>;

fn lp_token_pool_assets<V: ApplyView>(
    view: &V,
    asset: Asset,
) -> Result<LpTokenPoolAssets, ViewError> {
    if !view.rules().enabled(&protocol::fix_cleanup_3_5_0()) {
        return Ok(Ok(None));
    }
    match asset {
        Asset::Issue(issue) if !issue.native() => {
            crate::mptoken_helpers::get_lp_token_pool_assets(view, &issue)
        }
        _ => Ok(Ok(None)),
    }
}

/// rippled OfferStream `lpTokenAuthorized` (9660c6069a, 0641a6607a): the
/// owner of an offer on an LPToken book side must be authorized for both
/// pool assets, judged in the strand's base view (`cancelView_`).
fn lp_token_offer_owner_authorized<V: ApplyView>(
    view: &V,
    owner: &AccountID,
    pool_assets: &LpTokenPoolAssets,
) -> Result<bool, ViewError> {
    match pool_assets {
        Err(_) => Ok(false),
        Ok(None) => Ok(true),
        Ok(Some(pool_assets)) => {
            let cancel_view = crate::StrandBaseView::new(view);
            Ok(crate::mptoken_helpers::check_lp_token_pool_authorization(
                &cancel_view,
                owner,
                pool_assets,
            )? == Ter::TES_SUCCESS)
        }
    }
}

fn offer_owner_deep_frozen<V: ApplyView>(
    view: &V,
    asset: Asset,
    owner: &AccountID,
) -> Result<bool, ViewError> {
    match asset {
        Asset::Issue(issue) if issue.native() || issue.issuer() == *owner => Ok(false),
        Asset::Issue(issue) => Ok(view
            .read(protocol::line(*owner, issue.issuer(), issue.currency))?
            .is_some_and(|line| {
                line.is_flag(protocol::lsfLowDeepFreeze)
                    || line.is_flag(protocol::lsfHighDeepFreeze)
            })),
        // A locked MPT cannot send or receive, so its ordinary frozen state is
        // the MPT equivalent of IOU deep freeze.
        Asset::MPTIssue(issue) => crate::mptoken_helpers::is_frozen_mpt(view, owner, &issue),
    }
}

fn domain_offer_error(
    fix_cleanup_3_4_0: bool,
    book_domain: Option<Uint256>,
    offer_domain: Option<Uint256>,
) -> Option<Ter> {
    (fix_cleanup_3_4_0 && book_domain.is_some() && offer_domain != book_domain)
        .then_some(Ter::TEC_INTERNAL)
}

fn amm_quality_estimation_allowed(book_domain: Option<Uint256>, fix_cleanup_3_3_0: bool) -> bool {
    book_domain.is_none() || !fix_cleanup_3_3_0
}

fn offer_owner_mpt_dex_allowed<V: ApplyView>(
    view: &V,
    book: &Book,
    owner: &AccountID,
    has_previous_step: bool,
    previous_step_is_book: bool,
    strand_dst: Option<&AccountID>,
    strand_deliver: Asset,
) -> Result<bool, ViewError> {
    if let Asset::MPTIssue(issue) = book.r#in {
        let input_allowed = match mpt_input_owner_policy(
            has_previous_step,
            previous_step_is_book,
            issue.issuer() == *owner,
        ) {
            MptInputOwnerPolicy::Allow => true,
            MptInputOwnerPolicy::FreezeOnly => {
                !crate::mptoken_helpers::is_frozen_mpt(view, owner, &issue)?
            }
            MptInputOwnerPolicy::FreezeAndTransfer => {
                !crate::mptoken_helpers::is_frozen_mpt(view, owner, &issue)?
                    && crate::mptoken_helpers::can_transfer_mpt(view, &issue, owner, owner)?
                        == Ter::TES_SUCCESS
            }
        };
        if !input_allowed {
            return Ok(false);
        }
    }

    if let Asset::MPTIssue(issue) = book.out {
        let final_delivery_to_issuer = strand_deliver == book.out
            && strand_dst.is_some_and(|destination| *destination == issue.issuer());
        if mpt_output_requires_transfer(final_delivery_to_issuer, issue.issuer() == *owner)
            && crate::mptoken_helpers::can_transfer_mpt(view, &issue, owner, owner)?
                != Ter::TES_SUCCESS
        {
            return Ok(false);
        }
    }

    Ok(true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MptInputOwnerPolicy {
    Allow,
    FreezeOnly,
    FreezeAndTransfer,
}

fn mpt_input_owner_policy(
    has_previous_step: bool,
    previous_step_is_book: bool,
    owner_is_issuer: bool,
) -> MptInputOwnerPolicy {
    if !has_previous_step || owner_is_issuer {
        MptInputOwnerPolicy::Allow
    } else if previous_step_is_book {
        MptInputOwnerPolicy::FreezeOnly
    } else {
        MptInputOwnerPolicy::FreezeAndTransfer
    }
}

fn mpt_output_requires_transfer(final_delivery_to_issuer: bool, owner_is_issuer: bool) -> bool {
    !final_delivery_to_issuer && !owner_is_issuer
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SmallOfferDisposition {
    Keep,
    RemoveIfFundingUnchanged,
    RemovePermanently,
}

/// rippled `OfferStream::step`:
/// `try { shouldRmSmallIncreasedQOffer() } catch (std::overflow_error&) {
/// if (MPTokensV2) permRmOffer; else throw; }`. Only an overflow_error under
/// MPTokensV2 removes the offer. Every other exception (for example the
/// runtime_error "Native currency amount out of range") propagates out of
/// flow, where RippleCalc / flowCross turn it into tecINTERNAL.
fn small_offer_exception_disposition(
    payload: Box<dyn std::any::Any + Send>,
    mptokens_v2: bool,
) -> SmallOfferDisposition {
    if mptokens_v2 && basics::contract::exception_kind(payload.as_ref()).is_overflow() {
        SmallOfferDisposition::RemovePermanently
    } else {
        basics::contract::rethrow(payload)
    }
}

fn minimum_positive_for(asset: Asset) -> STAmount {
    match asset {
        Asset::Issue(issue) if issue.native() => {
            STAmount::from_xrp_amount(protocol::XRPAmount::min_positive_amount())
        }
        Asset::Issue(issue) => {
            STAmount::from_iou_amount(sf("sfAmount"), IOUAmount::min_positive_amount(), issue)
        }
        Asset::MPTIssue(issue) => {
            STAmount::from_mpt_amount(sf("sfAmount"), MPTAmount::min_positive_amount(), issue)
        }
    }
}

/// rippled `TOfferStreamBase::shouldRmSmallIncreasedQOffer`. `offer_quality`
/// is the book-directory (tip) quality the `TOffer` was built with, not the
/// ratio of the offer's current amounts: after a partial fill the remaining
/// amounts can round to a worse ratio than the directory quality, and that
/// difference is exactly what marks a tiny offer for removal.
fn small_increased_quality_offer_disposition(
    taker_pays: &STAmount,
    taker_gets: &STAmount,
    offer_quality: Quality,
    owner_funds: &STAmount,
    owner: &AccountID,
    mptokens_v2: bool,
) -> SmallOfferDisposition {
    if !taker_pays.integral() && taker_gets.integral() {
        return SmallOfferDisposition::Keep;
    }
    if !taker_pays.integral()
        && !taker_gets.integral()
        && crate::domain::amm_helpers::stamount_as_number(taker_pays)
            >= crate::domain::amm_helpers::stamount_as_number(taker_gets)
    {
        return SmallOfferDisposition::Keep;
    }

    let issuer_has_unlimited_funds =
        matches!(taker_gets.asset(), Asset::Issue(issue) if issue.issuer() == *owner);
    let effective = if !issuer_has_unlimited_funds && owner_funds < taker_gets {
        let amounts = Amounts::new(taker_pays.clone(), taker_gets.clone());
        match basics::contract::try_catch(|| {
            offer_quality.ceil_out_strict(&amounts, owner_funds, false)
        }) {
            Ok(amounts) => amounts,
            Err(payload) => return small_offer_exception_disposition(payload, mptokens_v2),
        }
    } else {
        Amounts::new(taker_pays.clone(), taker_gets.clone())
    };

    if effective.r#in.signum() <= 0 || effective.out.signum() <= 0 {
        return SmallOfferDisposition::RemoveIfFundingUnchanged;
    }
    if effective.r#in > minimum_positive_for(taker_pays.asset()) {
        return SmallOfferDisposition::Keep;
    }
    (Quality::from_amounts(&effective) < offer_quality)
    .then_some(SmallOfferDisposition::RemoveIfFundingUnchanged)
    .unwrap_or(SmallOfferDisposition::Keep)
}

/// Result of consuming offers from a book
#[derive(Debug, Clone)]
pub struct BookStepResult {
    pub amount_in: STAmount,
    pub amount_out: STAmount,
    pub offers_consumed: u32,
    pub ter: Ter,
}

/// Direction of a BookStep evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookStepPass {
    Forward,
    Reverse,
    /// Reconciliation-only: apply `limitStepOut` without a following input cap.
    OutputOnly,
}

/// Exact execution policy supplied by a flow `BookStep`.
#[derive(Debug, Clone)]
pub struct BookStepOptions<'a> {
    pub pass: BookStepPass,
    /// Reverse-pass input cache used only by forward reconciliation.
    pub reverse_input: Option<STAmount>,
    pub owner_pays_transfer_fee: bool,
    pub taker: Option<&'a AccountID>,
    pub quality_threshold: Option<Quality>,
    /// Only direct/default OfferCreate crossing may delete a self offer at
    /// the current executable tip. Other paths leave it untouched.
    pub remove_self_crossing: bool,
    /// Cancellation-only accumulator for eligible direct self-cross offers.
    /// It is intentionally separate from the value-flow sandbox.
    pub self_cross_cancellation: Option<SelfCrossCancellation>,
    pub amm_context: Option<crate::domain::flow_engine::AmmContext>,
    /// rippled's debt direction of the preceding strand step.
    pub previous_redeems: bool,
    pub has_previous_step: bool,
    pub previous_step_is_book: bool,
    /// `prevStep->directStepSrcAcct()` (DirectStepI / MPTEndpointStep source).
    pub previous_direct_src: Option<AccountID>,
    /// Actual strand endpoint used by BookStep::rate. This is distinct from
    /// the transaction/taker account used for AMM auction fees and self-cross.
    pub strand_dst: Option<&'a AccountID>,
    pub strand_deliver: Option<Asset>,
    /// BookOfferCrossingStep checks its local threshold only on default path.
    pub enforce_quality_threshold: bool,
    /// The reverse pass runs with an unbounded input (a flow strand's
    /// `revImp`). rippled's `revImp` limits an IOU offer by output only, so
    /// the input sum can exceed the representable range (rippled 5bdfe63291:
    /// `checkedStepAdd` then fails the strand). Without it the input is
    /// capped at the caller's `max_in`.
    pub reverse_input_unbounded: bool,
}

/// Execute a book step using the historical call signature. New flow code
/// should use `execute_book_step_with_options` so self-crossing policy is
/// explicit rather than inferred from a non-null taker.
pub fn execute_book_step<V: ApplyView>(
    view: &mut V,
    book: &Book,
    max_in: &STAmount,
    max_out: &STAmount,
    owner_pays_transfer_fee: bool,
    taker: Option<&AccountID>,
    quality_threshold: Option<Quality>,
) -> BookStepResult {
    execute_book_step_with_options(
        view,
        book,
        max_in,
        max_out,
        BookStepOptions {
            // This compatibility entry point historically used the
            // output-limited consumption order of `revImp`.
            pass: BookStepPass::Reverse,
            reverse_input: None,
            owner_pays_transfer_fee,
            taker,
            quality_threshold,
            remove_self_crossing: false,
            self_cross_cancellation: None,
            amm_context: None,
            previous_redeems: false,
            has_previous_step: false,
            previous_step_is_book: false,
            previous_direct_src: None,
            strand_dst: taker,
            strand_deliver: Some(max_out.asset()),
            enforce_quality_threshold: true,
            reverse_input_unbounded: false,
        },
    )
}

/// Execute a book step: consume the best same-quality CLOB liquidity and an
/// AMM synthetic offer only when it satisfies the same threshold.
pub fn execute_book_step_with_options<V: ApplyView>(
    view: &mut V,
    book: &Book,
    max_in: &STAmount,
    max_out: &STAmount,
    options: BookStepOptions<'_>,
) -> BookStepResult {
    let reverse_input = options.reverse_input.as_ref().unwrap_or(max_in);
    // An IOU input is never limited by a flow strand's reverse pass.
    let consumption_pass = match (options.pass, book.r#in) {
        (BookStepPass::Reverse, Asset::Issue(issue))
            if options.reverse_input_unbounded && !issue.native() =>
        {
            BookStepPass::OutputOnly
        }
        (pass, _) => pass,
    };
    let owner_pays_transfer_fee = options.owner_pays_transfer_fee;
    let taker = options.taker;
    let quality_threshold = options.quality_threshold;
    let remove_self_crossing = options.remove_self_crossing;
    let self_cross_cancellation = options.self_cross_cancellation;
    let amm_context = options.amm_context.unwrap_or_else(|| {
        crate::domain::flow_engine::AmmContext::new(taker.copied().unwrap_or_default(), false)
    });
    let mut total_in = max_in.zeroed();
    let mut total_out = max_out.zeroed();
    // rippled retains every CLOB and synthetic-AMM contribution in
    // flat_multisets and re-sums from smallest to largest. IOU addition is
    // finite-precision and therefore order-sensitive.
    let mut saved_ins = Vec::with_capacity(64);
    let mut saved_outs = Vec::with_capacity(64);
    let mut offers_consumed: u32 = 0;
    let mut remaining_in = max_in.clone();
    let fix_reduced_offers_v2 = view
        .rules()
        .enabled(&protocol::feature_id("fixReducedOffersV2"));

    macro_rules! remove_offer_or_return {
        ($offer:expr) => {{
            let ter = remove_consumed_offer(view, $offer);
            if ter != Ter::TES_SUCCESS {
                return BookStepResult {
                    amount_in: total_in,
                    amount_out: total_out,
                    offers_consumed,
                    ter,
                };
            }
        }};
    }
    // rippled 7307ec8041: with more than one strand active the strands were
    // ranked by the raw book tip, and a ranked strand fills only at that
    // quality. `perm_removed` mirrors `!offers.permToRemove().empty()`.
    let strands_ranked =
        amm_context.multi_path() && view.rules().enabled(&protocol::fix_cleanup_3_5_0());
    let mut perm_removed = false;
    let mut raw_tip_quality: Option<Quality> = None;
    let mut ranked_quality: Option<Quality> = None;
    // `offers.permRmOffer(key)`.
    macro_rules! record_perm {
        ($offer_sle:expr) => {{
            perm_removed = true;
            if let Some(removable) = &self_cross_cancellation {
                removable.record(*$offer_sle.key());
            }
        }};
    }
    // rippled #8772 `offers.rmSelfCrossedOffer(key)`.
    macro_rules! record_self_crossed {
        ($offer_sle:expr) => {{
            perm_removed = true;
            if let Some(removable) = &self_cross_cancellation {
                removable.record_self_crossed(*$offer_sle.key());
            }
        }};
    }
    // OfferStream removes an unfunded or tiny reduced offer permanently only
    // when the owner's funds equal those in the strand's base view
    // (`ownerFundsUnchanged`). The permanent set itself is resolved when the
    // strand ends; a ranked strand needs to know now whether it grew.
    macro_rules! record_if_funding_unchanged {
        ($offer_sle:expr, $owner:expr, $taker_gets:expr, $funds:expr) => {{
            if strands_ranked && !perm_removed {
                let mut base = crate::StrandBaseView::new(&*view);
                match get_owner_funds(&mut base, $owner, $taker_gets) {
                    Ok(base_funds) => {
                        if base_funds == *$funds {
                            perm_removed = true;
                        }
                    }
                    Err(_) => {
                        return BookStepResult {
                            amount_in: total_in,
                            amount_out: total_out,
                            offers_consumed,
                            ter: Ter::TEF_BAD_LEDGER,
                        };
                    }
                }
            }
            if let Some(removable) = &self_cross_cancellation {
                removable.record_if_funding_unchanged(*$offer_sle.key(), $funds.clone());
            }
        }};
    }
    // rippled #8468 `tryConsumeOffer`: under MPTokensV2 an overflow while
    // consuming an offer fails the strand with FlowException(tecINTERNAL);
    // without it the exception propagates as before.
    let consume_overflow_is_flow_error =
        view.rules().enabled(&protocol::feature_id("MPTokensV2"));
    macro_rules! try_consume_offer {
        ($body:expr) => {{
            match basics::contract::try_catch(|| $body) {
                Ok(ter) => ter,
                Err(payload) => {
                    if consume_overflow_is_flow_error
                        && basics::contract::exception_kind(payload.as_ref()).is_overflow()
                    {
                        return BookStepResult {
                            amount_in: total_in,
                            amount_out: total_out,
                            offers_consumed,
                            ter: Ter::TEC_INTERNAL,
                        };
                    }
                    basics::contract::rethrow(payload)
                }
            }
        }};
    }
    // rippled FlowException(tecPATH_DRY) from checkedStepAdd on overflow.
    // 5bdfe63291: issued-currency sums are checked only under fixCleanup3_5_0.
    let check_iou = view.rules().enabled(&protocol::fix_cleanup_3_5_0());
    macro_rules! sum_or_dry {
        ($amounts:expr, $zero:expr) => {{
            match sum_sorted_amounts($amounts, $zero, check_iou) {
                Some(sum) => sum,
                None => {
                    return BookStepResult {
                        amount_in: total_in,
                        amount_out: total_out,
                        offers_consumed,
                        ter: Ter::TEC_PATH_DRY,
                    };
                }
            }
        }};
    }
    macro_rules! update_or_return {
        ($entry:expr) => {{
            if view.update($entry).is_err() {
                return BookStepResult {
                    amount_in: total_in,
                    amount_out: total_out,
                    offers_consumed,
                    ter: Ter::TEF_BAD_LEDGER,
                };
            }
        }};
    }

    // Get transfer rates
    // For payment context (owner_pays_transfer_fee=false): tr_in = QUALITY_ONE because
    // the sender→issuer transfer rate is handled separately by the payment wrapper.
    // For OfferCreate context (owner_pays_transfer_fee=true): apply transfer rates,
    // but reference rate(sb, issue, dst) returns QUALITY_ONE when dst == issue.getIssuer().
    // The "dst" in OfferCreate context is the taker (offer creator).
    for asset in [&book.r#in, &book.out] {
        let ter = match crate::mptoken_helpers::can_trade(view, asset) {
            Ok(ter) => ter,
            Err(_) => Ter::TEF_BAD_LEDGER,
        };
        if ter != Ter::TES_SUCCESS {
            return BookStepResult {
                amount_in: total_in,
                amount_out: total_out,
                offers_consumed,
                ter,
            };
        }
    }

    // rippled 9660c6069a: TOfferStreamBase resolves each LPToken book side
    // when the stream is constructed.
    let (lp_token_in, lp_token_out) = match (
        lp_token_pool_assets(view, book.r#in),
        lp_token_pool_assets(view, book.out),
    ) {
        (Ok(lp_in), Ok(lp_out)) => (lp_in, lp_out),
        _ => {
            return BookStepResult {
                amount_in: total_in,
                amount_out: total_out,
                offers_consumed,
                ter: Ter::TEF_BAD_LEDGER,
            };
        }
    };
    let lp_token_check = view.rules().enabled(&protocol::fix_cleanup_3_5_0());
    macro_rules! lp_token_owner_authorized_or_return {
        ($owner:expr) => {{
            if !lp_token_check {
                true
            } else {
                match (
                    lp_token_offer_owner_authorized(view, $owner, &lp_token_in),
                    lp_token_offer_owner_authorized(view, $owner, &lp_token_out),
                ) {
                    (Ok(authorized_in), Ok(authorized_out)) => authorized_in && authorized_out,
                    _ => {
                        return BookStepResult {
                            amount_in: total_in,
                            amount_out: total_out,
                            offers_consumed,
                            ter: Ter::TEF_BAD_LEDGER,
                        };
                    }
                }
            }
        }};
    }

    let strand_dst = effective_strand_dst(options.strand_dst, taker);
    let strand_deliver = options.strand_deliver.unwrap_or_else(|| max_out.asset());
    let tr_in = if options.previous_redeems {
        match transfer_rate_for_asset(view, book.r#in, strand_dst, strand_deliver) {
            Ok(rate) => rate,
            Err(_) => {
                return BookStepResult {
                    amount_in: total_in,
                    amount_out: total_out,
                    offers_consumed,
                    ter: Ter::TEF_BAD_LEDGER,
                };
            }
        }
    } else {
        QUALITY_ONE
    };
    let tr_out = if owner_pays_transfer_fee {
        match transfer_rate_for_asset(view, book.out, strand_dst, strand_deliver) {
            Ok(rate) => rate,
            Err(_) => {
                return BookStepResult {
                    amount_in: total_in,
                    amount_out: total_out,
                    offers_consumed,
                    ter: Ter::TEF_BAD_LEDGER,
                };
            }
        }
    } else {
        QUALITY_ONE
    };

    // Iterate offers in the book directory
    // We use get_book_offers which reads from the offer directory.
    // FlowOfferStream reads the book lazily: one quality directory and page
    // at a time, only as far as the step actually advances.
    let mut cursor = BookOfferCursor::new(book, MAX_OFFERS_TO_CONSUME);

    // FlowOfferStream removes malformed, unauthorized-domain and unfunded
    // entries before exposing tip(). Do the same discovery cleanup before
    // asking AMMLiquidity to compete with that tip. Stop discovery at the
    // first valid offer: later entries must not be cleaned if AMM execution
    // ends this step before FlowOfferStream advances to them.
    let mut offers = Vec::with_capacity(1);
    let mut found_tip = false;
    while !found_tip {
        let entry = match cursor.next(view) {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(_) => {
                return BookStepResult {
                    amount_in: total_in,
                    amount_out: total_out,
                    offers_consumed,
                    ter: Ter::TEF_BAD_LEDGER,
                };
            }
        };
        // rippled 7307ec8041 `rawTipQuality_`: the quality of the first
        // directory entry stepped over, usable offer or not.
        if raw_tip_quality.is_none() {
            raw_tip_quality = Some(entry.quality());
        }
        let traversed = match entry {
            TraversedBookEntry::Offer(offer) => offer,
            TraversedBookEntry::Missing {
                directory_page,
                offer_key,
                ..
            } => {
                if erase_dangling_offer_index(view, directory_page, offer_key).is_err() {
                    return BookStepResult {
                        amount_in: total_in,
                        amount_out: total_out,
                        offers_consumed,
                        ter: Ter::TEF_BAD_LEDGER,
                    };
                }
                offers_consumed += 1;
                continue;
            }
        };
        let offer_sle = traversed.sle;
        let offer_quality = traversed.quality;
        let taker_pays = offer_sle.get_field_amount(sf("sfTakerPays"));
        let taker_gets = offer_sle.get_field_amount(sf("sfTakerGets"));
        if offer_sle.is_field_present(sf("sfExpiration"))
            && offer_sle.get_field_u32(sf("sfExpiration")) <= view.parent_close_time().as_seconds()
        {
            record_perm!(offer_sle);
            remove_offer_or_return!(&offer_sle);
            offers_consumed += 1;
            continue;
        }
        if taker_pays.signum() <= 0 || taker_gets.signum() <= 0 {
            record_perm!(offer_sle);
            remove_offer_or_return!(&offer_sle);
            offers_consumed += 1;
            continue;
        }
        let offer_owner = offer_sle.get_account_id(sf("sfAccount"));
        let input_deep_frozen = match offer_owner_deep_frozen(view, book.r#in, &offer_owner) {
            Ok(frozen) => frozen,
            Err(_) => {
                return BookStepResult {
                    amount_in: total_in,
                    amount_out: total_out,
                    offers_consumed,
                    ter: Ter::TEF_BAD_LEDGER,
                };
            }
        };
        if input_deep_frozen {
            record_perm!(offer_sle);
            remove_offer_or_return!(&offer_sle);
            offers_consumed += 1;
            continue;
        }
        // rippled 9660c6069a/0641a6607a: an owner not authorized for an
        // LPToken's pool assets may neither receive nor give the LPToken.
        if !lp_token_owner_authorized_or_return!(&offer_owner) {
            record_perm!(offer_sle);
            remove_offer_or_return!(&offer_sle);
            offers_consumed += 1;
            continue;
        }
        let offer_domain = offer_sle
            .is_field_present(sf("sfDomainID"))
            .then(|| offer_sle.get_field_h256(sf("sfDomainID")));
        if let Some(ter) = domain_offer_error(
            view.rules().enabled(&protocol::fix_cleanup_3_4_0()),
            book.domain,
            offer_domain,
        ) {
            return BookStepResult {
                amount_in: total_in,
                amount_out: total_out,
                offers_consumed,
                ter,
            };
        }
        if offer_sle.is_field_present(sf("sfDomainID"))
            && (!view.rules().enabled(&protocol::fix_cleanup_3_3_0()) || book.domain.is_some())
        {
            let offer_domain = offer_sle.get_field_h256(sf("sfDomainID"));
            let offer_in_domain = match crate::permissioned_dex_helpers::offer_in_domain(
                &*view,
                offer_sle.key(),
                &offer_domain,
            ) {
                Ok(in_domain) => in_domain,
                Err(_) => {
                    return BookStepResult {
                        amount_in: total_in,
                        amount_out: total_out,
                        offers_consumed,
                        ter: Ter::TEF_BAD_LEDGER,
                    };
                }
            };
            if !offer_in_domain {
                record_perm!(offer_sle);
                remove_offer_or_return!(&offer_sle);
                offers_consumed += 1;
                continue;
            }
        }
        let owner_funds = match get_owner_funds(view, &offer_owner, &taker_gets) {
            Ok(funds) => funds,
            Err(_) => {
                return BookStepResult {
                    amount_in: total_in,
                    amount_out: total_out,
                    offers_consumed,
                    ter: Ter::TEF_BAD_LEDGER,
                };
            }
        };
        if owner_funds.signum() <= 0 {
            record_if_funding_unchanged!(offer_sle, &offer_owner, &taker_gets, &owner_funds);
            remove_offer_or_return!(&offer_sle);
            offers_consumed += 1;
            continue;
        }
        match small_increased_quality_offer_disposition(
            &taker_pays,
            &taker_gets,
            offer_quality,
            &owner_funds,
            &offer_owner,
            view.rules().enabled(&protocol::feature_id("MPTokensV2")),
        ) {
            SmallOfferDisposition::Keep => {}
            SmallOfferDisposition::RemoveIfFundingUnchanged => {
                record_if_funding_unchanged!(offer_sle, &offer_owner, &taker_gets, &owner_funds);
                remove_offer_or_return!(&offer_sle);
                offers_consumed += 1;
                continue;
            }
            SmallOfferDisposition::RemovePermanently => {
                record_perm!(offer_sle);
                remove_offer_or_return!(&offer_sle);
                offers_consumed += 1;
                continue;
            }
        }
        found_tip = true;
        offers.push(TraversedBookEntry::Offer(TraversedOffer {
            sle: offer_sle,
            quality: offer_quality,
        }));
    }

    // A BookStep consumes one quality directory per call, as in rippled's
    // FlowOfferStream. This applies to payments as well as OfferCreate.
    let mut first_quality: Option<Quality> = None;
    let mut offer_attempted = false;

    // rippled tries AMM liquidity before the cleaned CLOB tip. The AMM offer
    // establishes the one-quality-per-step boundary just like a real offer.
    // Domain books never use AMM liquidity.
    let clob_tip = offers.iter().find_map(|entry| match entry {
        TraversedBookEntry::Offer(offer) => Some(offer.quality),
        TraversedBookEntry::Missing { .. } => None,
    });
    // rippled 7307ec8041: the stream removed the tip offers it stepped over
    // and the first usable offer is in a worse directory than the raw tip the
    // strand was ranked by (`staleTip`), or it removed every offer it stepped
    // over. The AMM alone fills at the ranked quality; the order book offers
    // wait for the next pass, once the removals are applied and the strands
    // are ranked again.
    let stale_tip = strands_ranked
        && perm_removed
        && clob_tip.is_some()
        && raw_tip_quality.is_some()
        && raw_tip_quality != clob_tip;
    let ranked_tip_removed = strands_ranked && perm_removed && clob_tip.is_none();
    let amm_lob_quality = if stale_tip || ranked_tip_removed {
        raw_tip_quality
    } else {
        clob_tip
    };
    let amm_generation_quality = amm_target_quality(
        amm_lob_quality,
        quality_threshold,
        amm_context.multi_path(),
        options.owner_pays_transfer_fee,
    );
    let mut stop_before_clob = stale_tip;
    let amm_offer = if book.domain.is_none() && remaining_in.signum() > 0 && total_out < *max_out {
        match get_amm_offer(view, book, amm_generation_quality, &amm_context) {
            Ok(offer) => offer,
            Err(_) => {
                return BookStepResult {
                    amount_in: total_in,
                    amount_out: total_out,
                    offers_consumed,
                    ter: Ter::TEF_BAD_LEDGER,
                };
            }
        }
    } else {
        None
    };
    if let Some(amm_offer) = amm_offer {
        // execOffer records the first offer's quality as the ranked quality.
        ranked_quality.get_or_insert(amm_offer.quality());
        // `BookStep::execOffer` applies the same owner-authorization gate to
        // real offers and synthetic AMM offers.  An AMM trust line can exist
        // without the issuer having authorized it after `lsfRequireAuth` is
        // enabled; in that case the synthetic offer is skipped (there is no
        // ledger offer to erase) and the CLOB stream remains eligible.
        let owner_authorized = match offer_owner_authorized(view, &book.r#in, &amm_offer.account) {
            Ok(authorized) => authorized,
            Err(_) => {
                return BookStepResult {
                    amount_in: total_in,
                    amount_out: total_out,
                    offers_consumed,
                    ter: Ter::TEF_BAD_LEDGER,
                };
            }
        };
        if !owner_authorized {
            first_quality = None;
        } else if rejects_step_quality(
            options.enforce_quality_threshold,
            amm_offer.quality(),
            quality_threshold,
        ) {
            first_quality = Some(amm_offer.quality());
            stop_before_clob = true;
        } else {
            first_quality = Some(amm_offer.quality());
            let remaining_out = max_out.clone() - total_out.clone();
            // rippled passes the synthetic AMMOffer through the same
            // execOffer/revImp/fwdImp callback as CLOB offers (BookStep.cpp
            // tryAMM -> execOffer). Mirror that exactly, including fwdImp's
            // reverse-cache reconciliation and the strict input-cap pin.
            let mut consumption = compute_amm_consumption(
                consumption_pass,
                &remaining_in,
                &remaining_out,
                &amm_offer,
                tr_in,
            );
            let mut reconciled_to_reverse_cache = false;
            if let (Some(current), BookStepPass::Forward) = (&consumption, options.pass) {
                let mut candidate_ins = saved_ins.clone();
                let mut candidate_outs = saved_outs.clone();
                insert_sorted_amount(&mut candidate_ins, current.step_in.clone());
                insert_sorted_amount(&mut candidate_outs, current.step_out.clone());
                let candidate_in = sum_or_dry!(&candidate_ins, max_in);
                let candidate_out = sum_or_dry!(&candidate_outs, max_out);
                if candidate_out > *max_out && candidate_in <= *reverse_input {
                    // BookStep.cpp fwdImp: limitStepOut to the cached
                    // remaining output; adopt only if it needs exactly the
                    // remaining forward input, then pin step amounts to the
                    // cache boundary (stpAdjAmt.in/out = remainingIn/Out).
                    if let Some(mut reverse_limited) = compute_amm_consumption(
                        BookStepPass::OutputOnly,
                        &remaining_in,
                        &remaining_out,
                        &amm_offer,
                        tr_in,
                    ) && reverse_limited.step_in == remaining_in
                    {
                        reverse_limited.reconcile_step_to_cache(&remaining_in, &remaining_out);
                        consumption = Some(reverse_limited);
                        reconciled_to_reverse_cache = true;
                    }
                }
            }
            if let Some(consumption) = consumption {
                if !amm_offer_invariant_holds(
                    &amm_offer,
                    &consumption.offer_in,
                    &consumption.owner_gives,
                ) {
                    tracing::warn!(
                        target: "ledger",
                        "[book_step] AMM pool product invariant failed"
                    );
                    return BookStepResult {
                        amount_in: total_in,
                        amount_out: total_out,
                        offers_consumed,
                        ter: Ter::TEC_INVARIANT_FAILED,
                    };
                }
                let res = try_consume_offer!(execute_amm_trade(
                    view,
                    &amm_offer.account,
                    &book.r#in,
                    &book.out,
                    &consumption.offer_in,
                    &consumption.owner_gives,
                ));
                if res == Ter::TES_SUCCESS {
                    amm_context.set_amm_used();
                    if reconciled_to_reverse_cache {
                        saved_ins.clear();
                        saved_ins.push(max_in.clone());
                        saved_outs.clear();
                        saved_outs.push(max_out.clone());
                        total_in = max_in.clone();
                        total_out = max_out.clone();
                        remaining_in = max_in.zeroed();
                    } else {
                        let capped_in_forward = consumption.input_capped_in_forward;
                        insert_sorted_amount(&mut saved_ins, consumption.step_in);
                        insert_sorted_amount(&mut saved_outs, consumption.step_out);
                        total_out = sum_or_dry!(&saved_outs, max_out);
                        if capped_in_forward {
                            // fwdImp strict input cap: result.in = in.
                            total_in = max_in.clone();
                            remaining_in = max_in.zeroed();
                        } else {
                            total_in = sum_or_dry!(&saved_ins, max_in);
                            remaining_in = max_in.clone() - total_in.clone();
                        }
                    }
                    offer_attempted = true;
                } else {
                    stop_before_clob = true;
                }
            } else {
                stop_before_clob = true;
            }
        }
    }

    // rippled BookStep::forEachOffer wraps the per-offer crossing arithmetic
    // in `try { ... } catch (std::overflow_error&) { if (MPTokensV2) {
    // removeOffer(); return true; } throw; }`.
    // rippled 2e915e0476: the catch also removes the offer under
    // fixCleanup3_5_0 when the overflow happens before the revImp/fwdImp
    // callback runs (an IOU offer priced at the limit of the representable
    // range on a book whose input issuer charges a transfer fee). Once the
    // callback was entered the exception propagates as before.
    let crossing_overflow_removes_offer =
        view.rules().enabled(&protocol::feature_id("MPTokensV2"));
    let pre_callback_overflow_removes_offer =
        crossing_overflow_removes_offer || view.rules().enabled(&protocol::fix_cleanup_3_5_0());
    macro_rules! catch_crossing_overflow {
        ($offer_sle:expr, $attempted_before:expr, $removes:expr, $body:expr) => {
            match basics::contract::try_catch(|| $body) {
                Ok(value) => value,
                Err(payload) => {
                    if $removes
                        && basics::contract::exception_kind(payload.as_ref()).is_overflow()
                    {
                        tracing::trace!(
                            target: "ledger",
                            offer = %$offer_sle.key(),
                            "Removing offer with overflowing amount calculation"
                        );
                        record_perm!($offer_sle);
                        remove_offer_or_return!(&$offer_sle);
                        if !$attempted_before {
                            first_quality = None;
                        }
                        offers_consumed += 1;
                        continue;
                    }
                    basics::contract::rethrow(payload)
                }
            }
        };
    }

    if !stop_before_clob {
        let mut tip = offers.into_iter();
        loop {
            let entry = match tip.next() {
                Some(entry) => entry,
                None => match cursor.next(view) {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(_) => {
                        return BookStepResult {
                            amount_in: total_in,
                            amount_out: total_out,
                            offers_consumed,
                            ter: Ter::TEF_BAD_LEDGER,
                        };
                    }
                },
            };
            // rippled's FlowOfferStream counter (StepCounter) bounds every
            // stepped entry. The "nothing left to fill" stop is NOT here: it
            // lives at the top of the revImp/fwdImp callback, i.e. AFTER the
            // stream has stepped past (and deleted) the previous tip and run
            // its expired/unfunded/small-offer cleanup, the quality grouping,
            // self-cross removal, authorization removal and the crossing
            // quality threshold for the next tip. Stopping earlier would leave
            // offers rippled removes during that step resting in our book.
            if offers_consumed >= MAX_OFFERS_TO_CONSUME {
                break;
            }

            let traversed = match entry {
                TraversedBookEntry::Offer(offer) => offer,
                TraversedBookEntry::Missing {
                    directory_page,
                    offer_key,
                    ..
                } => {
                    if erase_dangling_offer_index(view, directory_page, offer_key).is_err() {
                        return BookStepResult {
                            amount_in: total_in,
                            amount_out: total_out,
                            offers_consumed,
                            ter: Ter::TEF_BAD_LEDGER,
                        };
                    }
                    offers_consumed += 1;
                    continue;
                }
            };
            let offer_sle = traversed.sle;
            let offer_quality = traversed.quality;
            let offer_owner = offer_sle.get_account_id(sf("sfAccount"));
            let taker_pays = offer_sle.get_field_amount(sf("sfTakerPays"));
            let taker_gets = offer_sle.get_field_amount(sf("sfTakerGets"));

            if offer_sle.is_field_present(sf("sfExpiration"))
                && offer_sle.get_field_u32(sf("sfExpiration"))
                    <= view.parent_close_time().as_seconds()
            {
                record_perm!(offer_sle);
                remove_offer_or_return!(&offer_sle);
                offers_consumed += 1;
                continue;
            }
            if taker_pays.signum() <= 0 || taker_gets.signum() <= 0 {
                record_perm!(offer_sle);
                remove_offer_or_return!(&offer_sle);
                offers_consumed += 1;
                continue;
            }

            let input_deep_frozen = match offer_owner_deep_frozen(view, book.r#in, &offer_owner) {
                Ok(frozen) => frozen,
                Err(_) => {
                    return BookStepResult {
                        amount_in: total_in,
                        amount_out: total_out,
                        offers_consumed,
                        ter: Ter::TEF_BAD_LEDGER,
                    };
                }
            };
            if input_deep_frozen {
                record_perm!(offer_sle);
                remove_offer_or_return!(&offer_sle);
                if !offer_attempted {
                    first_quality = None;
                }
                offers_consumed += 1;
                continue;
            }
            // rippled 9660c6069a/0641a6607a: OfferStream removes the offer of
            // an owner not authorized for an LPToken's pool assets.
            if !lp_token_owner_authorized_or_return!(&offer_owner) {
                record_perm!(offer_sle);
                remove_offer_or_return!(&offer_sle);
                if !offer_attempted {
                    first_quality = None;
                }
                offers_consumed += 1;
                continue;
            }
            let offer_domain = offer_sle
                .is_field_present(sf("sfDomainID"))
                .then(|| offer_sle.get_field_h256(sf("sfDomainID")));
            if let Some(ter) = domain_offer_error(
                view.rules().enabled(&protocol::fix_cleanup_3_4_0()),
                book.domain,
                offer_domain,
            ) {
                return BookStepResult {
                    amount_in: total_in,
                    amount_out: total_out,
                    offers_consumed,
                    ter,
                };
            }
            if offer_sle.is_field_present(sf("sfDomainID"))
                && (!view.rules().enabled(&protocol::fix_cleanup_3_3_0()) || book.domain.is_some())
            {
                let offer_domain = offer_sle.get_field_h256(sf("sfDomainID"));
                let offer_in_domain = match crate::permissioned_dex_helpers::offer_in_domain(
                    &*view,
                    offer_sle.key(),
                    &offer_domain,
                ) {
                    Ok(in_domain) => in_domain,
                    Err(_) => {
                        return BookStepResult {
                            amount_in: total_in,
                            amount_out: total_out,
                            offers_consumed,
                            ter: Ter::TEF_BAD_LEDGER,
                        };
                    }
                };
                if !offer_in_domain {
                    record_perm!(offer_sle);
                    remove_offer_or_return!(&offer_sle);
                    offers_consumed += 1;
                    continue;
                }
            }

            // The first tip was funded during discovery; later tips are checked
            // only when FlowOfferStream-equivalent iteration reaches them.
            let owner_funds = match get_owner_funds(view, &offer_owner, &taker_gets) {
                Ok(funds) => funds,
                Err(_) => {
                    return BookStepResult {
                        amount_in: total_in,
                        amount_out: total_out,
                        offers_consumed,
                        ter: Ter::TEF_BAD_LEDGER,
                    };
                }
            };
            if owner_funds.signum() <= 0 {
                record_if_funding_unchanged!(offer_sle, &offer_owner, &taker_gets, &owner_funds);
                remove_offer_or_return!(&offer_sle);
                if !offer_attempted {
                    first_quality = None;
                }
                offers_consumed += 1;
                continue;
            }
            // TOfferStreamBase::step runs shouldRmSmallIncreasedQOffer on every
            // stepped offer, before BookStep's same-quality check. After the
            // last offer of a quality is consumed the stream therefore removes
            // tiny offers at the following qualities while looking for the next
            // tip (mainnet 107829916: 2E53153E... after 67FE1C4D...).
            match small_increased_quality_offer_disposition(
                &taker_pays,
                &taker_gets,
                offer_quality,
                &owner_funds,
                &offer_owner,
                view.rules().enabled(&protocol::feature_id("MPTokensV2")),
            ) {
                SmallOfferDisposition::Keep => {}
                SmallOfferDisposition::RemoveIfFundingUnchanged => {
                    record_if_funding_unchanged!(offer_sle, &offer_owner, &taker_gets, &owner_funds);
                    remove_offer_or_return!(&offer_sle);
                    if !offer_attempted {
                        first_quality = None;
                    }
                    offers_consumed += 1;
                    continue;
                }
                SmallOfferDisposition::RemovePermanently => {
                    record_perm!(offer_sle);
                    remove_offer_or_return!(&offer_sle);
                    if !offer_attempted {
                        first_quality = None;
                    }
                    offers_consumed += 1;
                    continue;
                }
            }

            // TOffer::quality() comes from the traversed BookTip directory
            // root. A partial consumption changes TakerPays/TakerGets, and a
            // legacy permissioned offer's sfBookDirectory may name its open
            // book instead of the domain root currently being traversed.

            // `forEachOffer` stops before invoking the derived callback when
            // the stream advances to a second quality after an offer attempt.
            if !accepts_step_quality(&mut first_quality, offer_quality) {
                break;
            }
            if ranked_quality.is_none() {
                ranked_quality = first_quality;
            }

            // BookOfferCrossingStep::limitSelfCrossQuality runs after stream
            // funding and same-quality selection but before authorization and
            // the general quality-threshold check. It requires both strand
            // endpoints to be the owner and the self offer to meet the limit.
            if is_self_crossing_offer(
                remove_self_crossing,
                taker,
                strand_dst,
                &offer_owner,
                offer_quality,
                quality_threshold,
            ) {
                // rippled records the key with `offers.permRmOffer` (applied
                // even when the strand later proves dry) AND, because the
                // callback returns true, `offers.step()` -> `BookTip::step`
                // erases the tip from the working sandbox (BookTip.cpp:21-27,
                // BookStep.cpp:446-455). The sandbox erase matters: when this
                // strand's result is applied, later liquidity passes must not
                // see the self offer at the book tip. Otherwise tryAMM is
                // compared against the stale self quality instead of the real
                // next tip, and a later self offer that rippled never reaches
                // gets removed (testnet fork 21351203). `apply_to` skips keys
                // already erased by the applied flow.
                record_self_crossed!(offer_sle);
                if !offer_attempted {
                    first_quality = None;
                }
                remove_offer_or_return!(&offer_sle);
                offers_consumed += 1;
                continue;
            }

            // Authorization follows the self-cross callback in rippled. An
            // invalid non-self tip is permanently cleaned and may expose the
            // next quality only when nothing has yet been attempted.
            let owner_authorized = match offer_owner_authorized(view, &book.r#in, &offer_owner) {
                Ok(authorized) => authorized,
                Err(_) => {
                    return BookStepResult {
                        amount_in: total_in,
                        amount_out: total_out,
                        offers_consumed,
                        ter: Ter::TEF_BAD_LEDGER,
                    };
                }
            };
            if !owner_authorized {
                record_perm!(offer_sle);
                remove_offer_or_return!(&offer_sle);
                if !offer_attempted {
                    first_quality = None;
                }
                offers_consumed += 1;
                continue;
            }
            let owner_mpt_dex_allowed = match offer_owner_mpt_dex_allowed(
                view,
                book,
                &offer_owner,
                options.has_previous_step,
                options.previous_step_is_book,
                strand_dst,
                strand_deliver,
            ) {
                Ok(allowed) => allowed,
                Err(_) => {
                    return BookStepResult {
                        amount_in: total_in,
                        amount_out: total_out,
                        offers_consumed,
                        ter: Ter::TEF_BAD_LEDGER,
                    };
                }
            };
            if !owner_mpt_dex_allowed {
                record_perm!(offer_sle);
                remove_offer_or_return!(&offer_sle);
                if !offer_attempted {
                    first_quality = None;
                }
                offers_consumed += 1;
                continue;
            }
            if rejects_step_quality(
                options.enforce_quality_threshold,
                offer_quality,
                quality_threshold,
            ) {
                break;
            }

            let attempted_before_offer = offer_attempted;
            offer_attempted = true;

            // Forward evaluation is input-limited before its output is reconciled
            // to the reverse cache. Reverse evaluation remains output-limited.
            let remaining_out = max_out.clone() - total_out.clone();
            // BookStep.cpp revImp/fwdImp callback first line:
            //   reverse: if (remainingOut <= 0) return false;
            //   forward: if (remainingIn  <= 0) return false;
            let nothing_left = match options.pass {
                BookStepPass::Forward => remaining_in.signum() <= 0,
                BookStepPass::Reverse | BookStepPass::OutputOnly => remaining_out.signum() <= 0,
            };
            if nothing_left {
                break;
            }
            // rippled BookOfferCrossingStep::getOfrInRate / getOfrOutRate:
            // when crossing, the taker's own offer reached directly from its
            // DirectStepI pays no input transfer fee, and an offer owned by
            // the strand destination after another BookStep pays no output
            // fee. Payments (BookPaymentStep) always use trIn/trOut.
            let ofr_in_rate = if owner_pays_transfer_fee
                && options.previous_direct_src.as_ref() == Some(&offer_owner)
            {
                QUALITY_ONE
            } else {
                tr_in
            };
            let ofr_out_rate = if owner_pays_transfer_fee
                && options.previous_step_is_book
                && strand_dst == Some(&offer_owner)
            {
                QUALITY_ONE
            } else {
                tr_out
            };
            // Transfer-rate, owner-funds and limit arithmetic: the start of
            // rippled's forEachOffer try block, before `offerAttempted = true`.
            // `callback_entered` is set once the arithmetic rippled runs
            // before the callback (transfer rates and the owner-funds limit)
            // has succeeded.
            let callback_entered = std::cell::Cell::new(false);
            let mut consumption = catch_crossing_overflow!(
                offer_sle,
                attempted_before_offer,
                if callback_entered.get() {
                    crossing_overflow_removes_offer
                } else {
                    pre_callback_overflow_removes_offer
                },
                compute_offer_consumption_tracked(
                    consumption_pass,
                    &remaining_in,
                    &remaining_out,
                    &taker_pays,
                    &taker_gets,
                    &owner_funds,
                    offer_is_funded(&offer_owner, &taker_gets),
                    offer_quality,
                    ofr_in_rate,
                    ofr_out_rate,
                    fix_reduced_offers_v2,
                    &callback_entered,
                )
            );
            // rippled 7307ec8041: a ranked strand fills only at the quality it
            // was ranked by. This usable offer is in a worse directory than
            // offers removed ahead of it, so it waits for the next pass.
            if strands_ranked && first_quality != ranked_quality && perm_removed {
                break;
            }

            // rippled's revImp/fwdImp callbacks have no zero-amount exit. In
            // the forward pass the last sliver of input can buy 0 of the
            // output (an IOU remainder worth under one drop): rippled still
            // consumes that input from the offer, so a tfSell|tfFillOrKill
            // crossing spends its whole TakerGets (mainnet 107855265).

            // rippled's callback return value decides whether FlowOfferStream
            // steps past this tip, and `BookTip::step` DELETES the current tip
            // before advancing (BookTip.cpp:21-27; OfferStream.cpp:213-215;
            // BookStep.cpp:772 "Returning true causes offers.step() to delete
            // the offer").
            //   revImp: stpAmt.out <= remainingOut -> true; otherwise
            //           limitStepOut then `return offer.fullyConsumed()`.
            //   fwdImp: `return processMore || offer.fullyConsumed()` with
            //           processMore = (stpAmt.in <= remainingIn); the
            //           reverse-cache reconciliation does not change it.
            // So an owner-funds-limited offer (step amounts fully taken while
            // its nominal residual is still positive) is REMOVED by rippled,
            // whereas we used to rewrite it as a resting residual. That left a
            // dead offer at the book tip: the next liquidity pass then chose
            // that tip's quality over a better AMM spot price, skipped the
            // single-strand limitOut, and stopped Flow early (testnet fork
            // 21346657, and the same mechanism behind the deep-crossing
            // offer-set forks).
            let callback_continues = match options.pass {
                BookStepPass::Forward => !consumption.input_capped_in_forward,
                BookStepPass::Reverse | BookStepPass::OutputOnly => !consumption.output_capped,
            };

            let mut reconciled_to_reverse_cache = false;
            if options.pass == BookStepPass::Forward {
                let mut candidate_ins = saved_ins.clone();
                let mut candidate_outs = saved_outs.clone();
                insert_sorted_amount(&mut candidate_ins, consumption.step_in.clone());
                insert_sorted_amount(&mut candidate_outs, consumption.step_out.clone());
                let candidate_in = sum_or_dry!(&candidate_ins, max_in);
                let candidate_out = sum_or_dry!(&candidate_outs, max_out);

                if candidate_out > *max_out && candidate_in <= *reverse_input {
                    // Mirror rippled BookStep.cpp fwdImp lines 1261-1305:
                    // limitStepOut against the cached remaining output, then
                    // adopt only if it requires all remaining forward input.
                    // Otherwise retain the ordinary forward saved amounts.
                    // Callback arithmetic (fwdImp limitStepOut): still inside
                    // forEachOffer's try, after offerAttempted was set.
                    let reverse_limited = catch_crossing_overflow!(
                        offer_sle,
                        true,
                        crossing_overflow_removes_offer,
                        compute_offer_consumption(
                            BookStepPass::OutputOnly,
                            &remaining_in,
                            &remaining_out,
                            &taker_pays,
                            &taker_gets,
                            &owner_funds,
                            offer_is_funded(&offer_owner, &taker_gets),
                            offer_quality,
                            ofr_in_rate,
                            ofr_out_rate,
                            fix_reduced_offers_v2,
                        )
                    );
                    if reverse_limited.step_in == remaining_in {
                        consumption = reverse_limited;
                        // rippled's fwdImp does not keep the rounded result
                        // returned by limitStepOut as the step accounting. Once
                        // the reverse-cache reconciliation is accepted, it
                        // explicitly records the exact remaining input/output
                        // (`stpAdjAmt.in = remainingIn` and
                        // `stpAdjAmt.out = remainingOut`). Preserve the same
                        // boundary: retaining the rounded `step_out` can leave
                        // a tiny residual and make OfferCreate::tfFillOrKill
                        // report a complete fill when rippled returns
                        // tecKILLED.
                        consumption.reconcile_step_to_cache(&remaining_in, &remaining_out);
                        saved_ins.clear();
                        saved_ins.push(max_in.clone());
                        saved_outs.clear();
                        saved_outs.push(max_out.clone());
                        total_in = max_in.clone();
                        total_out = max_out.clone();
                        remaining_in = max_in.zeroed();
                        reconciled_to_reverse_cache = true;
                    }
                }
            }

            // Execute trade: transfer assets between offer owner and issuers
            //   offer.send(sb, book_.in.getIssuer(), offer.owner(), ofrAmt.in) — owner receives offer input
            //   offer.send(sb, offer.owner(), book_.out.getIssuer(), ownerGives) — owner pays ownerGives
            let res = try_consume_offer!(execute_offer_trade(
                view,
                &offer_owner,
                &book.r#in,
                &book.out,
                &consumption.offer_in,
                &consumption.owner_gives,
                &consumption.offer_out,
            ));
            if res != Ter::TES_SUCCESS {
                remove_offer_or_return!(&offer_sle);
                offers_consumed += 1;
                continue;
            }

            // Update or remove the offer — reference offer.consume(sb, ofrAmt)
            let new_pays = taker_pays - consumption.offer_in.clone();
            let new_gets = taker_gets - consumption.offer_out.clone();
            let fully_consumed = new_pays.signum() <= 0 || new_gets.signum() <= 0;
            if fully_consumed || callback_continues {
                // rippled's TOffer::consume writes the remaining amounts to
                // the sandbox before BookTip advances and offerDelete erases
                // the offer.  That intermediate write is consensus-visible in
                // DeletedNode FinalFields/PreviousFields even though the final
                // state no longer contains the offer. The erase happens both
                // for fully consumed offers and whenever the callback returns
                // true (the stream steps past, deleting the tip).
                let mut obj = offer_sle.clone_as_object();
                obj.set_field_amount(sf("sfTakerPays"), new_pays);
                obj.set_field_amount(sf("sfTakerGets"), new_gets);
                let consumed_offer = STLedgerEntry::from_stobject(obj, *offer_sle.key());
                update_or_return!(Arc::new(consumed_offer.clone()));
                remove_offer_or_return!(&consumed_offer);
            } else {
                let mut obj = offer_sle.clone_as_object();
                obj.set_field_amount(sf("sfTakerPays"), new_pays);
                obj.set_field_amount(sf("sfTakerGets"), new_gets);
                update_or_return!(Arc::new(STLedgerEntry::from_stobject(
                    obj,
                    *offer_sle.key(),
                )));
            }

            if !reconciled_to_reverse_cache {
                let capped_in_forward = consumption.input_capped_in_forward;
                insert_sorted_amount(&mut saved_ins, consumption.step_in);
                insert_sorted_amount(&mut saved_outs, consumption.step_out);
                total_out = sum_or_dry!(&saved_outs, max_out);
                if capped_in_forward {
                    // rippled BookStep.cpp fwdImp pins `result.in = in` after
                    // limitStepIn and returns processMore=false, so remainingIn
                    // becomes exactly zero and no further offer is processed.
                    // Re-summing the capped input via STAmount folding can leave
                    // a representable IOU dust > 0, which would make this book
                    // loop visit one extra resting offer and fork the ledger
                    // (same total input, redistributed across one more offer).
                    total_in = max_in.clone();
                    remaining_in = max_in.zeroed();
                } else {
                    total_in = sum_or_dry!(&saved_ins, max_in);
                    remaining_in = max_in.clone() - total_in.clone();
                }
            }
            offers_consumed += 1;
            // Callback returned false: forEachOffer breaks without stepping,
            // so no later entry is examined (or cleaned up) in this step.
            if !callback_continues && !fully_consumed {
                break;
            }
        }
    }

    BookStepResult {
        amount_in: total_in,
        amount_out: total_out,
        offers_consumed,
        ter: Ter::TES_SUCCESS,
    }
}

fn transfer_rate_for_asset<V: ApplyView>(
    view: &mut V,
    asset: Asset,
    dst: Option<&AccountID>,
    strand_deliver: Asset,
) -> Result<u32, ViewError> {
    match asset {
        Asset::Issue(issue) => {
            if issue.native() || dst.is_some_and(|account| *account == issue.issuer()) {
                Ok(QUALITY_ONE)
            } else {
                ripple_state_helpers::try_transfer_rate(view, &issue.issuer())
            }
        }
        Asset::MPTIssue(issue) => {
            if asset == strand_deliver && dst.is_some_and(|account| *account == issue.issuer()) {
                Ok(QUALITY_ONE)
            } else {
                crate::mptoken_helpers::transfer_rate_mpt(view, issue.mpt_id())
                    .map(|rate| rate.value)
            }
        }
    }
}

// ── AMM (Automated Market Maker) support ─────────────────────────────────────
// The AMM uses the constant product formula: pool_in * pool_out = k. These
// swaps intentionally mirror rippled's AMMHelpers.h `swapAssetIn` and
// `swapAssetOut` Number arithmetic rather than converting ledger amounts to
// binary floating point. In particular, an output-limited trade must derive
// its input from the requested output, with every intermediate rounding step
// favoring the AMM.

fn number_to_amount(asset: Asset, amount: RuntimeNumber, mode: RoundingMode) -> Option<STAmount> {
    // `to_amount_from_number` installs this guard for native amounts, but IOU
    // conversion also needs it when reducing Number's runtime precision to
    // the 16-digit STAmount representation.
    let _rounding = NumberRoundModeGuard::new(mode);
    protocol::to_amount_from_number::<STAmount>(asset, amount, mode).ok()
}

/// Typed equivalent of rippled `swapAssetIn`.
///
/// `pool_out - (pool_in * pool_out) / (pool_in + asset_in * (1 - fee))`
fn amm_swap_asset_in(
    pool_in: &STAmount,
    pool_out: &STAmount,
    asset_in: &STAmount,
    trading_fee: u16,
    _amm_rounding_enabled: bool,
) -> Option<STAmount> {
    if pool_in.signum() <= 0 || pool_out.signum() <= 0 || asset_in.signum() <= 0 {
        return None;
    }

    let pool_out_asset = pool_out.asset();
    let pool_in = crate::domain::amm_helpers::stamount_as_number(pool_in);
    let pool_out = crate::domain::amm_helpers::stamount_as_number(pool_out);
    let asset_in = crate::domain::amm_helpers::stamount_as_number(asset_in);

    let swap_out = {
        // Retired fixAMMv1_1 behavior: stage the calculation with the same
        // directions as rippled. The output is minimized, which preserves the pool product.
        let numerator = {
            let _rounding = NumberRoundModeGuard::new(RoundingMode::Upward);
            pool_in * pool_out
        };
        let fee = {
            let _rounding = NumberRoundModeGuard::new(RoundingMode::Upward);
            protocol::get_fee(trading_fee)
        };
        let denominator = {
            let _rounding = NumberRoundModeGuard::new(RoundingMode::Downward);
            pool_in + asset_in * (RuntimeNumber::one(basics::number::get_mantissa_scale()) - fee)
        };
        if denominator <= RuntimeNumber::zero() {
            return None;
        }
        let ratio = {
            let _rounding = NumberRoundModeGuard::new(RoundingMode::Upward);
            numerator / denominator
        };
        {
            let _rounding = NumberRoundModeGuard::new(RoundingMode::Downward);
            pool_out - ratio
        }
    };

    if swap_out.signum() <= 0 {
        return None;
    }
    number_to_amount(pool_out_asset, swap_out, RoundingMode::Downward)
}

/// Typed equivalent of rippled `swapAssetOut`.
///
/// `((pool_in * pool_out) / (pool_out - asset_out) - pool_in) / (1 - fee)`
fn amm_swap_asset_out(
    pool_in_amount: &STAmount,
    pool_out_amount: &STAmount,
    asset_out_amount: &STAmount,
    trading_fee: u16,
    _amm_rounding_enabled: bool,
) -> Option<STAmount> {
    if pool_in_amount.signum() <= 0
        || pool_out_amount.signum() <= 0
        || asset_out_amount.signum() <= 0
        || asset_out_amount >= pool_out_amount
    {
        return None;
    }

    let pool_in = crate::domain::amm_helpers::stamount_as_number(pool_in_amount);
    let pool_out = crate::domain::amm_helpers::stamount_as_number(pool_out_amount);
    let asset_out = crate::domain::amm_helpers::stamount_as_number(asset_out_amount);

    let swap_in = {
        // Retired fixAMMv1_1 behavior: stage the calculation with the inverse
        // directions of swapAssetIn. The required input is maximized, protecting the AMM.
        let numerator = {
            let _rounding = NumberRoundModeGuard::new(RoundingMode::Upward);
            pool_in * pool_out
        };
        let denominator = {
            let _rounding = NumberRoundModeGuard::new(RoundingMode::Downward);
            pool_out - asset_out
        };
        if denominator <= RuntimeNumber::zero() {
            return None;
        }
        let numerator2 = {
            let _rounding = NumberRoundModeGuard::new(RoundingMode::Upward);
            numerator / denominator - pool_in
        };
        let fee = {
            let _rounding = NumberRoundModeGuard::new(RoundingMode::Upward);
            protocol::get_fee(trading_fee)
        };
        let fee_mult = {
            let _rounding = NumberRoundModeGuard::new(RoundingMode::Downward);
            RuntimeNumber::one(basics::number::get_mantissa_scale()) - fee
        };
        if fee_mult <= RuntimeNumber::zero() {
            return None;
        }
        {
            let _rounding = NumberRoundModeGuard::new(RoundingMode::Upward);
            numerator2 / fee_mult
        }
    };

    if swap_in.signum() <= 0 {
        return None;
    }
    number_to_amount(pool_in_amount.asset(), swap_in, RoundingMode::Upward)
}

/// rippled presents AMM liquidity to BookStep as a synthetic `AMMOffer`.
/// With no CLOB tip, `AMMLiquidity::getOffer` returns `maxOffer`: 99% of the
/// output pool and the input required to buy it. BookStep checks that
/// synthetic offer's pool spot quality before `limitStepIn`/`limitStepOut`
/// reduce it to the caller's requested amounts. A CLOB-targeted offer instead
/// carries the generated amounts' quality.
#[derive(Clone)]
struct SyntheticAmmOffer {
    account: AccountID,
    pool_in: STAmount,
    pool_out: STAmount,
    amount_in: STAmount,
    amount_out: STAmount,
    quality: Quality,
    trading_fee: u16,
    amm_rounding_enabled: bool,
    multi_path: bool,
    fix_reduced_offers_v2: bool,
}

impl SyntheticAmmOffer {
    fn quality(&self) -> Quality {
        self.quality
    }

    fn limit(&self, max_in: &STAmount, max_out: &STAmount) -> Option<(STAmount, STAmount)> {
        let (mut amount_in, mut amount_out) = (self.amount_in.clone(), self.amount_out.clone());

        if amount_out > *max_out {
            if self.multi_path {
                let limited = self.quality.ceil_out_strict(
                    &Amounts::new(amount_in, amount_out),
                    max_out,
                    true,
                );
                amount_in = limited.r#in;
                amount_out = limited.out;
            } else {
                amount_out = max_out.clone();
                amount_in = amm_swap_asset_out(
                    &self.pool_in,
                    &self.pool_out,
                    &amount_out,
                    self.trading_fee,
                    self.amm_rounding_enabled,
                )?;
            }
        }
        if amount_in > *max_in {
            if self.multi_path {
                let amounts = Amounts::new(amount_in, amount_out);
                let limited = if self.fix_reduced_offers_v2 {
                    self.quality.ceil_in_strict(&amounts, max_in, false)
                } else {
                    self.quality.ceil_in(&amounts, max_in)
                };
                amount_in = limited.r#in;
                amount_out = limited.out;
            } else {
                amount_in = max_in.clone();
                amount_out = amm_swap_asset_in(
                    &self.pool_in,
                    &self.pool_out,
                    &amount_in,
                    self.trading_fee,
                    self.amm_rounding_enabled,
                )?;
            }
        }

        (amount_in.signum() > 0 && amount_out.signum() > 0).then_some((amount_in, amount_out))
    }

    /// rippled `AMMOffer::limitOut` (AMMOffer.cpp). Multi-path keeps the
    /// offer's quality via `ceilOutStrict(offerAmount, limit, roundUp)`;
    /// single-path re-solves the conservation function against the POOL
    /// balances (`swapAssetOut(balances_, limit, fee)`), ignoring `roundUp`.
    fn limit_out(
        &self,
        offer_in: &STAmount,
        offer_out: &STAmount,
        limit: &STAmount,
        round_up: bool,
    ) -> Option<(STAmount, STAmount)> {
        if self.multi_path {
            let limited = self.quality.ceil_out_strict(
                &Amounts::new(offer_in.clone(), offer_out.clone()),
                limit,
                round_up,
            );
            return Some((limited.r#in, limited.out));
        }
        let amount_in = amm_swap_asset_out(
            &self.pool_in,
            &self.pool_out,
            limit,
            self.trading_fee,
            self.amm_rounding_enabled,
        )?;
        Some((amount_in, limit.clone()))
    }

    /// rippled `AMMOffer::limitIn` (AMMOffer.cpp). Multi-path uses
    /// `ceilInStrict` under fixReducedOffersV2 (else `ceilIn`); single-path
    /// re-solves against the POOL balances (`swapAssetIn(balances_, limit)`).
    fn limit_in(
        &self,
        offer_in: &STAmount,
        offer_out: &STAmount,
        limit: &STAmount,
        round_up: bool,
    ) -> Option<(STAmount, STAmount)> {
        if self.multi_path {
            let amounts = Amounts::new(offer_in.clone(), offer_out.clone());
            let limited = if self.fix_reduced_offers_v2 {
                self.quality.ceil_in_strict(&amounts, limit, round_up)
            } else {
                self.quality.ceil_in(&amounts, limit)
            };
            return Some((limited.r#in, limited.out));
        }
        let amount_out = amm_swap_asset_in(
            &self.pool_in,
            &self.pool_out,
            limit,
            self.trading_fee,
            self.amm_rounding_enabled,
        )?;
        Some((limit.clone(), amount_out))
    }
}

/// AMM counterpart of `compute_offer_consumption`, reproducing exactly how
/// rippled feeds a synthetic `AMMOffer` through the SAME `execOffer` callback
/// as a CLOB offer (BookStep.cpp forEachOffer + revImp/fwdImp):
///   * `AMMOffer::adjustRates` returns `{ofrInRate, QUALITY_ONE}`: the AMM pays
///     no transfer fee on its output, so `ownerGives == ofrAmt.out`.
///   * `AMMOffer::isFunded()` is always true, so there is no owner-funds clamp.
///   * `stpAmt.in = mulRatio(ofrAmt.in, trIn, QUALITY_ONE, roundUp=true)`.
///   * Reverse: `limitStepOut` (`stpAmt.out = limit`, `ofrAmt =
///     limitOut(ofrAmt, limit, roundUp=true)`, `stpAmt.in` re-derived).
///   * Forward: `limitStepIn` (`stpAmt.in = limit`, `inLmt = mulRatio(limit,
///     QUALITY_ONE, trIn, false)`, `ofrAmt = limitIn(ofrAmt, inLmt, false)`,
///     `stpAmt.out = ofrAmt.out`).
/// Previously the AMM was clipped by a single combined helper that applied an
/// OUTPUT cap first in every pass (including forward) and never used the
/// forward reverse-cache reconciliation. In a forward replay that produced a
/// step input one IOU ULP different from the limiting `maxIn`, so the strand's
/// replay was rejected and Flow stopped early, leaving AMM liquidity unused
/// (testnet fork 21346657: AMM gave 6323148178 drops instead of 7753920176).
fn compute_amm_consumption(
    pass: BookStepPass,
    remaining_in: &STAmount,
    remaining_out: &STAmount,
    amm: &SyntheticAmmOffer,
    transfer_rate_in: u32,
) -> Option<OfferConsumption> {
    let mut ofr_in = amm.amount_in.clone();
    let mut ofr_out = amm.amount_out.clone();
    let mut stp_in = mul_ratio_amount(&ofr_in, transfer_rate_in, QUALITY_ONE, true);
    let mut stp_out = ofr_out.clone();
    let mut input_capped_in_forward = false;
    let mut output_capped = false;

    let limit_order: &[bool] = match pass {
        BookStepPass::Forward => &[false],
        BookStepPass::Reverse => &[true, false],
        BookStepPass::OutputOnly => &[true],
    };
    for &output_limit in limit_order {
        if output_limit {
            if *remaining_out < stp_out {
                output_capped = true;
                stp_out = remaining_out.clone();
                let (limited_in, limited_out) = amm.limit_out(&ofr_in, &ofr_out, &stp_out, true)?;
                ofr_in = limited_in;
                ofr_out = limited_out;
                stp_in = mul_ratio_amount(&ofr_in, transfer_rate_in, QUALITY_ONE, true);
            }
        } else if *remaining_in < stp_in {
            if pass == BookStepPass::Forward {
                input_capped_in_forward = true;
            }
            stp_in = remaining_in.clone();
            let in_lmt = mul_ratio_amount(&stp_in, QUALITY_ONE, transfer_rate_in, false);
            let (limited_in, limited_out) = amm.limit_in(&ofr_in, &ofr_out, &in_lmt, false)?;
            ofr_in = limited_in;
            ofr_out = limited_out;
            stp_out = ofr_out.clone();
        }
    }

    if stp_in.signum() <= 0 || stp_out.signum() <= 0 || ofr_in.signum() <= 0 || ofr_out.signum() <= 0
    {
        return None;
    }
    Some(OfferConsumption {
        owner_gives: stp_out.clone(),
        step_in: stp_in,
        step_out: stp_out,
        offer_in: ofr_in,
        // ownerGives = mulRatio(stpAmt.out, QUALITY_ONE, ...) == stpAmt.out.
        offer_out: ofr_out,
        input_capped_in_forward,
        output_capped,
    })
}

fn amm_offer_invariant_holds(
    offer: &SyntheticAmmOffer,
    consumed_in: &STAmount,
    consumed_out: &STAmount,
) -> bool {
    if *consumed_in > offer.amount_in || *consumed_out > offer.amount_out {
        return false;
    }
    let old = crate::domain::amm_helpers::stamount_as_number(&offer.pool_in)
        * crate::domain::amm_helpers::stamount_as_number(&offer.pool_out);
    let new = (crate::domain::amm_helpers::stamount_as_number(&offer.pool_in)
        + crate::domain::amm_helpers::stamount_as_number(consumed_in))
        * (crate::domain::amm_helpers::stamount_as_number(&offer.pool_out)
            - crate::domain::amm_helpers::stamount_as_number(consumed_out));
    new >= old
        || crate::domain::amm_helpers::within_relative_distance_amount(
            new,
            old,
            RuntimeNumber::from_i64_and_exponent(1, -7),
        )
}

/// rippled `AMMLiquidity.cpp` `maxOut`: `out * Number{99, -2}` runs under
/// the caller's current rounding mode (ToNearest in flow), and only the
/// conversion `toAmount(..., Downward)` rounds down. Forcing Downward on the
/// multiplication drops one unit when the 17th digit is 5 or more
/// (mainnet 107966155: 1.772719852108420e-4 * 0.99 = ...3358e-4 -> ...336).
fn amm_max_output(pool_out: &STAmount) -> Option<STAmount> {
    let max_out = crate::domain::amm_helpers::stamount_as_number(pool_out)
        * RuntimeNumber::from_i64_and_exponent(99, -2);
    number_to_amount(pool_out.asset(), max_out, RoundingMode::Downward)
        .filter(|amount| amount.signum() > 0 && amount < pool_out)
}

fn amm_max_offer_amounts(
    pool_in: &STAmount,
    pool_out: &STAmount,
    trading_fee: u16,
    amm_rounding_enabled: bool,
) -> Option<(STAmount, STAmount)> {
    let out = amm_max_output(pool_out)?;
    let input = amm_swap_asset_out(pool_in, pool_out, &out, trading_fee, amm_rounding_enabled)?;
    Some((input, out))
}

fn amm_trading_fee(
    parent_close_time: u64,
    amm_sle: &STLedgerEntry,
    account: Option<&AccountID>,
) -> u16 {
    if let Some(account) = account
        && amm_sle.is_field_present(sf("sfAuctionSlot"))
    {
        let slot = amm_sle.get_field_object(sf("sfAuctionSlot"));
        let expiration = u64::from(slot.get_field_u32(sf("sfExpiration")));
        if parent_close_time < expiration {
            let owns_slot = slot.get_account_id(sf("sfAccount")) == *account;
            let is_authorized = slot.is_field_present(sf("sfAuthAccounts"))
                && slot
                    .get_field_array(sf("sfAuthAccounts"))
                    .iter()
                    .any(|entry| entry.get_account_id(sf("sfAccount")) == *account);
            if owns_slot || is_authorized {
                return slot.get_field_u16(sf("sfDiscountedFee"));
            }
        }
    }
    amm_sle.get_field_u16(sf("sfTradingFee"))
}

fn reduce_amm_offer(amount: RuntimeNumber) -> RuntimeNumber {
    let _rounding = NumberRoundModeGuard::new(RoundingMode::TowardsZero);
    amount * RuntimeNumber::from_i64_and_exponent(9_999, -4)
}

fn amm_offer_starting_with_gets(
    pool_in: &STAmount,
    pool_out: &STAmount,
    target: Quality,
    trading_fee: u16,
    amm_rounding_enabled: bool,
) -> Option<(STAmount, STAmount)> {
    let q = crate::domain::amm_helpers::stamount_as_number(&target.rate());
    if q == RuntimeNumber::zero() {
        return None;
    }
    let _rounding = NumberRoundModeGuard::new(RoundingMode::ToNearest);
    let one = RuntimeNumber::from_i64_and_exponent(1, 0);
    let two = RuntimeNumber::from_i64_and_exponent(2, 0);
    let pool_in_n = crate::domain::amm_helpers::stamount_as_number(pool_in);
    let pool_out_n = crate::domain::amm_helpers::stamount_as_number(pool_out);
    let fee_mult = protocol::fee_mult(trading_fee);
    let b = pool_in_n * (one - one / fee_mult) / q - two * pool_out_n;
    let c = pool_out_n * pool_out_n - (pool_in_n * pool_out_n) / q;
    let mut proposed = crate::domain::amm_helpers::solve_quadratic_eq_smallest(one, b, c)?;
    if proposed <= RuntimeNumber::zero() {
        return None;
    }
    let constraint = pool_out_n - pool_in_n / (q * fee_mult);
    if constraint <= RuntimeNumber::zero() {
        return None;
    }
    if constraint < proposed {
        proposed = constraint;
    }

    let amounts = |out_number| {
        let out = number_to_amount(pool_out.asset(), out_number, RoundingMode::Downward)?;
        // rippled `getAmounts` keeps a takerGets that rounds down to zero:
        // `swapAssetOut(pool, 0)` is not an error, and `Quality{(in, 0)}` is
        // rate 0, the best quality, so `changeSpotPriceQuality` returns the
        // zero-output offer and `AMMLiquidity::getOffer` drops it as
        // non-positive *without* falling back to `maxOffer` (mainnet
        // 108328631: a 2-drop XRP pool). The input of a zero-output offer is
        // never observed.
        if out.signum() == 0 {
            return Some((pool_in.zeroed(), out));
        }
        // rippled `swapAssetOut`: an output that would empty the pool
        // (`pool.out - assetOut <= 0`) costs `toMaxAmount<TIn>`, so the
        // offer's quality fails the target and `reduceOffer` retries 0.01%
        // smaller. Near-empty pools hit this when the quadratic loses the
        // `I*O/q` term to cancellation (mainnet 108321532/108321579). A
        // negative swap clips to zero.
        let input = if out >= *pool_out {
            protocol::to_max_amount::<STAmount>(pool_in.asset())
        } else {
            amm_swap_asset_out(pool_in, pool_out, &out, trading_fee, amm_rounding_enabled)
                .unwrap_or_else(|| pool_in.zeroed())
        };
        Some((input, out))
    };
    let mut result = amounts(proposed)?;
    if Quality::from_amounts(&Amounts::new(result.0.clone(), result.1.clone())) < target {
        result = amounts(reduce_amm_offer(
            crate::domain::amm_helpers::stamount_as_number(&result.1),
        ))?;
    }
    Some(result)
}

fn amm_offer_starting_with_pays(
    pool_in: &STAmount,
    pool_out: &STAmount,
    target: Quality,
    trading_fee: u16,
    amm_rounding_enabled: bool,
) -> Option<(STAmount, STAmount)> {
    let q = crate::domain::amm_helpers::stamount_as_number(&target.rate());
    if q == RuntimeNumber::zero() {
        return None;
    }
    let _rounding = NumberRoundModeGuard::new(RoundingMode::ToNearest);
    let one = RuntimeNumber::from_i64_and_exponent(1, 0);
    let pool_in_n = crate::domain::amm_helpers::stamount_as_number(pool_in);
    let pool_out_n = crate::domain::amm_helpers::stamount_as_number(pool_out);
    let fee_mult = protocol::fee_mult(trading_fee);
    let b = pool_in_n * (one + fee_mult);
    let c = pool_in_n * pool_in_n - pool_in_n * pool_out_n * q;
    let mut proposed = crate::domain::amm_helpers::solve_quadratic_eq_smallest(fee_mult, b, c)?;
    if proposed <= RuntimeNumber::zero() {
        return None;
    }
    let constraint = pool_out_n * q - pool_in_n / fee_mult;
    if constraint <= RuntimeNumber::zero() {
        return None;
    }
    if constraint < proposed {
        proposed = constraint;
    }

    let amounts = |in_number| {
        let input = number_to_amount(pool_in.asset(), in_number, RoundingMode::Downward)?;
        // rippled `swapAssetIn(pool, 0)` (and any swap that clips) yields a
        // zero output rather than an error; as for takerGets above, the
        // zero-output offer is returned and later dropped by getOffer.
        if input.signum() == 0 {
            return Some((input, pool_out.zeroed()));
        }
        let out = amm_swap_asset_in(pool_in, pool_out, &input, trading_fee, amm_rounding_enabled)
            .unwrap_or_else(|| pool_out.zeroed());
        Some((input, out))
    };
    let mut result = amounts(proposed)?;
    if Quality::from_amounts(&Amounts::new(result.0.clone(), result.1.clone())) < target {
        result = amounts(reduce_amm_offer(
            crate::domain::amm_helpers::stamount_as_number(&result.0),
        ))?;
    }
    Some(result)
}

fn amm_offer_for_clob_quality(
    pool_in: &STAmount,
    pool_out: &STAmount,
    target: Quality,
    trading_fee: u16,
    amm_rounding_enabled: bool,
) -> Option<(STAmount, STAmount)> {
    let result = if pool_out.asset().integral()
        && (!pool_in.asset().integral()
            || crate::domain::amm_helpers::stamount_as_number(&target.rate())
                >= RuntimeNumber::from_i64_and_exponent(1, 0))
    {
        amm_offer_starting_with_gets(pool_in, pool_out, target, trading_fee, amm_rounding_enabled)
    } else {
        amm_offer_starting_with_pays(pool_in, pool_out, target, trading_fee, amm_rounding_enabled)
    }?;
    (Quality::from_amounts(&Amounts::new(result.0.clone(), result.1.clone())) >= target)
        .then_some(result)
}

const AMM_FIBONACCI: [u32; 30] = [
    1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144, 233, 377, 610, 987, 1_597, 2_584, 4_181, 6_765, 10_946,
    17_711, 28_657, 46_368, 75_025, 121_393, 196_418, 317_811, 514_229, 832_040, 1_346_269,
];

fn generate_fibonacci_amm_offer(
    initial_in: &STAmount,
    initial_out: &STAmount,
    current_in: &STAmount,
    current_out: &STAmount,
    trading_fee: u16,
    amm_rounding_enabled: bool,
    iteration: u16,
) -> Option<(STAmount, STAmount)> {
    if iteration as usize >= AMM_FIBONACCI.len() {
        return None;
    }
    // rippled AMMLiquidity: `kInitialFibSeqPct = Number(5) / 20000` is the
    // exact constant 25e-5, and `kInitialFibSeqPct * initialBalances_.in` is
    // one multiplication in the caller's rounding mode before toAmount rounds
    // Upward. Multiplying by 5 and then dividing rounds twice and can land one
    // ULP high (mainnet 107805957: 9893.872922797040 vs ...038).
    let initial_input_number = crate::domain::amm_helpers::stamount_as_number(initial_in)
        * RuntimeNumber::from_i64_and_exponent(25, -5);
    let initial_input = number_to_amount(
        initial_in.asset(),
        initial_input_number,
        RoundingMode::Upward,
    )?;
    let initial_output = amm_swap_asset_in(
        initial_in,
        initial_out,
        &initial_input,
        trading_fee,
        amm_rounding_enabled,
    )?;
    if iteration == 0 {
        return Some((initial_input, initial_output));
    }

    let output_number = {
        let _rounding = NumberRoundModeGuard::new(RoundingMode::Downward);
        crate::domain::amm_helpers::stamount_as_number(&initial_output)
            * RuntimeNumber::from_i64_and_exponent(
                i64::from(AMM_FIBONACCI[usize::from(iteration - 1)]),
                0,
            )
    };
    let output = number_to_amount(current_out.asset(), output_number, RoundingMode::Downward)?;
    if output >= *current_out {
        return None;
    }
    let input = amm_swap_asset_out(
        current_in,
        current_out,
        &output,
        trading_fee,
        amm_rounding_enabled,
    )?;
    Some((input, output))
}

/// Returns rippled's unlimited `AMMLiquidity::maxOffer`, before BookStep
/// applies the transaction's input and output limits.
fn get_amm_offer<V: ApplyView>(
    view: &mut V,
    book: &Book,
    clob_quality: Option<Quality>,
    amm_context: &crate::domain::flow_engine::AmmContext,
) -> Result<Option<SyntheticAmmOffer>, ViewError> {
    if amm_context.max_iterations_reached() {
        return Ok(None);
    }
    // Find AMM SLE for this book
    let amm_keylet = protocol::amm(book.r#in, book.out);
    let Some(amm_sle) = view.read(amm_keylet)? else {
        return Ok(None);
    };

    // An empty AMM object is not a source of synthetic liquidity.
    if amm_sle.get_field_amount(sf("sfLPTokenBalance")).signum() <= 0 {
        return Ok(None);
    }

    // Get AMM account
    let amm_account = amm_sle.get_account_id(sf("sfAccount"));

    // Get trading fee
    let fee_account = amm_context.account();
    let trading_fee = amm_trading_fee(
        u64::from(view.header().parent_close_time),
        &amm_sle,
        Some(&fee_account),
    );

    // `ammAccountHolds`: frozen IOU/MPT assets have no AMM liquidity and IOU
    // balances must carry the book issuer, irrespective of trust-line storage
    // orientation.
    let Some(pool_in_amount) = amm_account_holds(view, &amm_account, book.r#in)? else {
        return Ok(None);
    };
    let Some(pool_out_amount) = amm_account_holds(view, &amm_account, book.out)? else {
        return Ok(None);
    };

    if pool_in_amount.signum() <= 0 || pool_out_amount.signum() <= 0 {
        return Ok(None);
    }

    let amm_rounding_enabled = true;
    let spot_quality = Quality::from_amounts(&Amounts::new(
        pool_in_amount.clone(),
        pool_out_amount.clone(),
    ));
    if let Some(clob) = clob_quality
        && (spot_quality <= clob
            || crate::domain::amm_helpers::within_relative_distance_quality(
                spot_quality,
                clob,
                RuntimeNumber::from_i64_and_exponent(1, -7),
            ))
    {
        return Ok(None);
    }

    let fix_reduced_offers_v2 = view
        .rules()
        .enabled(&protocol::feature_id("fixReducedOffersV2"));
    let fix_amm_v1_2 = view.rules().enabled(&protocol::feature_id("fixAMMv1_2"));
    // rippled AMMLiquidity::getOffer computes the offer inside
    // `try { ... } catch (std::overflow_error&) { return nullopt; }
    // catch (std::exception&) {}`: an arithmetic exception while generating
    // AMM liquidity means "no AMM offer" for this step, never a failed
    // transaction. Contain a panic the same way.
    let generated = basics::contract::try_catch(
        || -> Option<SyntheticAmmOffer> {
        let max_offer = || {
            amm_max_offer_amounts(
                &pool_in_amount,
                &pool_out_amount,
                trading_fee,
                amm_rounding_enabled,
            )
        };
        if amm_context.multi_path() {
            let (initial_in, initial_out) = amm_context.initial_balances(
                (book.r#in, book.out),
                &(pool_in_amount.clone(), pool_out_amount.clone()),
            );
            let Some((offered_in, offered_out)) = generate_fibonacci_amm_offer(
                &initial_in,
                &initial_out,
                &pool_in_amount,
                &pool_out_amount,
                trading_fee,
                amm_rounding_enabled,
                amm_context.iterations(),
            ) else {
                return None;
            };
            let quality = Quality::from_amounts(&Amounts::new(offered_in.clone(), offered_out.clone()));
            if clob_quality.is_some_and(|clob| quality < clob) {
                return None;
            }
            return Some(SyntheticAmmOffer {
                account: amm_account,
                pool_in: pool_in_amount,
                pool_out: pool_out_amount,
                amount_in: offered_in,
                amount_out: offered_out,
                quality,
                trading_fee,
                amm_rounding_enabled,
                multi_path: true,
                fix_reduced_offers_v2,
            });
        }
        let (offered_in, offered_out, offer_quality) = match clob_quality {
            None => {
                let Some((input, out)) = max_offer() else {
                    return None;
                };
                (input, out, spot_quality)
            }
            Some(clob) => {
                match amm_offer_for_clob_quality(
                    &pool_in_amount,
                    &pool_out_amount,
                    clob,
                    trading_fee,
                    amm_rounding_enabled,
                )
                .map(|(input, out)| {
                    let quality = Quality::from_amounts(&Amounts::new(input.clone(), out.clone()));
                    (input, out, quality)
                })
                .or_else(|| {
                    fix_amm_v1_2
                        .then(|| max_offer())
                        .flatten()
                        .filter(|amounts| {
                            Quality::from_amounts(&Amounts::new(amounts.0.clone(), amounts.1.clone()))
                                > clob
                        })
                        .map(|(input, out)| (input, out, spot_quality))
                }) {
                    Some(amounts) => amounts,
                    None => return None,
                }
            }
        };

        Some(SyntheticAmmOffer {
            account: amm_account,
            pool_in: pool_in_amount,
            pool_out: pool_out_amount,
            amount_in: offered_in,
            amount_out: offered_out,
            quality: offer_quality,
            trading_fee,
            amm_rounding_enabled,
            multi_path: false,
            fix_reduced_offers_v2,
        })
        },
    );
    match generated {
        // rippled `AMMLiquidity::getOffer`: a generated offer is returned
        // only when `offer->amount().in > 0 && offer->amount().out > 0`. A
        // tiny pool can round a multi-path Fibonacci slice to zero output;
        // that offer's quality is 0 (rate 0), which orders as the BEST
        // quality and would put a dead strand first (mainnet 108071418).
        Ok(offer) => Ok(offer.filter(amm_offer_has_positive_amounts)),
        Err(panic) => {
            let message = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("unknown panic");
            tracing::error!(target: "ledger", %message, "AMMLiquidity::getOffer exception");
            Ok(None)
        }
    }
}

fn amm_offer_has_positive_amounts(offer: &SyntheticAmmOffer) -> bool {
    offer.amount_in.signum() > 0 && offer.amount_out.signum() > 0
}

/// Non-mutating liquidity ordering key used by flow's ActiveStrands.  This is
/// the BookStep portion of rippled's `qualityUpperBound`: the best currently
/// executable CLOB/AMM tip, before amount limiting.
pub(crate) fn book_quality_upper_bound<V: ApplyView>(
    view: &mut V,
    book: &Book,
    quality_threshold: Option<Quality>,
    amm_context: &crate::domain::flow_engine::AmmContext,
    owner_pays_transfer_fee: bool,
    previous_redeems: bool,
    strand_dst: &AccountID,
    strand_deliver: Asset,
) -> Result<Option<Quality>, ViewError> {
    let clob_offers = get_book_offers(view, book, 1)?;
    let clob = clob_offers.first().map(TraversedBookEntry::quality);
    let generation_quality =
        amm_target_quality(clob, quality_threshold, amm_context.multi_path(), owner_pays_transfer_fee);
    let amm = if amm_quality_estimation_allowed(
        book.domain,
        view.rules().enabled(&protocol::fix_cleanup_3_3_0()),
    ) {
        get_amm_offer(view, book, generation_quality, amm_context)?
    } else {
        None
    };
    let (quality, is_amm, amm_multi_path) = match (clob, amm) {
        (Some(lhs), Some(rhs)) if rhs.quality() > lhs => (rhs.quality(), true, rhs.multi_path),
        (Some(lhs), _) => (lhs, false, false),
        (None, Some(rhs)) => (rhs.quality(), true, rhs.multi_path),
        (None, None) => return Ok(None),
    };

    adjusted_tip_quality(
        view,
        book,
        quality,
        is_amm,
        amm_multi_path,
        owner_pays_transfer_fee,
        previous_redeems,
        strand_dst,
        strand_deliver,
    )
}

/// rippled `BookStep::adjustedTipQuality` (2e915e0476): the tip quality
/// composed with the transfer rates, or `None` under fixCleanup3_5_0 when
/// the composition leaves the representable range (an offer priced at the
/// limit of the range on a book whose input issuer charges a transfer fee),
/// so the strand is not ranked on it. Nothing can be delivered through such
/// an offer; it is removed when a step walks into it. Without the amendment
/// the overflow propagates as before.
#[allow(clippy::too_many_arguments)]
fn adjusted_tip_quality<V: ApplyView>(
    view: &mut V,
    book: &Book,
    offer_quality: Quality,
    is_amm: bool,
    amm_multi_path: bool,
    owner_pays_transfer_fee: bool,
    previous_redeems: bool,
    strand_dst: &AccountID,
    strand_deliver: Asset,
) -> Result<Option<Quality>, ViewError> {
    let fix_cleanup_3_5_0 = view.rules().enabled(&protocol::fix_cleanup_3_5_0());
    match basics::contract::try_catch(|| {
        adjust_quality_with_fees(
            view,
            book,
            offer_quality,
            is_amm,
            amm_multi_path,
            owner_pays_transfer_fee,
            previous_redeems,
            strand_dst,
            strand_deliver,
        )
    }) {
        Ok(quality) => quality.map(Some),
        Err(payload)
            if fix_cleanup_3_5_0
                && basics::contract::exception_kind(payload.as_ref()).is_overflow() =>
        {
            Ok(None)
        }
        Err(payload) => basics::contract::rethrow(payload),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn book_quality_function<V: ApplyView>(
    view: &mut V,
    book: &Book,
    quality_threshold: Option<Quality>,
    amm_context: &crate::domain::flow_engine::AmmContext,
    owner_pays_transfer_fee: bool,
    previous_redeems: bool,
    strand_dst: &AccountID,
    strand_deliver: Asset,
) -> Result<Option<QualityFunction>, ViewError> {
    let clob_offers = get_book_offers(view, book, 1)?;
    let clob = clob_offers.first().map(TraversedBookEntry::quality);
    let target = amm_target_quality(
        clob,
        quality_threshold,
        amm_context.multi_path(),
        owner_pays_transfer_fee,
    );
    let amm = if amm_quality_estimation_allowed(
        book.domain,
        view.rules().enabled(&protocol::fix_cleanup_3_3_0()),
    ) {
        get_amm_offer(view, book, target, amm_context)?
    } else {
        None
    };
    let choose_amm = match (clob, amm.as_ref()) {
        (Some(lhs), Some(rhs)) => rhs.quality() > lhs,
        (None, Some(_)) => true,
        _ => false,
    };
    if choose_amm {
        let Some(offer) = amm else {
            return Ok(None);
        };
        if offer.multi_path {
            let Some(quality) = adjusted_tip_quality(
                view,
                book,
                offer.quality(),
                true,
                true,
                owner_pays_transfer_fee,
                previous_redeems,
                strand_dst,
                strand_deliver,
            )?
            else {
                return Ok(None);
            };
            return Ok(Some(QualityFunction::from_quality(
                quality,
                QualityFunctionClobLikeTag,
            )));
        }
        let compose_input_rate =
            should_compose_single_path_input_rate(previous_redeems, owner_pays_transfer_fee);
        let mut qf = if compose_input_rate {
            let tr = transfer_rate_for_asset(view, book.r#in, Some(strand_dst), strand_deliver)?;
            let input = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(i64::from(tr)));
            let output =
                STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(i64::from(QUALITY_ONE)));
            QualityFunction::from_quality(
                Quality::from_amounts(&Amounts::new(input, output)),
                QualityFunctionClobLikeTag,
            )
        } else {
            let one = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(1));
            QualityFunction::from_quality(
                Quality::from_amounts(&Amounts::new(one.clone(), one)),
                QualityFunctionClobLikeTag,
            )
        };
        qf.combine(&QualityFunction::from_amm(
            &Amounts::new(offer.pool_in, offer.pool_out),
            offer.trading_fee,
            QualityFunctionAmmTag,
        ));
        Ok(Some(qf))
    } else {
        match clob {
            Some(quality) => Ok(adjusted_tip_quality(
                view,
                book,
                quality,
                false,
                false,
                owner_pays_transfer_fee,
                previous_redeems,
                strand_dst,
                strand_deliver,
            )?
            .map(|quality| QualityFunction::from_quality(quality, QualityFunctionClobLikeTag))),
            None => Ok(None),
        }
    }
}

/// rippled `BookStep::getQualityFunc` (fixAMMv1_1 retired, #8226): a
/// single-path AMM quality function always composes the incoming transfer
/// rate when the previous step redeems, for payments and offer crossing
/// alike. (Pre-retirement: `previous_redeems && (!offer_crossing ||
/// fixAMMv1_1)`, and fixAMMv1_1 is permanently on.)
fn should_compose_single_path_input_rate(previous_redeems: bool, _offer_crossing: bool) -> bool {
    previous_redeems
}

#[allow(clippy::too_many_arguments)]
fn adjust_quality_with_fees<V: ApplyView>(
    view: &mut V,
    book: &Book,
    offer_quality: Quality,
    is_amm: bool,
    amm_multi_path: bool,
    owner_pays_transfer_fee: bool,
    previous_redeems: bool,
    strand_dst: &AccountID,
    strand_deliver: Asset,
) -> Result<Quality, ViewError> {
    // BookOfferCrossingStep deliberately returns the raw upper bound for CLOB
    // and multipath AMM liquidity. For a single-path AMM, the incoming
    // transfer rate is part of the nonlinear quality upper bound.
    if owner_pays_transfer_fee && (!is_amm || amm_multi_path)
    {
        return Ok(offer_quality);
    }

    let tr_in = if previous_redeems {
        transfer_rate_for_asset(view, book.r#in, Some(strand_dst), strand_deliver)?
    } else {
        QUALITY_ONE
    };
    // AMM synthetic offers waive the output transfer fee. Payments charge it
    // only when their BookStep policy says the offer owner pays it.
    let tr_out = if !is_amm && owner_pays_transfer_fee {
        transfer_rate_for_asset(view, book.out, Some(strand_dst), strand_deliver)?
    } else {
        QUALITY_ONE
    };
    Ok(compose_transfer_quality(offer_quality, tr_in, tr_out))
}

fn compose_transfer_quality(offer_quality: Quality, tr_in: u32, tr_out: u32) -> Quality {
    let input = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(i64::from(tr_in)));
    let output = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(i64::from(tr_out)));
    protocol::composed_quality(
        Quality::from_amounts(&Amounts::new(input, output)),
        offer_quality,
    )
}

fn amm_account_holds<V: ApplyView>(
    view: &mut V,
    amm_account: &AccountID,
    asset: Asset,
) -> Result<Option<STAmount>, ViewError> {
    match asset {
        Asset::Issue(issue) if issue.native() => {
            let keylet =
                protocol::account_keylet(basics::base_uint::Uint160::from_void(amm_account.data()));
            Ok(view
                .read(keylet)?
                .map(|entry| entry.get_field_amount(sf("sfBalance"))))
        }
        Asset::Issue(issue) => {
            if ripple_state_helpers::try_is_frozen(view, amm_account, &issue)? {
                return Ok(Some(STAmount::new_with_asset(
                    sf("sfAmount"),
                    asset,
                    0,
                    0,
                    false,
                )));
            }
            // rippled ammAccountHolds reads the pool without the balance hook.
            let balance = ripple_state_helpers::try_trust_line_balance_raw(
                view,
                amm_account,
                &issue.account,
                issue.currency,
            )?;
            Ok(Some(normalize_amount_to_asset(&balance, asset)))
        }
        Asset::MPTIssue(issue) => {
            if crate::mptoken_helpers::is_frozen_mpt(view, amm_account, &issue)? {
                return Ok(Some(STAmount::new_with_asset(
                    sf("sfAmount"),
                    asset,
                    0,
                    0,
                    false,
                )));
            }
            let Some(token) = view.read(protocol::mptoken_keylet_from_mptid(
                issue.mpt_id(),
                basics::base_uint::Uint160::from_void(amm_account.data()),
            ))?
            else {
                return Ok(None);
            };
            Ok(Some(STAmount::from_mpt_amount(
                sf("sfAmount"),
                MPTAmount::from_value(token.get_field_u64(sf("sfMPTAmount")) as i64),
                issue,
            )))
        }
    }
}

/// Execute an AMM swap: update pool balances.
fn execute_amm_trade<V: ApplyView>(
    view: &mut V,
    amm_account: &AccountID,
    book_in: &Asset,
    book_out: &Asset,
    amount_in: &STAmount,  // what taker pays (goes into AMM pool)
    amount_out: &STAmount, // what taker gets (comes out of AMM pool)
) -> Ter {
    // rippled AMMOffer::send constructs each transferred STAmount with the
    // exact Book asset (`toSTAmount(ofrAmt.in, book_.in)` / book_.out). Pool
    // math may carry the issuer identity from a stored RippleState balance;
    // forwarding that temporary identity to account_send can miss the
    // canonical AMM pool line and create a new receiver-owned trust line.
    let amount_in = normalize_amount_to_asset(amount_in, *book_in);
    let amount_out = normalize_amount_to_asset(amount_out, *book_out);

    // Taker pays amount_in to AMM (AMM receives book_in)
    let res = ripple_state_helpers::account_send_allow_mpt_overflow(
        view,
        &book_in.issuer(),
        amm_account,
        &amount_in,
    );
    if res != Ter::TES_SUCCESS {
        return res;
    }
    // AMM pays amount_out to taker (AMM sends book_out)
    ripple_state_helpers::account_send_allow_mpt_overflow(
        view,
        amm_account,
        &book_out.issuer(),
        &amount_out,
    )
}

/// Remove a consumed offer — reference offerDelete parity.
/// Removes from owner directory, book directory, adjusts owner count, erases SLE.
fn remove_consumed_offer<V: ApplyView>(view: &mut V, offer_sle: &STLedgerEntry) -> Ter {
    match crate::offer_helpers::offer_delete(view, Arc::new(offer_sle.clone())) {
        Ok(ter) => ter,
        Err(_) => Ter::TEF_BAD_LEDGER,
    }
}

/// Transaction-context-free identity fields for malformed-book diagnostics.
fn book_asset_identity(asset: Asset) -> (String, String) {
    match asset {
        Asset::Issue(issue) => (
            protocol::currency_to_string(issue.currency),
            protocol::to_base58(issue.account),
        ),
        Asset::MPTIssue(issue) => (
            format!("MPT:{:?}", issue.mpt_id()),
            protocol::to_base58(issue.issuer()),
        ),
    }
}

/// rippled `BookTip`/`FlowOfferStream` traversal: one `succ` per quality
/// directory and each directory page read only when the stream reaches it.
///
/// It yields exactly the entries an eager walk taken at the start of the step
/// would, in the same order. Every mutation a BookStep makes while iterating
/// (offer consumption, `offerDelete`, dangling-index erase) touches only
/// entries already yielded: a page still holding unyielded keys is never
/// deleted, its `sfIndexNext` is captured when the page is first read, and
/// `succ` from the previous quality root is unaffected by that root being
/// deleted.
struct BookOfferCursor {
    book_end: basics::base_uint::Uint256,
    current_key: basics::base_uint::Uint256,
    quality: Option<(protocol::Keylet, Quality)>,
    page_keylet: Option<protocol::Keylet>,
    page_keys: std::collections::VecDeque<basics::base_uint::Uint256>,
    next_page: u64,
    yielded: usize,
    max: usize,
    exhausted: bool,
}

impl BookOfferCursor {
    fn new(book: &Book, max: u32) -> Self {
        let proto_book = protocol::Book {
            r#in: book.r#in,
            out: book.out,
            domain: book.domain,
        };
        let consistent = protocol::is_consistent_book(proto_book);
        if !consistent {
            // Diagnostics only: retain the protocol-owned assertion and do not
            // normalize, reject, or otherwise change offer selection/state here.
            let (input_currency, input_issuer) = book_asset_identity(book.r#in);
            let (output_currency, output_issuer) = book_asset_identity(book.out);
            tracing::warn!(
                target: "ledger",
                book_input_currency = %input_currency,
                book_input_issuer = %input_issuer,
                book_output_currency = %output_currency,
                book_output_issuer = %output_issuer,
                consistent,
                "[book_step] inconsistent book passed to get_book_offers"
            );
        }
        let book_base = protocol::get_book_base(proto_book);
        Self {
            book_end: protocol::get_quality_next(book_base),
            current_key: book_base,
            quality: None,
            page_keylet: None,
            page_keys: std::collections::VecDeque::new(),
            next_page: 0,
            yielded: 0,
            max: max as usize,
            exhausted: false,
        }
    }

    fn next<V: ApplyView>(&mut self, view: &mut V) -> Result<Option<TraversedBookEntry>, ViewError> {
        loop {
            if self.exhausted || self.yielded >= self.max {
                return Ok(None);
            }
            if let (Some((_, quality)), Some(page_keylet)) = (self.quality, self.page_keylet)
                && let Some(offer_key) = self.page_keys.pop_front()
            {
                self.yielded += 1;
                let offer_keylet =
                    protocol::Keylet::new(protocol::LedgerEntryType::Offer, offer_key);
                return Ok(Some(match view.peek(offer_keylet)? {
                    Some(offer_sle) => TraversedBookEntry::Offer(TraversedOffer {
                        sle: offer_sle.as_ref().clone(),
                        quality,
                    }),
                    None => TraversedBookEntry::Missing {
                        directory_page: page_keylet,
                        offer_key,
                        quality,
                    },
                }));
            }
            // Current page drained: follow sfIndexNext, or move to the next
            // quality directory through `succ`.
            let page = match (self.quality, self.page_keylet) {
                (Some(_), Some(_)) if self.next_page != 0 => Some(self.next_page),
                (Some(_), None) => Some(0),
                _ => None,
            };
            if let (Some(page), Some((root, _))) = (page, self.quality) {
                let page_keylet = protocol::page_keylet(root, page);
                // `peek` preserves staged erases; `read` would resurrect a page
                // removed earlier in this flow pass.
                if let Some(dir) = view.peek(page_keylet)? {
                    self.page_keys = if dir.is_field_present(sf("sfIndexes")) {
                        dir.get_field_v256(sf("sfIndexes")).value().iter().copied().collect()
                    } else {
                        std::collections::VecDeque::new()
                    };
                    self.next_page = dir.get_field_u64(sf("sfIndexNext"));
                    self.page_keylet = Some(page_keylet);
                    continue;
                }
            }
            // Next quality directory.
            match view.succ(self.current_key, Some(self.book_end))? {
                Some(quality_root_key) => {
                    let root = protocol::Keylet::new(
                        protocol::LedgerEntryType::DirectoryNode,
                        quality_root_key,
                    );
                    let quality = Quality::from_value(protocol::quality_from_key(quality_root_key));
                    self.quality = Some((root, quality));
                    self.page_keylet = None;
                    self.page_keys.clear();
                    self.next_page = 0;
                    self.current_key = quality_root_key;
                }
                None => {
                    self.exhausted = true;
                }
            }
        }
    }
}

fn get_book_offers<V: ApplyView>(
    view: &mut V,
    book: &Book,
    max: u32,
) -> Result<Vec<TraversedBookEntry>, ViewError> {
    let mut cursor = BookOfferCursor::new(book, max);
    let mut offers = Vec::new();
    while let Some(entry) = cursor.next(view)? {
        offers.push(entry);
    }
    Ok(offers)
}

/// Mirrors OfferStream.cpp `erase`: remove a dangling index from the current
/// page but deliberately do not use dirRemove or erase an empty directory.
/// That historical behavior is consensus-significant.
fn erase_dangling_offer_index<V: ApplyView>(
    view: &mut V,
    directory_page: protocol::Keylet,
    offer_key: basics::base_uint::Uint256,
) -> Result<(), ViewError> {
    let Some(directory) = view.peek(directory_page)? else {
        return Ok(());
    };
    let mut indexes = directory.get_field_v256(sf("sfIndexes")).value().to_vec();
    let Some(position) = indexes.iter().position(|index| *index == offer_key) else {
        return Ok(());
    };
    indexes.remove(position);
    let mut object = directory.clone_as_object();
    object.set_field_v256(
        sf("sfIndexes"),
        protocol::STVector256::from_values(sf("sfIndexes"), indexes),
    );
    view.update(Arc::new(STLedgerEntry::from_stobject(
        object,
        *directory.key(),
    )))
}

/// Get the funds available for an offer owner to deliver.
pub(crate) fn get_owner_funds<V: ApplyView>(
    view: &mut V,
    owner: &AccountID,
    default_amount: &STAmount,
) -> Result<STAmount, ViewError> {
    let asset = default_amount.asset();
    if asset.native() {
        // XRP: balance minus reserve
        let acct_keylet =
            protocol::account_keylet(basics::base_uint::Uint160::from_void(owner.data()));
        let account = view.peek(acct_keylet)?;
        if let Some(sle) = account {
            let balance = view
                .balance_hook_iou(
                    *owner,
                    protocol::xrp_account(),
                    sle.get_field_amount(sf("sfBalance")),
                )
                .xrp()
                .drops();
            let reserve = if crate::is_pseudo_account(&sle) {
                0
            } else {
                let owner_count = view
                    .owner_count_hook(*owner, crate::OwnerCounts::from_sle(&sle))
                    .count();
                crate::effective_account_reserve_with_owner_count(
                    view.fees(),
                    &sle,
                    owner_count,
                    0,
                    0,
                ) as i64
            };
            let available = balance - reserve;
            if available <= 0 {
                return Ok(STAmount::default());
            }
            // The reverse XRP endpoint may have credited this disposable
            // sandbox with Flow's native delivery sentinel.  rippled keeps
            // owner funds as a typed XRPAmount here, so extracting the
            // balance-minus-reserve does not run STAmount's network-amount
            // canonicalizer a second time.  Preserve that internal value;
            // the forward pass constrains it before any ledger commit.
            return Ok(STAmount::new_native(available as u64, false));
        }
        return Ok(STAmount::default());
    }
    if let Asset::MPTIssue(issue) = asset {
        if *owner == issue.issuer() {
            let issuance = view.read(protocol::mpt_issuance_keylet_from_mptid(issue.mpt_id()))?;
            let available = issuance
                .as_deref()
                .map(crate::mptoken_helpers::available_mpt_amount)
                .unwrap_or(0);
            return Ok(STAmount::from_mpt_amount(
                sf("sfAmount"),
                MPTAmount::from_value(available),
                issue,
            ));
        }
        let token_keylet = protocol::mptoken_keylet_from_mptid(
            issue.mpt_id(),
            basics::base_uint::Uint160::from_void(owner.data()),
        );
        let token = view.peek(token_keylet)?;
        let Some(token) = token else {
            return Ok(STAmount::from_mpt_amount(
                sf("sfAmount"),
                MPTAmount::new(),
                issue,
            ));
        };
        if crate::mptoken_helpers::is_frozen_mpt(view, owner, &issue)?
            || crate::mptoken_helpers::require_auth_mpt_with_type(
                view,
                &issue,
                owner,
                crate::mptoken_helpers::MPTAuthType::Strong,
            )? != Ter::TES_SUCCESS
        {
            return Ok(STAmount::from_mpt_amount(
                sf("sfAmount"),
                MPTAmount::new(),
                issue,
            ));
        }
        return Ok(STAmount::from_mpt_amount(
            sf("sfAmount"),
            MPTAmount::from_value(token.get_field_u64(sf("sfMPTAmount")) as i64),
            issue,
        ));
    }
    let Asset::Issue(issue) = asset else {
        unreachable!("handled above");
    };
    if *owner == issue.issuer() {
        // IOU issuers self-fund precisely the offer's output amount. Using a
        // synthetic fixed-exponent maximum can underfund valid large offers.
        return Ok(default_amount.clone());
    }
    // OfferStream's accountFunds(..., ZeroIfFrozen) treats both ordinary and
    // deep freeze as zero. Deep freeze is symmetric and blocks receipt as
    // well as spend.
    if ripple_state_helpers::try_is_frozen(view, owner, &issue)?
        || offer_owner_deep_frozen(view, asset, owner)?
    {
        return Ok(default_amount.zeroed());
    }
    // LP tokens backed by a non-transferable MPT are not spendable. The
    // helper is a no-op for ordinary IOU issuers and non-MPT AMM pools.
    if crate::mptoken_helpers::can_transfer_lp_token(view, owner, owner, &issue.issuer())?
        != Ter::TES_SUCCESS
    {
        return Ok(default_amount.zeroed());
    }
    ripple_state_helpers::try_account_holds(view, owner, &issue.account, issue.currency)
}

/// Result of offer consumption computation.
/// and offer amounts (what the offer owner receives/gives).
struct OfferConsumption {
    /// What the taker pays (includes input transfer rate)
    step_in: STAmount,
    /// What the taker receives (= ofrAmt.out, used for step output)
    step_out: STAmount,
    /// What the offer owner receives (= ofrAmt.in, no rate)
    offer_in: STAmount,
    /// What the offer owner gives (includes output transfer rate)
    owner_gives: STAmount,
    /// The actual offer output consumed (= ofrAmt.out, for updating offer SLE)
    offer_out: STAmount,
    /// True only when the FORWARD pass strictly input-capped this offer
    /// (pre-limit step_in > remaining_in). rippled BookStep.cpp fwdImp pins
    /// `result.in = in` and sets `processMore = false` in this branch so the
    /// book loop stops with remainingIn exactly zero. We mirror that pin to
    /// avoid a representable IOU re-sum dust that would otherwise let the
    /// forward loop visit one extra resting offer (consensus fork).
    input_capped_in_forward: bool,
    /// True when `limitStepOut` fired (the offer's step output exceeded the
    /// remaining requested output). In rippled revImp the callback then
    /// returns `offer.fullyConsumed()` instead of `true`, so the stream does
    /// NOT step past (and therefore does not delete) the tip.
    output_capped: bool,
}

impl OfferConsumption {
    /// Match rippled fwdImp's accepted reverse-cache reconciliation, which
    /// pins the step amounts to the exact remaining cache boundary after
    /// limitStepOut has proven that the required input is exact.
    fn reconcile_step_to_cache(&mut self, remaining_in: &STAmount, remaining_out: &STAmount) {
        self.step_in = remaining_in.clone();
        self.step_out = remaining_out.clone();
    }
}

/// Compute how much of an offer to consume, applying transfer rates.
///   stpAmt.in = mulRatio(ofrAmt.in, ofrInRate, QUALITY_ONE, true)
/// rippled `TOffer::isFunded`: the owner issues the IOU the offer sells.
fn offer_is_funded(owner: &AccountID, taker_gets: &STAmount) -> bool {
    matches!(taker_gets.asset(), Asset::Issue(issue) if !issue.native() && issue.issuer() == *owner)
}

///   ownerGives = mulRatio(ofrAmt.out, ofrOutRate, QUALITY_ONE,
///                         isMptOutput)
///   If funds < ownerGives: recompute from available funds
///   If remaining_out < stpAmt.out: recompute from requested output
///   If remaining_in < stpAmt.in: recompute from remaining input
#[allow(clippy::too_many_arguments)]
fn compute_offer_consumption(
    pass: BookStepPass,
    remaining_in: &STAmount,
    remaining_out: &STAmount,
    taker_pays: &STAmount,
    taker_gets: &STAmount,
    owner_funds: &STAmount,
    offer_is_funded: bool,
    offer_quality: Quality,
    transfer_rate_in: u32,
    transfer_rate_out: u32,
    fix_reduced_offers_v2: bool,
) -> OfferConsumption {
    compute_offer_consumption_tracked(
        pass,
        remaining_in,
        remaining_out,
        taker_pays,
        taker_gets,
        owner_funds,
        offer_is_funded,
        offer_quality,
        transfer_rate_in,
        transfer_rate_out,
        fix_reduced_offers_v2,
        &std::cell::Cell::new(false),
    )
}

/// [`compute_offer_consumption`], setting `callback_entered` once the part
/// rippled's `forEachOffer` computes before invoking the revImp/fwdImp
/// callback (transfer rates and the owner-funds limit) has succeeded.
#[allow(clippy::too_many_arguments)]
fn compute_offer_consumption_tracked(
    pass: BookStepPass,
    remaining_in: &STAmount,
    remaining_out: &STAmount,
    taker_pays: &STAmount,
    taker_gets: &STAmount,
    owner_funds: &STAmount,
    offer_is_funded: bool,
    offer_quality: Quality,
    transfer_rate_in: u32,
    transfer_rate_out: u32,
    fix_reduced_offers_v2: bool,
    callback_entered: &std::cell::Cell<bool>,
) -> OfferConsumption {
    let ofr_in = taker_pays.clone();
    let ofr_out = taker_gets.clone();

    // reference: stpAmt.in = mulRatio(ofrAmt.in, ofrInRate, QUALITY_ONE, true)
    let mut stp_in = mul_ratio_amount(&ofr_in, transfer_rate_in, QUALITY_ONE, true);
    let mut stp_out = ofr_out.clone();
    let mut owner_gives = offer_owner_gives(&ofr_out, transfer_rate_out);
    let mut actual_ofr_in = ofr_in;
    let mut actual_ofr_out = ofr_out;
    let mut input_capped_in_forward = false;
    let mut output_capped = false;
    // TOffer retains the BookDirectory quality supplied by BookTip. Every
    // subsequent limitIn/limitOut operation uses it even after owner funding
    // or an earlier crossing has reduced the working offer amounts.

    // rippled BookStep::forEachOffer: `funds = offer.isFunded() ? ownerGives
    // : offers.ownerFunds()`. An IOU issuer owning the offer has unlimited
    // funds, so the grossed-up amount (offer output plus transfer fee) is
    // never limited. OfferStream's ownerFunds for an issuer is only the
    // offer's TakerGets, which is smaller than ownerGives when the issuer has
    // a transfer rate (testnet forks 21603107..21604683, RLUSD).
    // reference: if (funds < ownerGives) — limit by owner funding
    if !offer_is_funded && *owner_funds < owner_gives {
        owner_gives = owner_funds.clone();
        stp_out = mul_ratio_amount(&owner_gives, QUALITY_ONE, transfer_rate_out, false);
        let limited = offer_quality.ceil_out_strict(
            &Amounts::new(actual_ofr_in, actual_ofr_out),
            &stp_out,
            false,
        );
        actual_ofr_in = limited.r#in;
        actual_ofr_out = limited.out;
        stp_in = mul_ratio_amount(&actual_ofr_in, transfer_rate_in, QUALITY_ONE, true);
    }

    callback_entered.set(true);

    // rippled revImp limits output then input. fwdImp limits input only;
    // reconciliation invokes only limitStepOut before comparing required input.
    let limit_order: &[bool] = match pass {
        BookStepPass::Forward => &[false],
        BookStepPass::Reverse => &[true, false],
        BookStepPass::OutputOnly => &[true],
    };
    for &output_limit in limit_order {
        if output_limit {
            if *remaining_out < stp_out {
                output_capped = true;
                let offer_amounts = Amounts::new(actual_ofr_in.clone(), actual_ofr_out.clone());
                let clipped = offer_quality.ceil_out_strict(&offer_amounts, remaining_out, true);
                actual_ofr_in = clipped.r#in;
                actual_ofr_out = clipped.out;
                stp_out = actual_ofr_out.clone();
                owner_gives = offer_owner_gives(&stp_out, transfer_rate_out);
                stp_in = mul_ratio_amount(&actual_ofr_in, transfer_rate_in, QUALITY_ONE, true);
            }
        } else if *remaining_in < stp_in {
            // rippled BookStep.cpp fwdImp strict input-cap branch: this offer
            // would consume more than the remaining input, so it is capped to
            // exactly remaining_in and the book loop must stop with no residual
            // (result.in pinned to `in`, processMore=false). Record it so the
            // caller pins total_in to max_in instead of re-summing (which can
            // leave IOU dust and over-consume the next offer).
            if pass == BookStepPass::Forward {
                input_capped_in_forward = true;
            }
            stp_in = remaining_in.clone();
            let in_lmt = mul_ratio_amount(&stp_in, QUALITY_ONE, transfer_rate_in, false);
            let offer_amounts = Amounts::new(actual_ofr_in.clone(), actual_ofr_out.clone());
            let limited = if fix_reduced_offers_v2 {
                // TOffer::limitIn selects the strict implementation under the
                // amendment and deliberately rounds down. This one-ulp behavior
                // is consensus-significant for fractional IOU offers.
                offer_quality.ceil_in_strict(&offer_amounts, &in_lmt, false)
            } else {
                offer_quality.ceil_in(&offer_amounts, &in_lmt)
            };
            actual_ofr_in = limited.r#in;
            actual_ofr_out = limited.out;
            stp_out = actual_ofr_out.clone();
            owner_gives = offer_owner_gives(&stp_out, transfer_rate_out);
        }
    }

    OfferConsumption {
        step_in: stp_in,
        step_out: stp_out.clone(),
        offer_in: actual_ofr_in,
        owner_gives,
        offer_out: actual_ofr_out,
        input_capped_in_forward,
        output_capped,
    }
}

/// Apply the offer-output transfer rate to the amount actually debited from
/// the owner. Pinned rippled rounds upward for integral MPT output and retains
/// historical non-integral IOU rounding otherwise.
pub fn offer_owner_gives(amount: &STAmount, transfer_rate_out: u32) -> STAmount {
    let round_up = matches!(amount.asset(), Asset::MPTIssue(_));
    mul_ratio_amount(amount, transfer_rate_out, QUALITY_ONE, round_up)
}

/// When round_up=true, rounds away from zero. When false, rounds toward zero.
fn mul_ratio_amount(
    amount: &STAmount,
    numerator: u32,
    denominator: u32,
    round_up: bool,
) -> STAmount {
    if numerator == denominator {
        return amount.clone();
    }
    if amount.native() {
        let drops = amount.xrp().drops();
        let result = if round_up {
            (drops as i128 * numerator as i128 + denominator as i128 - 1) / denominator as i128
        } else {
            (drops as i128 * numerator as i128) / denominator as i128
        };
        STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(result as i64))
    } else {
        match amount.asset() {
            Asset::MPTIssue(issue) => {
                let value = amount.mpt().value();
                let result = if round_up {
                    (value as i128 * numerator as i128 + denominator as i128 - 1)
                        / denominator as i128
                } else {
                    (value as i128 * numerator as i128) / denominator as i128
                };
                STAmount::from_mpt_amount(
                    protocol::get_field_by_symbol("sfAmount"),
                    MPTAmount::from_value(result as i64),
                    issue,
                )
            }
            Asset::Issue(issue) => {
                let iou = amount.iou();
                let adjusted =
                    crate::domain::mul_ratio::mul_ratio(iou, numerator, denominator, round_up);
                STAmount::from_iou_amount(
                    protocol::get_field_by_symbol("sfAmount"),
                    adjusted,
                    issue,
                )
            }
        }
    }
}

/// Execute the trade: transfer assets between path and offer owner.
fn execute_offer_trade<V: ApplyView>(
    view: &mut V,
    offer_owner: &AccountID,
    book_in: &Asset,
    book_out: &Asset,
    amount_in: &STAmount,
    amount_out: &STAmount,
    offer_out: &STAmount,
) -> Ter {
    // Credit offer owner with amount_in (they receive what taker pays)
    let res = ripple_state_helpers::account_send_allow_mpt_overflow(
        view,
        &book_in.issuer(),
        offer_owner,
        amount_in,
    );
    if res != Ter::TES_SUCCESS {
        return res;
    }
    // Debit offer owner of amount_out (they give what taker gets)
    let result = ripple_state_helpers::account_send_allow_mpt_overflow(
        view,
        offer_owner,
        &book_out.issuer(),
        amount_out,
    );
    if result != Ter::TES_SUCCESS {
        return result;
    }
    if let Asset::MPTIssue(issue) = book_out
        && *offer_owner == issue.issuer()
    {
        let issuance = match view.read(protocol::mpt_issuance_keylet_from_mptid(issue.mpt_id())) {
            Ok(Some(issuance)) => issuance,
            Ok(None) => return Ter::TEC_OBJECT_NOT_FOUND,
            Err(_) => return Ter::TEF_BAD_LEDGER,
        };
        view.issuer_self_debit_hook_mpt(
            *issue,
            offer_out.mpt().value() as u64,
            crate::mptoken_helpers::available_mpt_amount(&issuance),
        );
    }
    Ter::TES_SUCCESS
}

/// Result from estimate/execute that strand.rs expects
pub struct BookStepOutput {
    pub actual_amount_in: STAmount,
    pub actual_amount_out: STAmount,
    pub quality: protocol::Quality,
}

/// Estimate how much output a book step can produce for a given input.
pub fn estimate_explicit_book_step<V: crate::ReadView>(
    _view: &V,
    _source_asset: Asset,
    requested_out: &STAmount,
) -> Result<Option<BookStepOutput>, crate::ViewError> {
    let quality = protocol::Quality::from_amounts(&protocol::Amounts::new(
        requested_out.clone(),
        requested_out.clone(),
    ));
    Ok(Some(BookStepOutput {
        actual_amount_in: requested_out.clone(),
        actual_amount_out: requested_out.clone(),
        quality,
    }))
}

/// Execute a book step as part of a strand.
pub fn execute_explicit_book_step<V: ApplyView>(
    view: &mut V,
    _src_account: &AccountID,
    _dst_account: &AccountID,
    max_in: &STAmount,
    max_out: &STAmount,
    _domain: Option<()>,
) -> Result<Option<BookStepOutput>, crate::ViewError> {
    // Determine book from the amount issues
    let book = Book {
        r#in: max_in.asset(),
        out: max_out.asset(),
        domain: None,
    };
    let result = execute_book_step(view, &book, max_in, max_out, true, None, None);
    if result.ter == Ter::TES_SUCCESS && result.amount_out.signum() > 0 {
        let quality = protocol::Quality::from_amounts(&protocol::Amounts::new(
            result.amount_in.clone(),
            result.amount_out.clone(),
        ));
        Ok(Some(BookStepOutput {
            actual_amount_in: result.amount_in,
            actual_amount_out: result.amount_out,
            quality,
        }))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
#[path = "book_step_success_path_tests.rs"]
mod success_path_tests;

#[cfg(test)]
#[path = "book_step_fork_repro_tests.rs"]
mod fork_repro_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use basics::base_uint::{Uint192, Uint256};
    use protocol::{ApplyFlags, Currency, Issue, MPTIssue, STArray, STObject, StBase};

    use crate::{ApplyViewImpl, Fees, Ledger, LedgerHeader, ReadView, ReadViewTx, Rules};

    #[derive(Debug)]
    struct FaultingReadView {
        base: Ledger,
    }

    impl ReadView for FaultingReadView {
        fn open(&self) -> bool {
            false
        }
        fn header(&self) -> LedgerHeader {
            ReadView::header(&self.base)
        }
        fn fees(&self) -> Fees {
            ReadView::fees(&self.base)
        }
        fn rules(&self) -> Rules {
            ReadView::rules(&self.base)
        }
        fn exists(&self, _: protocol::Keylet) -> Result<bool, ViewError> {
            Err(ViewError::Conversion(
                "fault-injected offer auth read".into(),
            ))
        }
        fn succ(&self, _: Uint256, _: Option<Uint256>) -> Result<Option<Uint256>, ViewError> {
            Err(ViewError::Conversion(
                "fault-injected offer auth read".into(),
            ))
        }
        fn read(&self, _: protocol::Keylet) -> Result<Option<Arc<STLedgerEntry>>, ViewError> {
            Err(ViewError::Conversion(
                "fault-injected offer auth read".into(),
            ))
        }
        fn sles(&self) -> Result<Vec<Arc<STLedgerEntry>>, ViewError> {
            Err(ViewError::Conversion(
                "fault-injected offer auth read".into(),
            ))
        }
        fn tx_exists(&self, key: Uint256) -> Result<bool, ViewError> {
            ReadView::tx_exists(&self.base, key)
        }
        fn tx_read(&self, key: Uint256) -> Result<Option<ReadViewTx>, ViewError> {
            ReadView::tx_read(&self.base, key)
        }
        fn txs(&self) -> Result<Vec<ReadViewTx>, ViewError> {
            ReadView::txs(&self.base)
        }
    }

    /// rippled TOffer::isFunded: an IOU issuer selling its own IOU has
    /// unlimited funds, so ownerGives (output plus transfer fee) is not
    /// limited by the offer's TakerGets.
    #[test]
    fn issuer_owned_offer_with_transfer_fee_is_consumed_in_full() {
        let issuer = AccountID::from_array([0x51; 20]);
        let issue = protocol::Issue::new(protocol::currency_from_string("USD"), issuer);
        let usd = |v: i64| STAmount::from_iou_amount(sf("sfAmount"), protocol::IOUAmount::from_parts(v, 0).expect("usd"), issue);
        let xrp = |d: i64| STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(d));
        let quality = Quality::from_amounts(&Amounts::new(xrp(1_000_000), usd(10)));
        let rate = 1_003_877_278; // RLUSD testnet transfer rate
        let run = |funded| compute_offer_consumption(
            BookStepPass::Reverse, &xrp(100_000_000), &usd(1_000), &xrp(1_000_000), &usd(10),
            &usd(10), funded, quality, QUALITY_ONE, rate, true,
        );
        assert!(offer_is_funded(&issuer, &usd(10)));
        assert!(!offer_is_funded(&AccountID::from_array([0x52; 20]), &usd(10)));
        let funded = run(true);
        assert_eq!(funded.step_out, usd(10), "issuer-owned offer is consumed in full");
        let limited = run(false);
        assert!(limited.step_out < usd(10), "a holder with only 10 USD pays the fee from it");
    }

    #[test]
    fn mpt_offer_owner_transfer_charge_rounds_up_like_rippled() {
        let issue = MPTIssue::new(Uint192::from_array([0x5A; 24]));
        let principal =
            STAmount::from_mpt_amount(sf("sfAmount"), MPTAmount::from_value(999), issue);
        let charged = offer_owner_gives(&principal, 1_001_000_000);
        assert_eq!(charged.mpt().value(), 1_000);
    }

    #[test]
    fn offer_authorization_propagates_issuer_trustline_and_mpt_read_failures() {
        let base = Arc::new(FaultingReadView {
            base: Ledger::from_ledger_seq_and_close_time(1, 1, false),
        });
        let view = ApplyViewImpl::new(base, ApplyFlags::NONE);
        let owner = AccountID::from_array([0x11; 20]);
        let issuer = AccountID::from_array([0x22; 20]);
        let iou = Asset::Issue(protocol::Issue::new(Currency::from([0x33; 20]), issuer));
        let mpt = Asset::MPTIssue(MPTIssue::new(Uint192::from_array([0x44; 24])));

        assert!(offer_owner_authorized(&view, &iou, &owner).is_err());
        assert!(offer_owner_authorized(&view, &mpt, &owner).is_err());
    }

    #[test]
    fn amm_target_threshold_applies_only_to_single_path_offer_crossing() {
        let input = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(2));
        let output = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(1));
        let tip = Quality::from_amounts(&Amounts::new(input.clone(), output.clone()));
        let limit = Quality::from_amounts(&Amounts::new(output, input));
        assert!(limit > tip);

        // BookOfferCrossingStep::qualityThreshold.
        assert_eq!(amm_target_quality(Some(tip), Some(limit), false, true), None);
        assert_eq!(amm_target_quality(Some(tip), Some(limit), true, true), Some(tip));
        // BookPaymentStep::qualityThreshold always returns the tip.
        assert_eq!(amm_target_quality(Some(tip), Some(limit), false, false), Some(tip));
        assert_eq!(amm_target_quality(None, Some(limit), false, true), None);
    }

    fn amm_entry_with_auction_slot(
        owner: AccountID,
        authorized: AccountID,
        expiration: u32,
    ) -> STLedgerEntry {
        let mut amm = STLedgerEntry::from_type_and_key(
            protocol::LedgerEntryType::AMM,
            Uint256::from_array([0xA1; 32]),
        );
        amm.set_field_u16(sf("sfTradingFee"), 500);
        let mut slot = STObject::make_inner_object(sf("sfAuctionSlot"));
        slot.set_account_id(sf("sfAccount"), owner);
        slot.set_field_u16(sf("sfDiscountedFee"), 25);
        slot.set_field_u32(sf("sfExpiration"), expiration);
        let mut auth = STArray::new(sf("sfAuthAccounts"));
        let mut auth_entry = STObject::make_inner_object(sf("sfAuthAccount"));
        auth_entry.set_account_id(sf("sfAccount"), authorized);
        auth.push_back(auth_entry);
        slot.set_field_array(sf("sfAuthAccounts"), auth);
        amm.set_field_object(sf("sfAuctionSlot"), slot);
        amm
    }

    fn canonical_20106714_amm_offer() -> (SyntheticAmmOffer, STAmount, STAmount) {
        let issuer = protocol::parse_base58_account_id("r4gZcWbPcG2M8zcHmXiMLBtHGu4ZpN9cLS")
            .expect("canonical UAH issuer");
        let account = protocol::parse_base58_account_id("rPB6rsP7SjpsbHV6hcEB9imSyr9GBXFerd")
            .expect("canonical AMM account");
        let uah = protocol::Issue::new(protocol::currency_from_string("UAH"), issuer);
        let pool_in = STAmount::from_iou_amount(
            sf("sfAmount"),
            protocol::IOUAmount::from_parts(1_888_427_639_376_993, -12)
                .expect("canonical UAH pool"),
            uah,
        );
        let pool_out = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(42_375_381));
        let amount_out = amm_max_output(&pool_out).expect("max AMM output");
        let amount_in =
            amm_swap_asset_out(&pool_in, &pool_out, &amount_out, 500, true).expect("max AMM input");
        let offer = SyntheticAmmOffer {
            account,
            quality: Quality::from_amounts(&Amounts::new(pool_in.clone(), pool_out.clone())),
            pool_in,
            pool_out,
            amount_in,
            amount_out,
            trading_fee: 500,
            amm_rounding_enabled: true,
            multi_path: false,
            fix_reduced_offers_v2: false,
        };

        let max_in = STAmount::from_iou_amount(
            sf("sfAmount"),
            protocol::IOUAmount::from_parts(4_999_970_751_325_331, -13)
                .expect("tick-rounded UAH limit"),
            uah,
        );
        let max_out = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(8_205_452));
        (offer, max_in, max_out)
    }

    #[test]
    fn max_offer_uses_bounded_output_unconditionally() {
        let (offer, _, _) = canonical_20106714_amm_offer();
        let max_offer = amm_max_offer_amounts(
            &offer.pool_in,
            &offer.pool_out,
            offer.trading_fee,
            offer.amm_rounding_enabled,
        )
        .expect("bounded max offer");
        assert_eq!(
            max_offer.1,
            amm_max_output(&offer.pool_out).expect("99% output")
        );
        assert_ne!(
            max_offer.0,
            protocol::to_max_amount::<STAmount>(offer.pool_in.asset())
        );
    }

    #[test]
    fn max_amm_offer_gates_with_pool_spot_quality_before_limits() {
        // AMMLiquidity::maxOffer carries Quality{balances}, not the effective
        // quality of buying 99% of the output pool. This distinction changes
        // the conclusion for Testnet ledger 20,106,714: the pool spot and the
        // requested slice both satisfy this OfferCreate boundary.
        let (offer, max_in, max_out) = canonical_20106714_amm_offer();
        let threshold = Quality::from_amounts(&Amounts::new(max_in.clone(), max_out.clone()));

        assert!(quality_satisfies_threshold(
            offer.quality(),
            Some(threshold)
        ));
        let max_amount_quality = Quality::from_amounts(&Amounts::new(
            offer.amount_in.clone(),
            offer.amount_out.clone(),
        ));
        assert!(!quality_satisfies_threshold(
            max_amount_quality,
            Some(threshold)
        ));

        let (limited_in, limited_out) = offer
            .limit(&max_in, &max_out)
            .expect("requested AMM slice is arithmetically available");
        let limited_quality =
            Quality::from_amounts(&Amounts::new(limited_in.clone(), limited_out.clone()));
        assert!(quality_satisfies_threshold(
            limited_quality,
            Some(threshold)
        ));
        assert_eq!(limited_out, max_out);
        assert!(limited_in < max_in);
    }

    #[test]
    fn qualifying_max_amm_offer_is_limited_only_after_quality_gate() {
        let (offer, max_in, max_out) = canonical_20106714_amm_offer();
        let permissive = offer.quality();

        assert!(quality_satisfies_threshold(
            offer.quality(),
            Some(permissive)
        ));
        let (limited_in, limited_out) = offer
            .limit(&max_in, &max_out)
            .expect("qualifying AMM offer should execute within request limits");
        assert_eq!(limited_out, max_out);
        assert!(limited_in > max_in.zeroed());
        assert!(limited_in < max_in);
    }

    #[test]
    fn amm_invariant_accepts_bounded_swap_and_rejects_overconsumption() {
        let (offer, max_in, max_out) = canonical_20106714_amm_offer();
        let (input, output) = offer.limit(&max_in, &max_out).expect("bounded swap");
        assert!(amm_offer_invariant_holds(&offer, &input, &output));
        assert!(!amm_offer_invariant_holds(
            &offer,
            &(offer.amount_in.clone() + max_in),
            &output,
        ));
    }

    #[test]
    fn multipath_amm_limit_preserves_generated_quality() {
        let (mut offer, max_in, max_out) = canonical_20106714_amm_offer();
        offer.multi_path = true;
        let original = Amounts::new(offer.amount_in.clone(), offer.amount_out.clone());
        let expected_out = offer.quality.ceil_out_strict(&original, &max_out, true);
        let after_out = offer
            .limit(&offer.amount_in, &max_out)
            .expect("limited offer");
        assert_eq!(after_out, (expected_out.r#in, expected_out.out));

        offer.fix_reduced_offers_v2 = true;
        let expected_in = offer.quality.ceil_in_strict(&original, &max_in, false);
        let after_in = offer
            .limit(&max_in, &offer.amount_out)
            .expect("limited offer");
        assert_eq!(after_in, (expected_in.r#in, expected_in.out));
    }

    #[test]
    fn legacy_multipath_amm_input_limit_uses_non_strict_ceil() {
        let (mut offer, max_in, _) = canonical_20106714_amm_offer();
        offer.multi_path = true;
        offer.fix_reduced_offers_v2 = false;
        let original = Amounts::new(offer.amount_in.clone(), offer.amount_out.clone());
        let expected = offer.quality.ceil_in(&original, &max_in);
        let limited = offer
            .limit(&max_in, &offer.amount_out)
            .expect("limited offer");
        assert_eq!(limited, (expected.r#in, expected.out));
    }

    #[test]
    fn book_step_offer_cap_matches_rippled() {
        assert_eq!(MAX_OFFERS_TO_CONSUME, 1000);
    }

    fn test_apply_view(features: &[Uint256]) -> ApplyViewImpl<Ledger> {
        let mut ledger = Ledger::from_ledger_seq_and_close_time(1, 1, false);
        ledger.set_rules(Rules::new(features.iter().copied()));
        ApplyViewImpl::new(Arc::new(ledger), ApplyFlags::NONE)
    }

    fn test_account(account: AccountID, flags: u32) -> STLedgerEntry {
        let mut root =
            STLedgerEntry::new(protocol::account_keylet(Uint160::from_void(account.data())));
        root.set_account_id(sf("sfAccount"), account);
        root.set_field_u32(sf("sfFlags"), flags);
        root.set_field_u32(sf("sfSequence"), 1);
        root.set_field_u32(sf("sfOwnerCount"), 0);
        root.set_field_amount(
            sf("sfBalance"),
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(100_000_000)),
        );
        root
    }

    fn test_iou_line(
        account: AccountID,
        issuer: AccountID,
        currency: Currency,
        flags: u32,
        balance: IOUAmount,
    ) -> STLedgerEntry {
        let mut line = STLedgerEntry::new(protocol::line(account, issuer, currency));
        line.set_field_u32(sf("sfFlags"), flags);
        line.set_field_amount(
            sf("sfLowLimit"),
            STAmount::from_iou_amount(
                sf("sfLowLimit"),
                IOUAmount::new(),
                Issue::new(currency, account.min(issuer)),
            ),
        );
        line.set_field_amount(
            sf("sfHighLimit"),
            STAmount::from_iou_amount(
                sf("sfHighLimit"),
                IOUAmount::new(),
                Issue::new(currency, account.max(issuer)),
            ),
        );
        line.set_field_amount(
            sf("sfBalance"),
            STAmount::from_iou_amount(
                sf("sfBalance"),
                balance,
                Issue::new(currency, protocol::no_account()),
            ),
        );
        line
    }

    #[test]
    fn book_offer_walk_follows_quality_root_index_next_pages() {
        let issuer = AccountID::from_array([0x61; 20]);
        let owner = AccountID::from_array([0x62; 20]);
        let usd = Issue::new(protocol::currency_from_string("USD"), issuer);
        let book = Book {
            r#in: Asset::Issue(protocol::xrp_issue()),
            out: Asset::Issue(usd),
            domain: None,
        };
        let proto_book = protocol::Book::new(book.r#in, book.out, None);
        let quality_root = protocol::quality_keylet(protocol::book_keylet(proto_book), 77);
        let offer_one_key = protocol::offer_keylet(Uint160::from_void(owner.data()), 1);
        let offer_two_key = protocol::offer_keylet(Uint160::from_void(owner.data()), 2);
        let mut root = STLedgerEntry::new(quality_root);
        root.set_field_v256(
            sf("sfIndexes"),
            protocol::STVector256::from_values(sf("sfIndexes"), vec![offer_one_key.key]),
        );
        root.set_field_u64(sf("sfIndexNext"), 9);
        root.set_field_u64(sf("sfIndexPrevious"), 9);
        let mut continuation = STLedgerEntry::new(protocol::page_keylet(quality_root, 9));
        continuation.set_field_v256(
            sf("sfIndexes"),
            protocol::STVector256::from_values(sf("sfIndexes"), vec![offer_two_key.key]),
        );
        continuation.set_field_u64(sf("sfIndexNext"), 0);
        continuation.set_field_u64(sf("sfIndexPrevious"), 0);
        let mut offer_one = STLedgerEntry::new(offer_one_key);
        offer_one.set_account_id(sf("sfAccount"), owner);
        offer_one.set_field_h256(sf("sfBookDirectory"), quality_root.key);
        let mut offer_two = STLedgerEntry::new(offer_two_key);
        offer_two.set_account_id(sf("sfAccount"), owner);
        offer_two.set_field_h256(sf("sfBookDirectory"), quality_root.key);

        let mut view = test_apply_view(&[]);
        for entry in [root, continuation, offer_one, offer_two] {
            view.insert(Arc::new(entry)).expect("insert book fixture");
        }
        let offers = get_book_offers(&mut view, &book, 2).expect("walk book");
        assert_eq!(
            offers
                .iter()
                .filter_map(|entry| match entry {
                    TraversedBookEntry::Offer(offer) => Some(*offer.sle.key()),
                    TraversedBookEntry::Missing { .. } => None,
                })
                .collect::<Vec<_>>(),
            vec![offer_one_key.key, offer_two_key.key]
        );
    }

    #[test]
    fn book_offer_cursor_reads_later_qualities_only_when_reached() {
        // rippled BookTip calls `succ` for the next quality only when the
        // stream steps past the current one. The previous eager walk read up
        // to 1000 offers across every quality on each BookStep call.
        let issuer = AccountID::from_array([0x71; 20]);
        let owner = AccountID::from_array([0x72; 20]);
        let usd = Issue::new(protocol::currency_from_string("USD"), issuer);
        let book = Book {
            r#in: Asset::Issue(protocol::xrp_issue()),
            out: Asset::Issue(usd),
            domain: None,
        };
        let proto_book = protocol::Book::new(book.r#in, book.out, None);
        let mut entries = Vec::new();
        let mut keys = Vec::new();
        for (seq, quality) in [(1u32, 70u64), (2, 80)] {
            let root_keylet = protocol::quality_keylet(protocol::book_keylet(proto_book), quality);
            let offer_key = protocol::offer_keylet(Uint160::from_void(owner.data()), seq);
            let mut root = STLedgerEntry::new(root_keylet);
            root.set_field_v256(
                sf("sfIndexes"),
                protocol::STVector256::from_values(sf("sfIndexes"), vec![offer_key.key]),
            );
            root.set_field_u64(sf("sfIndexNext"), 0);
            root.set_field_u64(sf("sfIndexPrevious"), 0);
            let mut offer = STLedgerEntry::new(offer_key);
            offer.set_account_id(sf("sfAccount"), owner);
            offer.set_field_h256(sf("sfBookDirectory"), root_keylet.key);
            entries.push(root);
            entries.push(offer);
            keys.push((root_keylet, offer_key.key));
        }
        let mut view = test_apply_view(&[]);
        for entry in entries {
            view.insert(Arc::new(entry)).expect("insert book fixture");
        }
        let key_of = |entry: Option<TraversedBookEntry>| match entry {
            Some(TraversedBookEntry::Offer(offer)) => Some(*offer.sle.key()),
            _ => None,
        };
        let mut cursor = BookOfferCursor::new(&book, MAX_OFFERS_TO_CONSUME);
        assert_eq!(key_of(cursor.next(&mut view).expect("first")), Some(keys[0].1));
        // The second quality was not read yet: erasing it now must be seen.
        let second_root = view.peek(keys[1].0).expect("peek").expect("root");
        view.erase(second_root).expect("erase second quality");
        assert_eq!(key_of(cursor.next(&mut view).expect("second")), None);

        // An untouched book still yields every offer in quality order.
        let offers = get_book_offers(&mut view, &book, MAX_OFFERS_TO_CONSUME).expect("walk");
        assert_eq!(offers.len(), 1);
    }

    #[test]
    fn dangling_book_index_is_erased_and_counted_without_deleting_directory() {
        let issuer = AccountID::from_array([0x65; 20]);
        let missing_owner = AccountID::from_array([0x66; 20]);
        let usd = Issue::new(protocol::currency_from_string("USD"), issuer);
        let book = Book {
            r#in: Asset::Issue(protocol::xrp_issue()),
            out: Asset::Issue(usd),
            domain: None,
        };
        let directory_quality = 0x5C04_1502_68D8_D000;
        let quality_root = protocol::quality_keylet(
            protocol::book_keylet(protocol::Book::new(book.r#in, book.out, None)),
            directory_quality,
        );
        let missing_offer = protocol::offer_keylet(Uint160::from_void(missing_owner.data()), 1).key;
        let mut root = STLedgerEntry::new(quality_root);
        root.set_field_v256(
            sf("sfIndexes"),
            protocol::STVector256::from_values(sf("sfIndexes"), vec![missing_offer]),
        );
        root.set_field_u64(sf("sfIndexNext"), 0);
        root.set_field_u64(sf("sfIndexPrevious"), 0);

        let mut view = test_apply_view(&[]);
        view.insert(Arc::new(test_account(issuer, 0)))
            .expect("insert issuer");
        view.insert(Arc::new(root)).expect("insert quality root");

        // BookTip::step exposes the directory quality before OfferStream sees
        // and removes the missing SLE. Both strand-estimation paths must do the
        // same or ordinary/passive OfferCreate can deactivate this strand.
        let expected_quality = Quality::from_value(directory_quality);
        let amm_context = crate::domain::flow_engine::AmmContext::new(missing_owner, false);
        assert_eq!(
            book_quality_upper_bound(
                &mut view,
                &book,
                None,
                &amm_context,
                false,
                false,
                &issuer,
                book.out,
            )
            .expect("estimate book upper bound"),
            Some(expected_quality)
        );
        let quality_function = book_quality_function(
            &mut view,
            &book,
            None,
            &amm_context,
            false,
            false,
            &issuer,
            book.out,
        )
        .expect("estimate book quality function")
        .expect("dangling directory remains estimable");
        assert_eq!(quality_function.quality(), Some(expected_quality));

        let result = execute_book_step(
            &mut view,
            &book,
            &STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(100)),
            &STAmount::from_iou_amount(
                sf("sfAmount"),
                IOUAmount::from_parts(100, 0).expect("valid IOU"),
                usd,
            ),
            false,
            None,
            None,
        );

        assert_eq!(result.ter, Ter::TES_SUCCESS);
        assert_eq!(result.offers_consumed, 1);
        let directory = view
            .peek(quality_root)
            .expect("read directory")
            .expect("historical erase keeps empty directory");
        assert!(directory.get_field_v256(sf("sfIndexes")).value().is_empty());
    }

    #[test]
    fn permissioned_offer_uses_traversed_domain_root_quality_before_cleanup_3_2() {
        let issuer = AccountID::from_array([0x63; 20]);
        let owner = AccountID::from_array([0x64; 20]);
        let domain = Uint256::from_u64(0xD0);
        let issue = Issue::new(protocol::currency_from_string("USD"), issuer);
        let book = Book {
            r#in: Asset::Issue(protocol::xrp_issue()),
            out: Asset::Issue(issue),
            domain: Some(domain),
        };
        let domain_base =
            protocol::book_keylet(protocol::Book::new(book.r#in, book.out, book.domain));
        let open_base = protocol::book_keylet(protocol::Book::new(book.r#in, book.out, None));
        let domain_root = protocol::quality_keylet(domain_base, 0x1122_3344_5566_7788);
        let stale_open_root = protocol::quality_keylet(open_base, 0x8877_6655_4433_2211);
        let offer_keylet = protocol::offer_keylet(Uint160::from_void(owner.data()), 3);

        let mut root = STLedgerEntry::new(domain_root);
        root.set_field_v256(
            sf("sfIndexes"),
            protocol::STVector256::from_values(sf("sfIndexes"), vec![offer_keylet.key]),
        );
        root.set_field_u64(sf("sfIndexNext"), 0);
        root.set_field_u64(sf("sfIndexPrevious"), 0);
        let mut offer = STLedgerEntry::new(offer_keylet);
        offer.set_account_id(sf("sfAccount"), owner);
        offer.set_field_h256(sf("sfDomainID"), domain);
        offer.set_field_h256(sf("sfBookDirectory"), stale_open_root.key);

        // No fixCleanup3_2_0: this is the historical hybrid shape described by
        // BookTip, where the stored pointer and traversed root can disagree.
        let mut view = test_apply_view(&[]);
        view.insert(Arc::new(root)).expect("insert domain root");
        view.insert(Arc::new(offer)).expect("insert hybrid offer");
        let offers = get_book_offers(&mut view, &book, 1).expect("walk domain book");

        assert_eq!(offers.len(), 1);
        let offer = match &offers[0] {
            TraversedBookEntry::Offer(offer) => offer,
            TraversedBookEntry::Missing { .. } => panic!("fixture offer must exist"),
        };
        assert_eq!(offer.quality, Quality::from_value(0x1122_3344_5566_7788));
        assert_ne!(
            offer.quality,
            Quality::from_value(protocol::quality_from_key(
                offer.sle.get_field_h256(sf("sfBookDirectory"))
            ))
        );
    }

    #[test]
    fn book_local_sorted_multiset_accumulation_preserves_iou_ordering() {
        let issue = Issue::new(
            protocol::currency_from_string("USD"),
            AccountID::from_array([0x64; 20]),
        );
        let amount = |mantissa, exponent| {
            STAmount::from_iou_amount(
                sf("sfAmount"),
                IOUAmount::from_parts(mantissa, exponent).expect("canonical IOU"),
                issue,
            )
        };
        let large = amount(1_000_000_000_000_000, -15);
        let dust = amount(6_000_000_000_000_000, -31);
        let processing_order = large.clone() + dust.clone() + dust.clone();
        let mut saved = Vec::new();
        insert_sorted_amount(&mut saved, large.clone());
        insert_sorted_amount(&mut saved, dust.clone());
        insert_sorted_amount(&mut saved, dust);

        assert_ne!(
            sum_sorted_amounts(&saved, &large.zeroed(), true).expect("no overflow"),
            processing_order
        );
        assert_eq!(
            sum_sorted_amounts(&saved, &large.zeroed(), true).expect("no overflow"),
            amount(1_000_000_000_000_001, -15)
        );
    }

    #[test]
    fn offer_consideration_rejects_input_deep_freeze_and_output_lp_unspendability() {
        let owner = AccountID::from_array([0x10; 20]);
        let issuer = AccountID::from_array([0x20; 20]);
        let currency = protocol::currency_from_string("USD");
        let issue = Issue::new(currency, issuer);
        let mut view = test_apply_view(&[protocol::feature_id("MPTokensV2")]);
        view.insert(Arc::new(test_account(owner, 0))).unwrap();
        view.insert(Arc::new(test_account(issuer, 0))).unwrap();
        view.insert(Arc::new(test_iou_line(
            owner,
            issuer,
            currency,
            protocol::lsfLowDeepFreeze,
            IOUAmount::from_parts(10, 0).expect("balance"),
        )))
        .unwrap();
        assert!(offer_owner_deep_frozen(&view, Asset::Issue(issue), &owner).unwrap());
        let default = STAmount::from_iou_amount(
            sf("sfAmount"),
            IOUAmount::from_parts(10, 0).expect("default"),
            issue,
        );
        assert_eq!(
            get_owner_funds(&mut view, &owner, &default)
                .unwrap()
                .signum(),
            0
        );

        let amm = AccountID::from_array([0x30; 20]);
        let mpt_issuer = AccountID::from_array([0x40; 20]);
        let amm_id = Uint256::from_u64(0xA64);
        let mpt = protocol::MPTIssue::new(protocol::make_mpt_id(1, mpt_issuer));
        let lp_currency = protocol::currency_from_string("LPT");
        let lp_issue = Issue::new(lp_currency, amm);
        let mut amm_root = test_account(amm, 0);
        amm_root.set_field_h256(sf("sfAMMID"), amm_id);
        view.insert(Arc::new(amm_root)).unwrap();
        view.insert(Arc::new(test_account(mpt_issuer, 0))).unwrap();
        let mut issuance =
            STLedgerEntry::new(protocol::mpt_issuance_keylet_from_mptid(mpt.mpt_id()));
        issuance.set_account_id(sf("sfIssuer"), mpt_issuer);
        issuance.set_field_u32(sf("sfSequence"), 1);
        issuance.set_field_u32(sf("sfFlags"), protocol::lsfMPTCanTrade);
        issuance.set_field_u64(sf("sfOutstandingAmount"), 0);
        view.insert(Arc::new(issuance)).unwrap();
        let mut amm_sle = STLedgerEntry::new(protocol::amm_keylet(amm_id));
        amm_sle.set_account_id(sf("sfAccount"), amm);
        amm_sle.set_field_issue(
            sf("sfAsset"),
            protocol::STIssue::new_with_asset(sf("sfAsset"), Asset::MPTIssue(mpt)),
        );
        amm_sle.set_field_issue(
            sf("sfAsset2"),
            protocol::STIssue::new_with_asset(sf("sfAsset2"), Asset::Issue(protocol::xrp_issue())),
        );
        view.insert(Arc::new(amm_sle)).unwrap();
        view.insert(Arc::new(test_iou_line(
            owner,
            amm,
            lp_currency,
            0,
            IOUAmount::from_parts(10, 0).expect("LP balance"),
        )))
        .unwrap();
        let lp = STAmount::from_iou_amount(
            sf("sfAmount"),
            IOUAmount::from_parts(10, 0).expect("LP default"),
            lp_issue,
        );
        assert_eq!(get_owner_funds(&mut view, &owner, &lp).unwrap().signum(), 0);
    }

    #[test]
    fn cleanup_3_4_authorizes_iou_pseudo_offer_owner() {
        let issuer = AccountID::from_array([0x65; 20]);
        let pseudo = AccountID::from_array([0x66; 20]);
        let currency = protocol::currency_from_string("USD");
        let asset = Asset::Issue(Issue::new(currency, issuer));
        let build = |fixed: bool| {
            let features = fixed
                .then_some(protocol::fix_cleanup_3_4_0())
                .into_iter()
                .collect::<Vec<_>>();
            let mut view = test_apply_view(&features);
            view.insert(Arc::new(test_account(issuer, protocol::lsfRequireAuth)))
                .unwrap();
            let mut pseudo_root = test_account(pseudo, 0);
            pseudo_root.set_field_h256(sf("sfAMMID"), Uint256::from_u64(0xB65));
            view.insert(Arc::new(pseudo_root)).unwrap();
            view.insert(Arc::new(test_iou_line(
                pseudo,
                issuer,
                currency,
                0,
                IOUAmount::new(),
            )))
            .unwrap();
            view
        };

        assert!(!offer_owner_authorized(&build(false), &asset, &pseudo).unwrap());
        assert!(offer_owner_authorized(&build(true), &asset, &pseudo).unwrap());
    }

    #[test]
    fn domain_corruption_gate_is_cleanup_3_4_and_returns_tec_internal() {
        let domain = Uint256::from_u64(1);
        let mismatch = Uint256::from_u64(2);
        assert_eq!(domain_offer_error(false, Some(domain), None), None);
        assert_eq!(
            domain_offer_error(false, Some(domain), Some(mismatch)),
            None
        );
        assert_eq!(
            domain_offer_error(true, Some(domain), None),
            Some(Ter::TEC_INTERNAL)
        );
        assert_eq!(
            domain_offer_error(true, Some(domain), Some(mismatch)),
            Some(Ter::TEC_INTERNAL)
        );
        assert_eq!(domain_offer_error(true, Some(domain), Some(domain)), None);
    }

    #[test]
    fn domain_amm_estimation_preserves_pre_cleanup_3_3_history() {
        let domain = Some(Uint256::from_u64(3));
        assert!(amm_quality_estimation_allowed(domain, false));
        assert!(!amm_quality_estimation_allowed(domain, true));
        assert!(amm_quality_estimation_allowed(None, true));
    }

    #[test]
    fn payment_consumes_taker_owned_offer_but_default_offer_create_cancels_it() {
        let taker = AccountID::from_array([0x44; 20]);
        let destination = AccountID::from_array([0x55; 20]);
        let limit = Some(Quality::from_amounts(&Amounts::new(
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(100)),
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(100)),
        )));
        let good = Quality::from_amounts(&Amounts::new(
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(100)),
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(200)),
        ));
        let worse = Quality::from_amounts(&Amounts::new(
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(100)),
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(50)),
        ));
        assert!(!is_self_crossing_offer(
            true,
            Some(&taker),
            Some(&destination),
            &taker,
            good,
            limit
        ));
        assert!(!is_self_crossing_offer(
            false,
            Some(&taker),
            Some(&taker),
            &taker,
            good,
            limit
        ));
        assert!(is_self_crossing_offer(
            true,
            Some(&taker),
            Some(&taker),
            &taker,
            good,
            limit
        ));
        assert!(!is_self_crossing_offer(
            true,
            Some(&taker),
            Some(&taker),
            &taker,
            worse,
            limit
        ));
        assert!(!is_self_crossing_offer(
            true,
            Some(&taker),
            Some(&taker),
            &taker,
            good,
            None
        ));
    }

    #[test]
    fn mpt_dex_owner_policy_matches_pinned_previous_step_exceptions() {
        assert_eq!(
            mpt_input_owner_policy(false, false, false),
            MptInputOwnerPolicy::Allow,
            "an issuer-starting strand has no preceding step"
        );
        assert_eq!(
            mpt_input_owner_policy(true, false, true),
            MptInputOwnerPolicy::Allow,
            "an issuer-owned offer bypasses holder checks"
        );
        assert_eq!(
            mpt_input_owner_policy(true, true, false),
            MptInputOwnerPolicy::FreezeOnly,
            "a preceding BookStep checks the owner lock but not canTransfer"
        );
        assert_eq!(
            mpt_input_owner_policy(true, false, false),
            MptInputOwnerPolicy::FreezeAndTransfer,
            "a preceding endpoint/direct step checks both lock and canTransfer"
        );
        assert!(!mpt_output_requires_transfer(true, false));
        assert!(!mpt_output_requires_transfer(false, true));
        assert!(mpt_output_requires_transfer(false, false));
    }

    #[test]
    fn small_offer_policy_preserves_integral_output_exception() {
        let issuer = AccountID::from_array([0x81; 20]);
        let owner = AccountID::from_array([0x82; 20]);
        let pays = STAmount::from_iou_amount(
            sf("sfAmount"),
            IOUAmount::from_parts(1_000_000_000_000_000, 0).expect("canonical IOU"),
            protocol::Issue::new(Currency::from([0x83; 20]), issuer),
        );
        let gets = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(10));
        assert_eq!(
            small_increased_quality_offer_disposition(&pays, &gets, Quality::from_amounts(&Amounts::new(pays.clone(), gets.clone())), &gets, &owner, true),
            SmallOfferDisposition::Keep
        );
    }

    #[test]
    fn small_offer_removal_compares_against_directory_quality_mainnet_107827095() {
        // Mainnet 107827095, offer DDFA5687...: a partially filled offer left
        // with TakerPays 1 drop / TakerGets 0.01501501526 FUZZY in book
        // directory ...5617A93C0E013416. The remaining amounts imply a worse
        // quality than the directory, so rippled removes it untouched (and
        // OfferCreate D2C015E6 crossed the next offer instead).
        let issuer = AccountID::from_array([0x91; 20]);
        let owner = AccountID::from_array([0x92; 20]);
        let issue = protocol::Issue::new(Currency::from([0x93; 20]), issuer);
        let pays = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(1));
        let gets = STAmount::from_iou_amount(
            sf("sfAmount"),
            IOUAmount::from_parts(1_501_501_526_000_000, -17).expect("0.01501501526"),
            issue,
        );
        let owner_funds = STAmount::from_iou_amount(
            sf("sfAmount"),
            IOUAmount::from_parts(5_473_088_260_017_802, -11).expect("54730.88"),
            issue,
        );
        let directory_quality = Quality::from_value(0x5617_A93C_0E01_3416);
        assert!(Quality::from_amounts(&Amounts::new(pays.clone(), gets.clone())) < directory_quality);
        assert_eq!(
            small_increased_quality_offer_disposition(
                &pays,
                &gets,
                directory_quality,
                &owner_funds,
                &owner,
                true,
            ),
            SmallOfferDisposition::RemoveIfFundingUnchanged
        );
    }

    #[test]
    fn small_increased_quality_offer_is_funding_sensitive() {
        let issuer = AccountID::from_array([0x84; 20]);
        let owner = AccountID::from_array([0x85; 20]);
        let issue = protocol::Issue::new(Currency::from([0x86; 20]), issuer);
        let pays = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(1));
        let gets = STAmount::from_iou_amount(
            sf("sfAmount"),
            IOUAmount::from_parts(1_000_000_000_000_000, -15).expect("one IOU"),
            issue,
        );
        let owner_funds = STAmount::from_iou_amount(
            sf("sfAmount"),
            IOUAmount::from_parts(4_990_000_000_000_000, -16).expect("0.499 IOU"),
            issue,
        );

        assert_eq!(
            small_increased_quality_offer_disposition(&pays, &gets, Quality::from_amounts(&Amounts::new(pays.clone(), gets.clone())), &owner_funds, &owner, true,),
            SmallOfferDisposition::RemoveIfFundingUnchanged,
            "pinned OfferStream removes the underfunded one-drop offer only when parent funding is unchanged"
        );
    }

    #[test]
    fn small_offer_catch_matches_offer_stream_exception_types() {
        let overflow = || basics::contract::try_catch(|| basics::contract::throw_overflow("o"))
            .unwrap_err();
        let runtime = || basics::contract::try_catch(|| panic!("Native currency amount out of range"))
            .unwrap_err();

        // catch (std::overflow_error&) under MPTokensV2: remove the offer.
        assert_eq!(
            small_offer_exception_disposition(overflow(), true),
            SmallOfferDisposition::RemovePermanently
        );
        // Pre-MPTokensV2 overflow: rethrown.
        let rethrown = basics::contract::try_catch(|| small_offer_exception_disposition(overflow(), false))
            .unwrap_err();
        assert!(basics::contract::exception_kind(rethrown.as_ref()).is_overflow());
        // runtime_error is not caught by OfferStream at all, amendment or not.
        for mptokens_v2 in [true, false] {
            let rethrown = basics::contract::try_catch(|| small_offer_exception_disposition(runtime(), mptokens_v2))
                .unwrap_err();
            assert_eq!(
                basics::contract::exception_message(rethrown.as_ref()),
                "Native currency amount out of range"
            );
        }
    }

    #[test]
    fn oversized_mpt_dust_reduction_removes_the_poison_offer() {
        let issuer = AccountID::from_array([0x87; 20]);
        let owner = AccountID::from_array([0x88; 20]);
        let mpt_issue = protocol::MPTIssue::new(protocol::make_mpt_id(1, issuer));
        // Pinned OfferMPT_test::testOverflowOffers: reducing this one-unit
        // underfunded MPT offer used to overflow ceilOutStrict.
        let funded = 1_844_674_407_370_955_162_i64;
        let pays = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(1));
        let gets =
            STAmount::from_mpt_amount(sf("sfAmount"), MPTAmount::from_value(funded + 1), mpt_issue);
        let owner_funds =
            STAmount::from_mpt_amount(sf("sfAmount"), MPTAmount::from_value(funded), mpt_issue);

        assert_eq!(
            small_increased_quality_offer_disposition(&pays, &gets, Quality::from_amounts(&Amounts::new(pays.clone(), gets.clone())), &owner_funds, &owner, true,),
            SmallOfferDisposition::RemovePermanently
        );
    }

    #[test]
    fn fee_adjusted_theoretical_quality_can_reorder_multistrand_books() {
        let raw_better = Quality::from_amounts(&Amounts::new(
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(1)),
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(2)),
        ));
        let raw_worse = Quality::from_amounts(&Amounts::new(
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(2)),
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(3)),
        ));
        assert!(raw_better > raw_worse);

        // A 50% input transfer rate applies when the preceding DirectStep is
        // redeeming. The raw 2.0 book therefore falls below the fee-free 1.5
        // book and ActiveStrands must reverse their raw-quality order.
        let adjusted = compose_transfer_quality(raw_better, 1_500_000_000, QUALITY_ONE);
        assert!(adjusted < raw_worse);
    }

    #[test]
    fn amm_auction_slot_discount_uses_bookstep_taker_context() {
        let owner = AccountID::from_array([0x11; 20]);
        let authorized = AccountID::from_array([0x22; 20]);
        let stranger = AccountID::from_array([0x33; 20]);
        let amm = amm_entry_with_auction_slot(owner, authorized, 1_000);

        assert_eq!(amm_trading_fee(999, &amm, Some(&owner)), 25);
        assert_eq!(amm_trading_fee(999, &amm, Some(&authorized)), 25);
        assert_eq!(amm_trading_fee(999, &amm, Some(&stranger)), 500);
        assert_eq!(amm_trading_fee(999, &amm, None), 500);
        assert_eq!(amm_trading_fee(1_000, &amm, Some(&owner)), 500);
    }

    #[test]
    fn clob_tip_generates_quality_bounded_amm_offer_before_execution_limits() {
        let (max_offer, requested_in, requested_out) = canonical_20106714_amm_offer();
        let clob_tip = Quality::from_amounts(&Amounts::new(requested_in, requested_out));
        let (amount_in, amount_out) = amm_offer_for_clob_quality(
            &max_offer.pool_in,
            &max_offer.pool_out,
            clob_tip,
            max_offer.trading_fee,
            max_offer.amm_rounding_enabled,
        )
        .expect("favorable AMM spot should produce a CLOB-tip-bounded offer");
        let generated = Quality::from_amounts(&Amounts::new(amount_in, amount_out.clone()));

        assert!(generated >= clob_tip);
        assert!(amount_out < max_offer.amount_out);
    }

    #[test]
    fn amm_offer_establishes_quality_directory_before_clob_tip() {
        let (max_offer, requested_in, requested_out) = canonical_20106714_amm_offer();
        let clob_tip = Quality::from_amounts(&Amounts::new(requested_in, requested_out));
        let (amount_in, amount_out) = amm_offer_for_clob_quality(
            &max_offer.pool_in,
            &max_offer.pool_out,
            clob_tip,
            max_offer.trading_fee,
            max_offer.amm_rounding_enabled,
        )
        .expect("AMM should compete with the CLOB tip");
        let amm_quality = Quality::from_amounts(&Amounts::new(amount_in, amount_out));
        let mut step_quality = None;

        assert!(accepts_step_quality(&mut step_quality, amm_quality));
        assert_eq!(step_quality, Some(amm_quality));
        assert_eq!(
            accepts_step_quality(&mut step_quality, clob_tip),
            amm_quality == clob_tip
        );
    }

    #[test]
    fn multipath_fibonacci_offer_uses_initial_pool_and_shared_iteration() {
        let (pool, _, _) = canonical_20106714_amm_offer();
        let first = generate_fibonacci_amm_offer(
            &pool.pool_in,
            &pool.pool_out,
            &pool.pool_in,
            &pool.pool_out,
            pool.trading_fee,
            true,
            0,
        )
        .expect("initial Fibonacci AMM offer");
        let third = generate_fibonacci_amm_offer(
            &pool.pool_in,
            &pool.pool_out,
            &pool.pool_in,
            &pool.pool_out,
            pool.trading_fee,
            true,
            2,
        )
        .expect("third Fibonacci AMM offer");

        assert!(first.0.signum() > 0 && first.1.signum() > 0);
        assert!(third.0 > first.0);
        assert!(third.1 > first.1);
        assert_eq!(
            crate::domain::amm_helpers::stamount_as_number(&third.1),
            crate::domain::amm_helpers::stamount_as_number(&first.1)
                * RuntimeNumber::from_i64_and_exponent(2, 0)
        );
    }

    /// rippled 3.4 oracle trace for mainnet 107805957 (AMMLiquidity::getOffer):
    /// pool 39575491.69118815 Xmen / 79918630.99338506 FUZZY, fee 1000, gives
    /// the initial Fibonacci offer 9893.872922797038 / 19774.96686652.
    /// `kInitialFibSeqPct * balance` is ONE multiplication by 25e-5; quaxar's
    /// multiply-by-5-then-divide rounded twice and produced ...040.
    #[test]
    fn initial_fibonacci_offer_matches_rippled_single_multiply() {
        // Mainnet at 107805957: no SingleAssetVault/LendingProtocol/MPTokensV2,
        // so rippled's createGuards selects the Small mantissa scale.
        let _scale = basics::number::NumberMantissaScaleGuard::new(basics::number::MantissaScale::Small);
        let issuer = AccountID::from_array([0x31; 20]);
        let xmen = Asset::Issue(protocol::Issue::new(protocol::currency_from_string("XMN"), issuer));
        let fuzzy = Asset::Issue(protocol::Issue::new(protocol::currency_from_string("FZY"), issuer));
        let amount = |asset, mantissa, exponent| {
            STAmount::new_with_asset(sf("sfAmount"), asset, mantissa, exponent, false)
        };
        let pool_in = amount(xmen, 3_957_549_169_118_815, -8);
        let pool_out = amount(fuzzy, 7_991_863_099_338_506, -8);
        let (offer_in, offer_out) =
            generate_fibonacci_amm_offer(&pool_in, &pool_out, &pool_in, &pool_out, 1000, true, 0)
                .expect("initial Fibonacci AMM offer");
        assert_eq!(offer_in, amount(xmen, 9_893_872_922_797_038, -12));
        assert_eq!(offer_out, amount(fuzzy, 1_977_496_686_652_000, -11));
    }

    #[test]
    fn shared_amm_context_counts_only_selected_used_iterations() {
        let account = AccountID::from_array([0x44; 20]);
        let context = crate::domain::flow_engine::AmmContext::new(account, true);
        assert!(context.multi_path());
        assert_eq!(context.iterations(), 0);

        context.set_amm_used();
        context.clear();
        context.update();
        assert_eq!(
            context.iterations(),
            0,
            "discarded candidate must not count"
        );

        context.set_amm_used();
        context.update();
        assert_eq!(context.iterations(), 1);
        assert_eq!(context.account(), account);
    }

    #[test]
    fn amm_max_output_multiplies_under_the_current_rounding_mode() {
        // Mainnet runs under the Small mantissa scale (SingleAssetVault,
        // LendingProtocol and MPTokensV2 are not enabled).
        let _scale =
            basics::number::NumberMantissaScaleGuard::new(basics::number::MantissaScale::Small);
        // Mainnet 107966155 (Payment 3FADB4E3...): the GLDX pool held
        // 1.772719852108420e-4. rippled's maxOut computes `out * 0.99` under
        // the caller's ToNearest mode (1.75499265358733580e-4 -> ...336e-4)
        // and only the toAmount conversion rounds down. Rounding the product
        // Downward yields ...335e-4, one unit short.
        let gldx = protocol::Issue::new(
            protocol::currency_from_string("GLD"),
            AccountID::from_array([0xA6; 20]),
        );
        let pool_out = STAmount::from_iou_amount(
            sf("sfAmount"),
            protocol::IOUAmount::from_parts(1_772_719_852_108_420, -19).expect("pool amount"),
            gldx,
        );
        let max_out = amm_max_output(&pool_out).expect("non-empty pool has a max offer");
        assert_eq!(
            max_out.iou(),
            protocol::IOUAmount::from_parts(1_754_992_653_587_336, -19).expect("canonical maxOut")
        );
    }

    #[test]
    fn amm_swap_asset_out_par_xrp_regression_uses_typed_rounding() {
        // This concrete pool has a 0.22% trading fee and is deliberately
        // output-limited at 980 XRP. `swapAssetOut` must derive the input
        // from the requested output, not from a float forward estimate.
        let par = protocol::Issue::new(
            protocol::currency_from_string("PAR"),
            AccountID::from_array([0xA5; 20]),
        );
        let pool_par = STAmount::from_iou_amount(
            sf("sfAmount"),
            protocol::IOUAmount::from_parts(4_752_046_925_146_200, -11).expect("PAR pool amount"),
            par,
        );
        let pool_xrp = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(49_980_000_000));
        let requested_xrp = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(980_000_000));

        let required_par = amm_swap_asset_out(&pool_par, &pool_xrp, &requested_xrp, 220, true)
            .expect("output below pool balance must be swappable");

        assert_eq!(
            required_par.iou(),
            protocol::IOUAmount::from_parts(9_525_048_958_000_000, -13)
                .expect("canonical required PAR")
        );
        assert_eq!(required_par.text(), "952.5048958");
    }

    #[test]
    fn malformed_xah_to_xrp_book_is_identified_without_lookup_normalization() {
        let issuer = protocol::parse_base58_account_id("rswh1fvyLqHizBS2awu1vs6QcmwTBd9qiv")
            .expect("canonical XAH issuer must parse");
        let xah = protocol::currency_from_string("XAH");
        let raw = Book {
            r#in: Asset::Issue(protocol::Issue::new(xah, issuer)),
            // A nonzero issuer on XRP violates the keylet contract. The
            // lookup boundary must diagnose it, not silently select a
            // different canonical book.
            out: Asset::Issue(protocol::Issue::new(protocol::xrp_currency(), issuer)),
            domain: None,
        };

        let raw_protocol = protocol::Book::new(raw.r#in, raw.out, raw.domain);
        assert!(!protocol::is_consistent_book(raw_protocol));

        let (input_currency, input_issuer) = book_asset_identity(raw.r#in);
        let (output_currency, output_issuer) = book_asset_identity(raw.out);
        assert_eq!(input_currency, "XAH");
        assert_eq!(input_issuer, protocol::to_base58(issuer));
        assert_eq!(output_currency, "XRP");
        assert_eq!(output_issuer, protocol::to_base58(issuer));
    }

    #[test]
    fn quality_threshold_rejects_worse_crossing() {
        let threshold = Quality::from_amounts(&Amounts::new(
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(100)),
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(100)),
        ));
        let better = Quality::from_amounts(&Amounts::new(
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(100)),
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(200)),
        ));
        let worse = Quality::from_amounts(&Amounts::new(
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(100)),
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(50)),
        ));

        assert!(quality_satisfies_threshold(better, Some(threshold)));
        assert!(!quality_satisfies_threshold(worse, Some(threshold)));
    }

    #[test]
    fn explicit_offer_crossing_does_not_enforce_component_quality() {
        let threshold = Quality::from_amounts(&Amounts::new(
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(1)),
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(2)),
        ));
        let worse = Quality::from_amounts(&Amounts::new(
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(1)),
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(1)),
        ));
        assert!(rejects_step_quality(true, worse, Some(threshold)));
        assert!(!rejects_step_quality(false, worse, Some(threshold)));
    }

    #[test]
    fn transfer_rate_endpoint_prefers_strand_destination_over_taker() {
        let source = AccountID::from_array([0x11; 20]);
        let destination = AccountID::from_array([0x22; 20]);
        assert_eq!(
            effective_strand_dst(Some(&destination), Some(&source)),
            Some(&destination)
        );
    }

    #[test]
    fn single_path_amm_fee_function_is_unconditional_for_offer_crossing() {
        // Testnet fork 21588856: an offer crossing redeeming a fee-charging
        // IOU into a single-path AMM must include the transfer rate.
        assert!(should_compose_single_path_input_rate(true, false));
        assert!(should_compose_single_path_input_rate(true, true));
        assert!(!should_compose_single_path_input_rate(false, false));
        assert!(!should_compose_single_path_input_rate(false, true));
    }
    #[test]
    fn reverse_xrp_to_iou_output_cap_derives_only_required_3300_xrp_sendmax() {
        // Regression for an XRP→IOU self-payment shape with a 3,300 XRP
        // SendMax. The reverse probe is input-unbounded, but a 1-IOU request
        // must consume only 3.3 XRP from a 3,300-XRP-for-1,000-IOU offer.
        // rippled BookStep.cpp applies this through limitStepOut before
        // deriving stpAmt.in in revImp.
        let issuer = AccountID::from_array([0x33; 20]);
        let issue = protocol::Issue::new(protocol::currency_from_string("USD"), issuer);
        let offer_quality = Quality::from_amounts(&Amounts::new(
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(3_300_000_000)),
            STAmount::from_iou_amount(
                sf("sfAmount"),
                protocol::IOUAmount::from_parts(1_000, 0).expect("canonical offer output"),
                issue,
            ),
        ));
        let consumption = compute_offer_consumption(
            BookStepPass::Reverse,
            &STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(3_300_000_000)),
            &STAmount::from_iou_amount(
                sf("sfAmount"),
                protocol::IOUAmount::from_parts(1, 0).expect("canonical one IOU"),
                issue,
            ),
            &STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(3_300_000_000)),
            &STAmount::from_iou_amount(
                sf("sfAmount"),
                protocol::IOUAmount::from_parts(1_000, 0).expect("canonical offer output"),
                issue,
            ),
            &STAmount::from_iou_amount(
                sf("sfAmount"),
                protocol::IOUAmount::from_parts(1_000, 0).expect("funded offer output"),
                issue,
            ), false,
            offer_quality,
            QUALITY_ONE,
            QUALITY_ONE,
            true,
        );

        assert_eq!(consumption.step_in.xrp().drops(), 3_300_000);
        assert_eq!(consumption.step_out.iou().to_string(), "1");
        assert_eq!(consumption.offer_in.xrp().drops(), 3_300_000);
        assert_eq!(consumption.offer_out.iou().to_string(), "1");
    }

    #[test]
    fn strict_input_limit_matches_fractional_iou_offer_rounding() {
        // Canonical Testnet ledger 20,283,299. With fixReducedOffersV2,
        // TOffer::limitIn uses ceilInStrict(..., roundUp=false). Consuming
        // 25 XRP from this 50-XRP offer delivers 49.74999999999999 IOU and
        // leaves 49.75000000000002, not the arithmetically tempting 49.75.
        let issuer = AccountID::from_array([0x33; 20]);
        let issue = protocol::Issue::new(protocol::currency_from_string("USD"), issuer);
        let taker_gets = STAmount::from_iou_amount(
            sf("sfAmount"),
            protocol::IOUAmount::from_parts(9_950_000_000_000_001, -14)
                .expect("99.50000000000001 IOU"),
            issue,
        );
        let offer_quality = Quality::from_amounts(&Amounts::new(
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(50_000_000)),
            taker_gets.clone(),
        ));
        let consumption = compute_offer_consumption(
            BookStepPass::Forward,
            &STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(25_000_000)),
            &taker_gets,
            &STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(50_000_000)),
            &taker_gets,
            &taker_gets, false,
            offer_quality,
            QUALITY_ONE,
            QUALITY_ONE,
            true,
        );

        assert_eq!(consumption.offer_in.xrp().drops(), 25_000_000);
        assert_eq!(consumption.offer_out.iou().to_string(), "49.74999999999999");
        assert_eq!(
            (taker_gets - consumption.offer_out).iou().to_string(),
            "49.75000000000002"
        );
    }

    #[test]
    fn stored_book_quality_matches_testnet_20660471_partial_offer_limit() {
        // The offer had already been partially consumed, so its current amount
        // ratio encoded 11,489,999.99999987. It remained in the immutable
        // 0x5C04150268D8D000 quality directory (exactly 11,490,000), which
        // rippled's TOffer uses for strict limiting.
        let issuer = AccountID::from_array([0x33; 20]);
        let issue = protocol::Issue::new(protocol::currency_from_string("TST"), issuer);
        let taker_pays =
            STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(11_489_962_342_055_813));
        let taker_gets = STAmount::from_iou_amount(
            sf("sfAmount"),
            protocol::IOUAmount::from_parts(9_999_967_225_462_095, -7)
                .expect("999996722.5462095 TST"),
            issue,
        );
        let stored_quality = Quality::from_value(0x5C04_1502_68D8_D000);
        let recomputed_quality =
            Quality::from_amounts(&Amounts::new(taker_pays.clone(), taker_gets.clone()));
        assert_ne!(stored_quality, recomputed_quality);
        assert_eq!(stored_quality.rate().text(), "11490000");
        assert_eq!(recomputed_quality.rate().text(), "11489999.99999987");

        let consumption = compute_offer_consumption(
            BookStepPass::Forward,
            &STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(600_000)),
            &taker_gets,
            &taker_pays,
            &taker_gets,
            &taker_gets, false,
            stored_quality,
            QUALITY_ONE,
            QUALITY_ONE,
            true,
        );

        assert_eq!(consumption.offer_in.xrp().drops(), 600_000);
        assert_eq!(
            consumption.offer_out.iou().to_string(),
            "0.05221932114882506"
        );
    }

    #[test]
    fn test_mul_ratio_amount_xrp_round_up() {
        // 100 drops * 1002000000 / 1000000000 = 100.2 → rounds UP to 101
        let amount = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(100));
        let result = mul_ratio_amount(&amount, 1_002_000_000, 1_000_000_000, true);
        // (100 * 1002000000 + 999999999) / 1000000000 = (100200000000 + 999999999) / 1000000000
        // = 101199999999 / 1000000000 = 101
        assert_eq!(result.xrp().drops(), 101);
    }

    #[test]
    fn test_mul_ratio_amount_xrp_round_down() {
        // 100 drops * 1002000000 / 1000000000 = 100.2 → rounds DOWN to 100
        let amount = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(100));
        let result = mul_ratio_amount(&amount, 1_002_000_000, 1_000_000_000, false);
        // (100 * 1002000000) / 1000000000 = 100200000000 / 1000000000 = 100
        assert_eq!(result.xrp().drops(), 100);
    }

    #[test]
    fn test_mul_ratio_amount_identity() {
        // When numerator == denominator, return unchanged
        let amount = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(12345));
        let result = mul_ratio_amount(&amount, 1_000_000_000, 1_000_000_000, true);
        assert_eq!(result.xrp().drops(), 12345);
    }

    #[test]
    fn test_mul_ratio_amount_xrp_large() {
        // Large amount: 1 billion drops * 1.002 rate
        let amount = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(1_000_000_000));
        let result_up = mul_ratio_amount(&amount, 1_002_000_000, 1_000_000_000, true);
        let result_down = mul_ratio_amount(&amount, 1_002_000_000, 1_000_000_000, false);
        // 1000000000 * 1002000000 / 1000000000 = 1002000000 (exact, no rounding needed)
        assert_eq!(result_up.xrp().drops(), 1_002_000_000);
        assert_eq!(result_down.xrp().drops(), 1_002_000_000);
    }

    // Regression for the 2026-10-01 mainnet ledger-hash divergence: a
    // self-directed tfPartialPayment swapping USDC->XRP delivered partial XRP
    // through the XRP/USDC AMM on mainnet (tesSUCCESS) but Quaxar returned
    // tecPATH_DRY. Root-caused to AMM synthetic-offer generation: with the
    // competing CLOB tip quality, `amm_offer_for_clob_quality` (rippled
    // `changeSpotPriceQuality`) must produce an offer at >= the CLOB quality so
    // the AMM is not skipped. Pool/quality are the real mainnet values at
    // ledger 107356693 (XRP/USDC AMM 38763.602643 XRP / 57500.75485900167 USDC,
    // fee 54; CLOB tip 3755.33326 XRP for 5624.681641 USDC). The issuer/currency
    // identity does not affect the quadratic math, so a synthetic IOU issue is
    // used for the USDC side.
    fn iou_usdc(mantissa: i64, exponent: i32) -> STAmount {
        let issue = Issue::new(Currency::from([0x55; 20]), AccountID::from([0x42; 20]));
        let number = basics::number::NumberParts::try_from_external_parts(
            mantissa,
            exponent,
            basics::number::get_mantissa_scale(),
        )
        .expect("usdc number");
        STAmount::from_iou_amount(
            sf("sfAmount"),
            IOUAmount::from_number(number).expect("iou amount"),
            issue,
        )
    }

    fn xrp_drops(drops: i64) -> STAmount {
        STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(drops))
    }

    #[test]
    fn amm_offer_for_usdc_to_xrp_clob_tip_is_not_skipped() {
        // Book is USDC(in) -> XRP(out).
        let pool_in = iou_usdc(5_750_075_485_900_167, -11); // 57500.75485900167 USDC
        let pool_out = xrp_drops(38_763_602_643); // 38763.602643 XRP
        let trading_fee: u16 = 54;

        // CLOB tip quality from the first competing USDC->XRP offer.
        let clob_in = iou_usdc(562_468_164_100_000, -11); // 5624.681641 USDC
        let clob_out = xrp_drops(3_755_333_260); // 3755.33326 XRP
        let clob_quality = Quality::from_amounts(&Amounts::new(clob_in, clob_out));

        // Sanity: the AMM spot quality must beat the CLOB tip, so the AMM is
        // eligible (matches the `spot <= clob` skip gate in get_amm_offer).
        let spot_quality =
            Quality::from_amounts(&Amounts::new(pool_in.clone(), pool_out.clone()));
        assert!(
            spot_quality > clob_quality,
            "AMM spot quality {spot_quality:?} must beat CLOB tip {clob_quality:?}"
        );

        // fixAMMv1_1 is active on mainnet.
        let offer = amm_offer_for_clob_quality(
            &pool_in,
            &pool_out,
            clob_quality,
            trading_fee,
            true,
        );

        assert!(
            offer.is_some(),
            "AMM must generate a synthetic offer at the CLOB tip quality; returning None skips \
             the AMM and dries the partial payment (tecPATH_DRY divergence from mainnet)"
        );
        let (amm_in, amm_out) = offer.expect("amm offer");
        assert!(amm_out.signum() > 0, "AMM must offer positive XRP output");
        let amm_quality = Quality::from_amounts(&Amounts::new(amm_in, amm_out));
        assert!(
            amm_quality >= clob_quality,
            "AMM offer quality {amm_quality:?} must be >= CLOB target {clob_quality:?}"
        );
    }
}

/// Construct a transfer amount with the exact executable Book asset while
/// preserving its numeric representation. Pool calculations may originate
/// from a RippleState balance whose embedded issue is oriented differently.
fn normalize_amount_to_asset(amount: &STAmount, asset: Asset) -> STAmount {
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
