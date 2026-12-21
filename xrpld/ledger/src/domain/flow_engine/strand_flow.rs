//! Reverse-then-forward strand execution.
//!
//! This follows rippled's `StrandFlow.h`: evaluate a candidate in reverse to
//! discover its asset-correct required input and first limiting step, discard
//! that probe sandbox, then replay the limiting suffix/prefix in a fresh
//! sandbox.  Only a successful chosen strand is applied to its parent view.

use super::steps::{FlowStep, StepAmount, StepAmounts, StepContext};
use super::{AmmContext, FlowResult, SelfCrossCancellation, Strand};
use crate::domain::ripple_calc::OfferCrossing;
use crate::{ApplyView, FlowSandbox, ReadView, ViewError};
use protocol::{AccountID, Quality, STAmount, Ter};
use std::{cell::Cell, rc::Rc};

const MAX_TRIES: usize = 1000;
const MAX_OFFERS_TO_CONSIDER: u32 = 1500;

#[derive(Debug, Clone)]
struct ReverseProbe {
    cache: Vec<Option<StepAmounts>>,
    limiting_step: Option<usize>,
    // `true` is the special `maxIn` limiter at step zero.  The final run must
    // call fwd on step zero, rather than comparing it to a differently issued
    // deliver amount.
    limited_by_max_in: bool,
}

struct SingleStrandResult {
    amounts: Option<(STAmount, STAmount, bool)>,
    offers_used: u32,
    /// rippled 7307ec8041: a failed strand still reports inactive steps.
    failed_inactive: bool,
    /// The strand filled, but below the quality limit (rippled "Path
    /// rejected by limitQuality"), which is not a failed strand.
    rejected_by_quality: bool,
}

/// Execute strands to deliver the requested amount.
pub fn execute_strands<V: ApplyView>(
    view: &mut V,
    strands: &[Strand],
    deliver: &STAmount,
    partial_payment: bool,
    offer_crossing: OfferCrossing,
    send_max: Option<&STAmount>,
    strand_src: &AccountID,
    strand_dst: &AccountID,
    quality_threshold: Option<Quality>,
    self_cross_cancellation: Option<SelfCrossCancellation>,
) -> FlowResult {
    // rippled StrandFlow keeps `ofrsToRm` for every flow, not only offer
    // crossing: expired, unfunded or malformed offers found by any strand in a
    // pass (including a reverse pass whose sandbox is later reset, or a dry
    // strand) are deleted from the flow sandbox after the pass. Payments
    // previously passed no collector, so such offers stayed on the book
    // (mainnet 107803763, 107806372).
    let self_cross_cancellation = Some(self_cross_cancellation.unwrap_or_default());
    if strands.is_empty() {
        return FlowResult {
            ter: Ter::TEC_PATH_DRY,
            actual_in: send_max
                .map(STAmount::zeroed)
                .unwrap_or_else(|| deliver.zeroed()),
            actual_out: deliver.zeroed(),
        };
    }

    // The aggregate flow is also transactional. Individual chosen strands
    // apply only to this sandbox; an overall PATH_PARTIAL/PATH_DRY drops all
    // of them exactly as rippled's finishFlow drops its returned sandbox.
    // rippled 5bdfe63291: the pass sums check issued overflow only under
    // fixCleanup3_5_0.
    let fix_cleanup_3_5_0 = view.rules().enabled(&protocol::fix_cleanup_3_5_0());
    let check_iou = fix_cleanup_3_5_0;
    let mut aggregate = FlowSandbox::new(view);
    let mut remaining_out = deliver.clone();
    let mut remaining_in = send_max.cloned();
    let mut total_in = send_max
        .map(STAmount::zeroed)
        .unwrap_or_else(|| deliver.zeroed());
    let mut total_out = deliver.zeroed();
    // rippled deliberately retains every liquidity-pass amount in a
    // flat_multiset and re-sums from smallest to largest. Issued-currency
    // addition canonicalizes to finite precision, so accumulating in strand
    // processing order is not associative and can change consensus results.
    let mut saved_ins = Vec::with_capacity(MAX_TRIES);
    let mut saved_outs = Vec::with_capacity(MAX_TRIES);
    // rippled ActiveStrands keeps `next_` as an ORDERED list of strand
    // pointers (not a membership bitmap). `activateNext` stable-sorts that
    // exact ordering by theoretical quality (best first), and after a
    // successful pass the next ordering is: the selected strand (unless
    // inactive) followed by the remaining sorted suffix in order. Preserving
    // this order is consensus-significant: for equal-quality ties the stable
    // sort must see rippled's ordering, otherwise a different strand is
    // consumed first and the ledger diverges. We therefore track an ordered
    // `active_order: Vec<usize>` initialized in path-set order.
    let mut active_order: Vec<usize> = (0..strands.len()).collect();
    // Flow.cpp sets the initial AMM mode from all constructed strands before
    // StrandFlow performs its first quality estimate.
    let amm_context = AmmContext::new(*strand_src, strands.len() > 1);
    let mut offers_considered = 0u32;

    for attempt in 0..MAX_TRIES {
        if remaining_out.signum() <= 0 || remaining_in.as_ref().is_some_and(|v| v.signum() <= 0) {
            break;
        }
        // StrandFlow increments curTry before processing and fails when it
        // reaches MAX_TRIES, so the terminal attempt is never executed.
        if attempt + 1 >= MAX_TRIES {
            return FlowResult {
                ter: Ter::TEL_FAILED_PROCESSING,
                actual_in: total_in.zeroed(),
                actual_out: total_out.zeroed(),
            };
        }

        // Candidate set in rippled `next_` order (path order on the first
        // pass; selected-strand-first-then-suffix order afterwards), skipping
        // emptied strands. rippled does NOT mutate the AMM multi-path mode
        // before `activateNext`'s internal qualityUpperBound estimation: those
        // estimates observe the PRIOR iteration's post-prune multi-path value
        // (or the Flow.cpp initial `strands.size()>1` on the first pass). So
        // we deliberately do not set multi_path here; it is set once below,
        // after pruning, exactly like StrandFlow.h:670.
        let active_indices: Vec<usize> = active_order
            .iter()
            .copied()
            .filter(|index| !strands[*index].is_empty())
            .collect();
        let ordering_context = StepContext {
            strand_src,
            strand_dst,
            strand_deliver: deliver.asset(),
            offer_crossing,
            quality_threshold,
            self_cross_cancellation: self_cross_cancellation.clone(),
            amm_context: amm_context.clone(),
            offer_usage: Rc::new(Cell::new(0)),
            step_inactive: Rc::new(Cell::new(false)),
            previous_redeems: Rc::new(Cell::new(false)),
            previous_line_quality_in: Rc::new(Cell::new(protocol::QUALITY_ONE)),
            has_previous_step: Rc::new(Cell::new(false)),
            previous_step_is_book: Rc::new(Cell::new(false)),
            previous_direct_src: Rc::new(Cell::new(None)),
            is_last_step: Rc::new(Cell::new(false)),
        };
        let mut candidates = match activate_candidates(active_indices, |index| {
            strand_quality_upper_bound(&mut aggregate, &strands[index], &ordering_context).map(
                |quality| {
                    quality
                        .filter(|quality| quality_threshold.is_none_or(|limit| *quality >= limit))
                },
            )
        }) {
            Ok(candidates) => candidates,
            Err(_) => {
                return FlowResult {
                    ter: Ter::TEF_BAD_LEDGER,
                    actual_in: total_in.zeroed(),
                    actual_out: total_out.zeroed(),
                };
            }
        };
        // `sort_by` is stable: equal-quality strands retain path-set order.
        sort_candidates(&mut candidates);
        // `candidates` is the Rust ActiveStrands::cur_ after theoretical
        // quality/limit pruning. This is the value used by execution and by
        // the one-active-strand nonlinear limitOut calculation.
        amm_context.set_multi_path(candidates.len() > 1);

        let mut applied = false;
        // rippled 4f1af6369d `checkFunds`: whether a pass before this one was
        // taken, so the flow sandbox no longer holds the starting balances.
        let had_prior_pass = !saved_outs.is_empty();
        // rippled 7307ec8041: a strand ranked by unusable offers at a book
        // tip consumes nothing. The pass ends without a fill, those offers are
        // removed, and the next pass ranks the strands again. A pass that
        // starts over the offer budget may still fill but does not rank the
        // strands again, so at most one pass runs over budget.
        let budget_left = offers_considered < MAX_OFFERS_TO_CONSIDER;
        let mut retried = false;
        // rippled builds the next iteration's `next_` ordering from the
        // selection: dry/zero strands are dropped, and on a successful pick
        // the order becomes [selected (unless inactive), then the remaining
        // sorted suffix in order]. Strands that were pruned by quality this
        // pass are NOT carried forward (they re-enter only if still active).
        let mut next_order: Vec<usize> = Vec::with_capacity(candidates.len());
        for (candidate_position, (strand_index, _)) in candidates.iter().copied().enumerate() {
            let strand = &strands[strand_index];
            let (strand_out, adjusted_remaining_out) = if candidates.len() == 1 {
                let limited = match quality_threshold {
                    Some(limit) => match limit_single_strand_out(
                        &mut aggregate,
                        strand,
                        &remaining_out,
                        limit,
                        &ordering_context,
                    ) {
                        Ok(limited) => limited,
                        Err(_) => {
                            return FlowResult {
                                ter: Ter::TEF_BAD_LEDGER,
                                actual_in: total_in.zeroed(),
                                actual_out: total_out.zeroed(),
                            };
                        }
                    },
                    None => None,
                };
                limited.unwrap_or_else(|| (remaining_out.clone(), false))
            } else {
                (remaining_out.clone(), false)
            };

            // rippled StrandFlow repeats theoretical-quality pruning directly
            // before executing every OfferCreate strand, including the only
            // active strand. ActiveStrands skips estimation when there is only
            // one candidate because no sorting is needed, but this second gate
            // is still consensus significant: it prevents OfferStream from
            // discovering and permanently removing expired/unfunded offers in
            // a book whose best directory is already below the taker's limit.
            if offer_crossing != OfferCrossing::No
                && let Some(limit) = quality_threshold
            {
                match strand_quality_upper_bound(&mut aggregate, strand, &ordering_context) {
                    Ok(Some(quality)) if quality >= limit => {}
                    Ok(_) => continue,
                    Err(_) => {
                        return FlowResult {
                            ter: Ter::TEF_BAD_LEDGER,
                            actual_in: total_in.zeroed(),
                            actual_out: total_out.zeroed(),
                        };
                    }
                }
            }

            // Every candidate, including a dry probe, owns a child sandbox.
            // No mutation reaches `view` unless this candidate produced a
            // valid amount and was selected below.
            amm_context.clear();
            if let Some(cancellation) = self_cross_cancellation.as_ref() {
                cancellation.begin_strand();
            }
            let result = match execute_single_strand(
                &mut aggregate,
                strand,
                remaining_in.as_ref(),
                &strand_out,
                strand_src,
                strand_dst,
                offer_crossing,
                quality_threshold,
                self_cross_cancellation.clone(),
                amm_context.clone(),
                adjusted_remaining_out,
            ) {
                Ok(result) => result,
                Err(ter) => {
                    return FlowResult {
                        ter,
                        actual_in: total_in.zeroed(),
                        actual_out: total_out.zeroed(),
                    };
                }
            };

            offers_considered = offers_considered.saturating_add(result.offers_used);
            // rippled 7307ec8041: with more than one strand, a strand that
            // removed offers but filled nothing may have been ranked by a tip
            // it could not fill. Rank again before treating it as dry. Every
            // such pass removes an offer, so this terminates.
            let failed = match &result.amounts {
                None => !result.rejected_by_quality,
                Some((_, amount_out, _)) => amount_out.signum() <= 0,
            };
            if failed
                && fix_cleanup_3_5_0
                && amm_context.multi_path()
                && budget_left
                && !result.failed_inactive
                && self_cross_cancellation
                    .as_ref()
                    .is_some_and(SelfCrossCancellation::strand_recorded)
            {
                tracing::trace!(target: "ledger", "Unusable tip, strands ranked again next pass");
                for (remaining_index, _) in candidates.iter().skip(candidate_position) {
                    next_order.push(*remaining_index);
                }
                retried = true;
                break;
            }
            let Some((amount_in, amount_out, inactive)) = result.amounts else {
                // Dry strand: rippled drops it from `next_` (not carried).
                continue;
            };
            if amount_out.signum() <= 0 {
                // Zero output: dropped from `next_` like rippled.
                continue;
            }

            insert_sorted(&mut saved_ins, amount_in);
            insert_sorted(&mut saved_outs, amount_out);
            let (Some(sum_in), Some(sum_out)) = (
                sum_sorted(&saved_ins, &total_in, check_iou),
                sum_sorted(&saved_outs, &total_out, check_iou),
            ) else {
                return FlowResult {
                    ter: Ter::TEC_PATH_DRY,
                    actual_in: total_in.zeroed(),
                    actual_out: total_out.zeroed(),
                };
            };
            total_in = sum_in;
            total_out = sum_out;
            remaining_out = deliver.clone() - total_out.clone();
            if let Some(send_max) = send_max {
                remaining_in = Some(send_max.clone() - total_in.clone());
            }
            if inactive {
                // rippled: an inactive selected strand is NOT re-added to
                // next_; only the remaining sorted suffix carries forward.
            } else {
                next_order.push(strand_index);
            }
            for (remaining_index, _) in candidates.iter().skip(candidate_position + 1) {
                next_order.push(*remaining_index);
            }
            applied = true;
            amm_context.update();
            break;
        }

        active_order = next_order;

        // rippled StrandFlow: once the pass is applied, delete every offer
        // the pass marked for removal (`ofrsToRm`) from the flow sandbox,
        // even when the strand that found it was dry. rippled 4f1af6369d:
        // once an earlier pass was taken (`checkFunds`), an offer whose
        // removal may be caused by those passes is removed only on success.
        if let Some(cancellation) = self_cross_cancellation.as_ref() {
            let check_funds = had_prior_pass && fix_cleanup_3_5_0;
            // rippled #8772: with fixCleanup3_6_0 the transactor erases the
            // persistent entries again after a tec reset, so only a removal
            // that does not depend on this transaction is persistent: not a
            // self-crossed offer, and not one whose removal may be caused by
            // the prior passes.
            let fix_cleanup_3_6_0 = aggregate.rules().enabled(&protocol::fix_cleanup_3_6_0());
            for offer_key in cancellation.take_iteration_keys() {
                let mut keep_on_fail = true;
                if check_funds {
                    match removal_caused_by_prior_passes(&mut aggregate, offer_key) {
                        Ok(true) => {
                            keep_on_fail = false;
                            cancellation.keep_only_on_success(offer_key);
                        }
                        Ok(false) => {}
                        Err(_) => {
                            return FlowResult {
                                ter: Ter::TEF_BAD_LEDGER,
                                actual_in: total_in.zeroed(),
                                actual_out: total_out.zeroed(),
                            };
                        }
                    }
                }
                let persistent = !fix_cleanup_3_6_0
                    || (keep_on_fail && !cancellation.is_self_crossed(&offer_key));
                let ter = delete_offer_if_present(&mut aggregate, offer_key, persistent);
                if ter != Ter::TES_SUCCESS {
                    return FlowResult {
                        ter,
                        actual_in: total_in.zeroed(),
                        actual_out: total_out.zeroed(),
                    };
                }
            }
            cancellation.end_pass();
        }

        // rippled 7307ec8041: a retried pass fills nothing, so neither the
        // dry check nor the offer cap ends the payment on it. The next pass
        // cannot retry once the budget is spent.
        if !retried && (!applied || offers_considered >= MAX_OFFERS_TO_CONSIDER) {
            break;
        }
    }

    let result = if let Some(ter) = incomplete_offer_crossing_result(
        &total_out,
        deliver,
        partial_payment,
        offer_crossing,
        remaining_in.as_ref(),
    ) {
        FlowResult {
            ter,
            actual_in: total_in,
            actual_out: total_out,
        }
    } else {
        FlowResult {
            ter: Ter::TES_SUCCESS,
            actual_in: total_in,
            actual_out: total_out,
        }
    };

    if result.ter == Ter::TES_SUCCESS && aggregate.apply().is_err() {
        return FlowResult {
            ter: Ter::TEF_INTERNAL,
            actual_in: deliver.zeroed(),
            actual_out: deliver.zeroed(),
        };
    }
    finish_flow_assets(result, deliver, send_max, strand_src)
}

/// rippled `finishFlow`: `actualAmountOut = toSTAmount(f.out, dstAsset)` and
/// `actualAmountIn = toSTAmount(f.in, srcAsset)`. The step totals carry the
/// assets of the strand's last and first steps; the result carries the
/// requested ones: `dstAsset` is the deliver asset, and `srcAsset` is
/// sendMax's asset or, without sendMax, the deliver currency issued by the
/// source (XRP stays XRP; MPT stays the MPT). These differ when an issuer
/// receives (CheckCash by the issuer: DeliverMin names the casher, the last
/// step delivers the writer's IOU), which is consensus-visible through
/// DeliveredAmount (testnet 21598425).
fn finish_flow_assets(
    mut result: FlowResult,
    deliver: &STAmount,
    send_max: Option<&STAmount>,
    strand_src: &AccountID,
) -> FlowResult {
    let dst_asset = deliver.asset();
    let src_asset = match send_max {
        Some(send_max) => send_max.asset(),
        None => match dst_asset {
            protocol::Asset::Issue(issue) if !issue.native() => {
                protocol::Asset::Issue(protocol::Issue::new(issue.currency, *strand_src))
            }
            asset => asset,
        },
    };
    if result.actual_out.asset() != dst_asset {
        result.actual_out.set_issue(dst_asset);
    }
    if result.actual_in.asset() != src_asset {
        result.actual_in.set_issue(src_asset);
    }
    result
}

/// `offerDelete(sb, ...)` for an offer still in the flow sandbox.
///
/// rippled #8739: a `persistent` removal is recorded as a persistent delete.
/// When an applied strand sandbox already erased the offer, only its key is
/// recorded (`sb.markPersistent(o)`).
fn delete_offer_if_present<V: ApplyView>(
    view: &mut V,
    offer_key: basics::base_uint::Uint256,
    persistent: bool,
) -> Ter {
    let ter = match view.peek(protocol::offer_keylet_from_key(offer_key)) {
        Ok(Some(offer)) => match crate::offer_helpers::offer_delete(view, offer) {
            Ok(ter) => ter,
            Err(_) => Ter::TEF_BAD_LEDGER,
        },
        Ok(None) => Ter::TES_SUCCESS,
        Err(_) => Ter::TEF_BAD_LEDGER,
    };
    if ter == Ter::TES_SUCCESS && persistent {
        view.mark_persistent(offer_key);
    }
    ter
}

/// rippled `isRemovalCausedByPriorPasses` (4f1af6369d, 0641a6607a): whether
/// an offer a strand marked for removal may be removable only because of the
/// passes already taken, which are in the flow sandbox and not in its base
/// view: the owner's funds for the offer's TakerGets differ between the two
/// (read the way OfferStream reads them), or the owner is authorized for an
/// LPToken's pool assets in the base view and not in the sandbox. An expired
/// offer, or one not in the base view, reports false.
fn removal_caused_by_prior_passes<V: ApplyView>(
    sandbox: &mut FlowSandbox<'_, V>,
    offer_key: basics::base_uint::Uint256,
) -> Result<bool, ViewError> {
    if !sandbox.rules().enabled(&protocol::fix_cleanup_3_5_0()) {
        return Ok(false);
    }
    let base = sandbox.parent_mut();
    let Some(offer) = base.read(protocol::offer_keylet_from_key(offer_key))? else {
        return Ok(false);
    };
    let expiration = protocol::get_field_by_symbol("sfExpiration");
    if offer.is_field_present(expiration)
        && base.parent_close_time().as_seconds() >= offer.get_field_u32(expiration)
    {
        return Ok(false);
    }
    let owner = offer.get_account_id(protocol::get_field_by_symbol("sfAccount"));
    let taker_gets = offer.get_field_amount(protocol::get_field_by_symbol("sfTakerGets"));
    let taker_pays = offer.get_field_amount(protocol::get_field_by_symbol("sfTakerPays"));
    let base_funds =
        crate::domain::ripple_calc::book_step::get_owner_funds(base, &owner, &taker_gets)?;
    let lp_token_authorized = |view: &dyn ReadView, amount: &STAmount| match amount.asset() {
        protocol::Asset::Issue(issue) if !issue.native() => Ok(
            crate::mptoken_helpers::check_lp_token_authorization(view, &owner, &issue)?
                == Ter::TES_SUCCESS,
        ),
        _ => Ok::<bool, ViewError>(true),
    };
    let base_authorized = [
        lp_token_authorized(&*base, &taker_gets)?,
        lp_token_authorized(&*base, &taker_pays)?,
    ];
    let funds =
        crate::domain::ripple_calc::book_step::get_owner_funds(sandbox, &owner, &taker_gets)?;
    if base_funds != funds {
        return Ok(true);
    }
    Ok((base_authorized[0] && !lp_token_authorized(&*sandbox, &taker_gets)?)
        || (base_authorized[1] && !lp_token_authorized(&*sandbox, &taker_pays)?))
}

fn insert_sorted(amounts: &mut Vec<STAmount>, amount: STAmount) {
    let index = amounts.partition_point(|saved| saved <= &amount);
    amounts.insert(index, amount);
}

/// Sum the retained pass amounts smallest-first. rippled 578224f2e6: `None`
/// when an integral aggregate overflows; callers treat that as a dry path.
/// rippled 5bdfe63291: an issued aggregate overflow is also `None` when
/// `check_iou` (fixCleanup3_5_0) is set; otherwise it panics as before.
fn sum_sorted(amounts: &[STAmount], zero: &STAmount, check_iou: bool) -> Option<STAmount> {
    let Some((first, rest)) = amounts.split_first() else {
        return Some(zero.zeroed());
    };
    rest.iter().try_fold(first.clone(), |sum, amount| {
        protocol::checked_step_add(&sum, amount, check_iou)
    })
}

fn incomplete_offer_crossing_result(
    total_out: &STAmount,
    deliver: &STAmount,
    partial_payment: bool,
    offer_crossing: OfferCrossing,
    remaining_in: Option<&STAmount>,
) -> Option<Ter> {
    if total_out != deliver {
        if total_out > deliver {
            return Some(Ter::TEF_EXCEPTION);
        }
        if !partial_payment {
            // rippled #7366 retired fixFillOrKill: without partial payment the
            // caller requires the full output (payments and FillOrKill offers)
            // unless it is a tfSell crossing, which is judged on input below.
            if offer_crossing != OfferCrossing::Sell {
                return Some(Ter::TEC_PATH_PARTIAL);
            }
        } else if total_out.signum() == 0 {
            return Some(Ter::TEC_PATH_DRY);
        }
    }

    if !partial_payment && offer_crossing == OfferCrossing::Sell {
        return remaining_in
            .is_some_and(|amount| amount.signum() != 0)
            .then_some(Ter::TEC_PATH_PARTIAL);
    }
    None
}

/// Run one strand. rippled's single-strand `flow()` catches a
/// `FlowException` (a step's `tec` failure such as `tecPATH_DRY` from
/// `checkedStepAdd`, or `tecINTERNAL`) and returns a failed `StrandResult`
/// that keeps the strand's `ofrsToRm`: the strand is dry and the other
/// strands of the pass still run. Ledger read failures still abort the flow.
#[allow(clippy::too_many_arguments)]
fn execute_single_strand<V: ApplyView>(
    parent: &mut V,
    strand: &Strand,
    max_in: Option<&STAmount>,
    requested_out: &STAmount,
    strand_src: &AccountID,
    strand_dst: &AccountID,
    offer_crossing: OfferCrossing,
    quality_threshold: Option<Quality>,
    self_cross_cancellation: Option<SelfCrossCancellation>,
    amm_context: AmmContext,
    adjusted_remaining_out: bool,
) -> Result<SingleStrandResult, Ter> {
    let offer_usage = Rc::new(Cell::new(0));
    let step_inactive = Rc::new(Cell::new(false));
    match execute_single_strand_inner(
        parent,
        strand,
        max_in,
        requested_out,
        strand_src,
        strand_dst,
        offer_crossing,
        quality_threshold,
        self_cross_cancellation.clone(),
        amm_context,
        adjusted_remaining_out,
        &offer_usage,
        &step_inactive,
    ) {
        Err(ter) if protocol::is_tec_claim(ter) => {
            // Offers the stream judged before the exception stay marked.
            if let Some(cancellation) = self_cross_cancellation.as_ref() {
                let resolved = cancellation.resolve_funding_against(parent);
                if resolved != Ter::TES_SUCCESS {
                    return Err(resolved);
                }
            }
            Ok(SingleStrandResult {
                amounts: None,
                offers_used: offer_usage.get(),
                failed_inactive: step_inactive.get(),
                rejected_by_quality: false,
            })
        }
        result => result,
    }
}

/// Run one strand against two nested sandboxes: a discarded reverse probe and
/// a fresh final sandbox.  This reset is the Rust equivalent of rippled's
/// `sb.emplace(&baseView)` when a limiting step is discovered.
#[allow(clippy::too_many_arguments)]
fn execute_single_strand_inner<V: ApplyView>(
    parent: &mut V,
    strand: &Strand,
    max_in: Option<&STAmount>,
    requested_out: &STAmount,
    strand_src: &AccountID,
    strand_dst: &AccountID,
    offer_crossing: OfferCrossing,
    quality_threshold: Option<Quality>,
    self_cross_cancellation: Option<SelfCrossCancellation>,
    amm_context: AmmContext,
    adjusted_remaining_out: bool,
    offer_usage: &Rc<Cell<u32>>,
    step_inactive: &Rc<Cell<bool>>,
) -> Result<SingleStrandResult, Ter> {
    let preceding_contexts =
        preceding_step_contexts(parent, strand, offer_crossing).map_err(|_| Ter::TEF_BAD_LEDGER)?;
    let context = StepContext {
        strand_src,
        strand_dst,
        strand_deliver: requested_out.asset(),
        offer_crossing,
        quality_threshold,
        self_cross_cancellation,
        amm_context,
        offer_usage: offer_usage.clone(),
        step_inactive: step_inactive.clone(),
        previous_redeems: Rc::new(Cell::new(false)),
        previous_line_quality_in: Rc::new(Cell::new(protocol::QUALITY_ONE)),
        has_previous_step: Rc::new(Cell::new(false)),
        previous_step_is_book: Rc::new(Cell::new(false)),
        previous_direct_src: Rc::new(Cell::new(None)),
        is_last_step: Rc::new(Cell::new(false)),
    };

    let probe = {
        // rippled 0641a6607a: OfferStream's cancelView_ is this strand's
        // base view; nested views read it through `strand_base_read`.
        let mut dry_sandbox = FlowSandbox::new_strand_root(parent);
        reverse_probe(
            &mut dry_sandbox,
            strand,
            max_in,
            requested_out,
            &context,
            &preceding_contexts,
        )?
    };
    // `dry_sandbox` was deliberately dropped without `apply`.

    // rippled compares owner funds against `afView`, this strand's parent.
    // OfferStream decides `permRmOffer` inline while the strand runs, so a
    // found-unfunded offer joins `ofrsToRm` even when the strand later
    // proves dry (mainnet 107899967: 3485735D... in a dry DCHAMP/XRP strand).
    if let Some(cancellation) = context.self_cross_cancellation.as_ref() {
        let ter = cancellation.resolve_funding_against(parent);
        if ter != Ter::TES_SUCCESS {
            return Err(ter);
        }
    }
    let Some(probe) = probe else {
        return Ok(SingleStrandResult {
            amounts: None,
            offers_used: offer_usage.get(),
            failed_inactive: step_inactive.get(),
            rejected_by_quality: false,
        });
    };
    // The replay steps the same offers; its observations were resolved above.
    struct ClearOnExit(Option<SelfCrossCancellation>);
    impl Drop for ClearOnExit {
        fn drop(&mut self) {
            if let Some(cancellation) = self.0.as_ref() {
                cancellation.clear_funding_sensitive();
            }
        }
    }
    let _clear_replay_observations = ClearOnExit(context.self_cross_cancellation.clone());

    offer_usage.set(0);
    let mut final_sandbox = FlowSandbox::new_strand_root(parent);
    let Some(final_cache) = replay_probe(
        &mut final_sandbox,
        strand,
        max_in,
        requested_out,
        &context,
        &probe,
        &preceding_contexts,
    )?
    else {
        return Ok(SingleStrandResult {
            amounts: None,
            offers_used: offer_usage.get(),
            failed_inactive: step_inactive.get(),
            rejected_by_quality: false,
        });
    };

    let Some(first) = final_cache.first().and_then(Option::as_ref) else {
        return Ok(SingleStrandResult {
            amounts: None,
            offers_used: offer_usage.get(),
            failed_inactive: step_inactive.get(),
            rejected_by_quality: false,
        });
    };
    let Some(last) = final_cache.last().and_then(Option::as_ref) else {
        return Ok(SingleStrandResult {
            amounts: None,
            offers_used: offer_usage.get(),
            failed_inactive: step_inactive.get(),
            rejected_by_quality: false,
        });
    };
    if first.input.is_zero() || last.output.is_zero() {
        return Ok(SingleStrandResult {
            amounts: None,
            offers_used: offer_usage.get(),
            failed_inactive: step_inactive.get(),
            rejected_by_quality: false,
        });
    }

    let amount_in = first.input.amount().clone();
    let amount_out = last.output.amount().clone();
    if let Some(limit) = quality_threshold {
        let realized = Quality::from_amounts(&protocol::Amounts::new(
            amount_in.clone(),
            amount_out.clone(),
        ));
        if realized < limit
            && !(adjusted_remaining_out
                && crate::domain::amm_helpers::within_relative_distance_quality(
                    realized,
                    limit,
                    basics::number::NumberParts::from_i64_and_exponent(1, -7),
                ))
        {
            return Ok(SingleStrandResult {
                amounts: None,
                offers_used: offer_usage.get(),
                failed_inactive: false,
                rejected_by_quality: true,
            });
        }
    }

    let inactive = final_cache.iter().flatten().any(|amounts| amounts.inactive);
    // A successful strand alone is allowed to affect the accumulated parent.
    // This parent can itself be the transaction-level flow sandbox.
    if final_sandbox.apply().is_err() {
        return Err(Ter::TEF_INTERNAL);
    }
    Ok(SingleStrandResult {
        amounts: Some((amount_in, amount_out, inactive)),
        offers_used: offer_usage.get(),
        failed_inactive: inactive,
        rejected_by_quality: false,
    })
}

fn limit_single_strand_out<V: ApplyView>(
    view: &mut V,
    strand: &Strand,
    remaining_out: &STAmount,
    limit: Quality,
    context: &StepContext<'_>,
) -> Result<Option<(STAmount, bool)>, ViewError> {
    use protocol::{QualityFunction, QualityFunctionClobLikeTag};
    let mut combined: Option<QualityFunction> = None;
    let mut previous_redeems = false;
    let preceding_contexts = preceding_step_contexts(view, strand, context.offer_crossing)?;
    for (index, step) in strand.iter().enumerate() {
        set_preceding_step_context(context, strand, index, &preceding_contexts);
        let (qf, direction) = match step {
            super::StepKind::Book {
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
                let Some(function) = crate::domain::ripple_calc::book_step::book_quality_function(
                    view,
                    &book,
                    context.quality_threshold,
                    &context.amm_context,
                    *owner_pays_transfer_fee,
                    previous_redeems,
                    context.strand_dst,
                    context.strand_deliver,
                )?
                else {
                    return Ok(None);
                };
                (
                    function,
                    super::steps::book_step_redeems(*owner_pays_transfer_fee),
                )
            }
            _ => {
                let Some((quality, direction)) =
                    step.quality_upper_bound(view, previous_redeems, context)?
                else {
                    return Ok(None);
                };
                (
                    QualityFunction::from_quality(quality, QualityFunctionClobLikeTag),
                    direction,
                )
            }
        };
        if let Some(current) = &mut combined {
            current.combine(&qf);
        } else {
            combined = Some(qf);
        }
        previous_redeems = direction;
    }
    let Some(qf) = combined else {
        return Ok(None);
    };
    if qf.is_const() {
        return Ok(None);
    }
    let Some(continuous) = qf.out_from_avg_q(limit) else {
        return Ok(None);
    };
    let out = protocol::to_amount_from_number::<STAmount>(
        remaining_out.asset(),
        continuous,
        basics::number::RoundingMode::ToNearest,
    )
    .ok();
    let Some(mut out) = out else {
        return Ok(None);
    };
    if view.rules().enabled(&protocol::feature_id("MPTokensV2"))
        && (remaining_out.native() || matches!(remaining_out.asset(), protocol::Asset::MPTIssue(_)))
        && crate::domain::amm_helpers::stamount_as_number(&out) > continuous
        && !qf.satisfies_avg_q(limit, crate::domain::amm_helpers::stamount_as_number(&out))
    {
        let adjusted = protocol::to_amount_from_number::<STAmount>(
            remaining_out.asset(),
            continuous,
            basics::number::RoundingMode::Downward,
        )
        .ok();
        let Some(adjusted) = adjusted else {
            return Ok(None);
        };
        out = adjusted;
    }
    if crate::domain::amm_helpers::within_relative_distance_amount(
        out.clone(),
        remaining_out.clone(),
        basics::number::NumberParts::from_i64_and_exponent(1, -9),
    ) {
        return Ok(None);
    }
    Ok((out < *remaining_out).then_some((out, true)))
}

fn preceding_step_contexts<V: ApplyView>(
    view: &mut V,
    strand: &Strand,
    offer_crossing: OfferCrossing,
) -> Result<Vec<(bool, u32)>, ViewError> {
    use crate::domain::ripple_calc::direct_step::{
        DebtDirection, QualityDirection, get_quality, max_payment_flow,
    };
    let mut result = Vec::with_capacity(strand.len());
    let mut previous_redeems = false;
    let mut previous_line_quality_in = protocol::QUALITY_ONE;
    for step in strand {
        result.push((previous_redeems, previous_line_quality_in));
        previous_redeems = match step {
            super::StepKind::Direct { src, dst, currency } => {
                max_payment_flow(view, src, dst, *currency)?.1 == DebtDirection::Redeems
            }
            super::StepKind::MptEndpoint { src, issue, .. } => *src != issue.issuer(),
            // BookPaymentStep::debtDirection returns Redeems so the following
            // issuing DirectStep charges the issuer transfer rate. Offer
            // crossing sets ownerPaysTransferFee and returns Issues instead.
            super::StepKind::Book {
                owner_pays_transfer_fee,
                ..
            } => super::steps::book_step_redeems(*owner_pays_transfer_fee),
            super::StepKind::XrpEndpoint { .. } => false,
        };
        previous_line_quality_in = match step {
            super::StepKind::Direct { src, dst, currency }
                if offer_crossing == OfferCrossing::No =>
            {
                get_quality(view, dst, src, *currency, QualityDirection::In)?
            }
            _ => protocol::QUALITY_ONE,
        };
    }
    Ok(result)
}

fn strand_quality_upper_bound<V: ApplyView>(
    view: &mut V,
    strand: &Strand,
    context: &StepContext<'_>,
) -> Result<Option<Quality>, ViewError> {
    let mut quality = {
        let one = STAmount::from_xrp_amount(protocol::XRPAmount::from_drops(1));
        Quality::from_amounts(&protocol::Amounts::new(one.clone(), one))
    };
    let mut previous_redeems = false;
    let preceding_contexts = preceding_step_contexts(view, strand, context.offer_crossing)?;
    for (index, step) in strand.iter().enumerate() {
        set_preceding_step_context(context, strand, index, &preceding_contexts);
        let Some((step_quality, direction)) =
            step.quality_upper_bound(view, previous_redeems, context)?
        else {
            return Ok(None);
        };
        quality = protocol::composed_quality(quality, step_quality);
        previous_redeems = direction;
    }
    Ok(Some(quality))
}

fn sort_candidates(candidates: &mut [(usize, Quality)]) {
    candidates.sort_by(|lhs, rhs| rhs.1.cmp(&lhs.1));
}

fn quality_estimation_required(active_count: usize) -> bool {
    active_count > 1
}

fn activate_candidates(
    active_indices: Vec<usize>,
    mut estimate: impl FnMut(usize) -> Result<Option<Quality>, ViewError>,
) -> Result<Vec<(usize, Quality)>, ViewError> {
    if !quality_estimation_required(active_indices.len()) {
        return Ok(active_indices
            .into_iter()
            .map(|index| (index, Quality::default()))
            .collect());
    }
    let mut candidates = Vec::with_capacity(active_indices.len());
    for index in active_indices {
        if let Some(quality) = estimate(index)? {
            candidates.push((index, quality));
        }
    }
    Ok(candidates)
}

/// Reverse through the strand to discover exact per-step required inputs.
/// Any liquidity or max-input limit records the first limiting step.
fn reverse_probe<V: ApplyView>(
    sandbox: &mut V,
    strand: &Strand,
    max_in: Option<&STAmount>,
    requested_out: &STAmount,
    context: &StepContext<'_>,
    preceding_contexts: &[(bool, u32)],
) -> Result<Option<ReverseProbe>, Ter> {
    let mut cache = vec![None; strand.len()];
    let mut step_out = StepAmount::new(requested_out.clone());
    let mut limiting_step = None;
    let mut limited_by_max_in = false;

    for index in (0..strand.len()).rev() {
        set_preceding_step_context(context, strand, index, preceding_contexts);
        let amounts = strand[index].rev(sandbox, &step_out, context)?;
        if amounts.output.is_zero() {
            return Ok(None);
        }

        let output_limited = !amounts.output.equivalent(&step_out);

        // rippled tests the first step's SendMax before treating that same
        // step's short output as a liquidity limit. The input is tagged, so a
        // malformed strand cannot turn this into a USD-vs-XRP comparison.
        // Keep replacing a downstream limiter when an earlier step also
        // limits. rippled resets its sandbox and re-executes at every such
        // step while walking backwards, so the final (lowest-index) limiter
        // is the point from which the forward suffix must be replayed.
        if index == 0 {
            if let Some(max_in) = max_in {
                match amounts.input.greater_than(max_in) {
                    Some(true) => {
                        limiting_step = Some(0);
                        limited_by_max_in = true;
                    }
                    Some(false) if output_limited => {
                        limiting_step = Some(index);
                    }
                    Some(false) => {}
                    None => return Ok(None),
                }
            } else if output_limited {
                limiting_step = Some(index);
            }
        } else if output_limited {
            limiting_step = Some(index);
        }

        cache[index] = Some(amounts.clone());
        step_out = amounts.input;
    }

    Ok(Some(ReverseProbe {
        cache,
        limiting_step,
        limited_by_max_in,
    }))
}

/// Replay the amount plan in the fresh sandbox.  This is the exact shape of
/// rippled's post-reset execution: re-run the limiting step, reverse before
/// it, then forward after it.  With no limiter, a complete reverse pass is
/// replayed and its sandbox becomes the result.
fn replay_probe<V: ApplyView>(
    sandbox: &mut V,
    strand: &Strand,
    max_in: Option<&STAmount>,
    requested_out: &STAmount,
    context: &StepContext<'_>,
    probe: &ReverseProbe,
    preceding_contexts: &[(bool, u32)],
) -> Result<Option<Vec<Option<StepAmounts>>>, Ter> {
    let mut cache = vec![None; strand.len()];

    let limiting = probe.limiting_step.unwrap_or(strand.len());
    if probe.limited_by_max_in {
        let Some(max_in) = max_in else {
            return Ok(None);
        };
        let Some(expected) = probe.cache[0].as_ref() else {
            return Ok(None);
        };
        set_preceding_step_context(context, strand, 0, preceding_contexts);
        let actual = strand[0].fwd(sandbox, &StepAmount::new(max_in.clone()), expected, context)?;
        if actual.output.is_zero() || !actual.input.equivalent(&StepAmount::new(max_in.clone())) {
            return Ok(None);
        }
        cache[0] = Some(actual);
    } else {
        // If the initial reverse pass found a liquidity limit, its reduced
        // output is what must be re-executed after resetting the sandbox.
        let mut step_out = if limiting < strand.len() {
            let Some(amounts) = probe.cache[limiting].as_ref() else {
                return Ok(None);
            };
            amounts.output.clone()
        } else {
            StepAmount::new(requested_out.clone())
        };
        let reverse_start = if limiting < strand.len() {
            limiting
        } else {
            strand.len() - 1
        };

        for index in (0..=reverse_start).rev() {
            set_preceding_step_context(context, strand, index, preceding_contexts);
            let actual = strand[index].rev(sandbox, &step_out, context)?;
            if actual.output.is_zero() || !actual.output.equivalent(&step_out) {
                return Ok(None);
            }
            step_out = actual.input.clone();
            cache[index] = Some(actual);
        }
    }

    let forward_start = if probe.limited_by_max_in {
        1
    } else {
        limiting + 1
    };
    let mut step_in = if probe.limited_by_max_in {
        let Some(amounts) = cache[0].as_ref() else {
            return Ok(None);
        };
        amounts.output.clone()
    } else if limiting < strand.len() {
        let Some(amounts) = cache[limiting].as_ref() else {
            return Ok(None);
        };
        amounts.output.clone()
    } else {
        // No limiting step means the reversed execution already processed all
        // steps.  There is no forward suffix to replay.
        return Ok(Some(cache));
    };

    for index in forward_start..strand.len() {
        set_preceding_step_context(context, strand, index, preceding_contexts);
        let Some(expected) = probe.cache[index].as_ref() else {
            return Ok(None);
        };
        let actual = strand[index].fwd(sandbox, &step_in, expected, context)?;
        if actual.output.is_zero() || !actual.input.equivalent(&step_in) {
            return Ok(None);
        }
        step_in = actual.output.clone();
        cache[index] = Some(actual);
    }

    Ok(Some(cache))
}

fn set_preceding_step_context(
    context: &StepContext<'_>,
    strand: &Strand,
    index: usize,
    preceding_contexts: &[(bool, u32)],
) {
    context.previous_redeems.set(preceding_contexts[index].0);
    context
        .previous_line_quality_in
        .set(preceding_contexts[index].1);
    context.has_previous_step.set(index != 0);
    context.previous_step_is_book.set(
        index
            .checked_sub(1)
            .and_then(|previous| strand.get(previous))
            .is_some_and(|step| matches!(step, super::StepKind::Book { .. })),
    );
    context.previous_direct_src.set(
        index
            .checked_sub(1)
            .and_then(|previous| strand.get(previous))
            .and_then(|step| match step {
                super::StepKind::Direct { src, .. } | super::StepKind::MptEndpoint { src, .. } => {
                    Some(*src)
                }
                _ => None,
            }),
    );
    context.is_last_step.set(index + 1 == strand.len());
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{ApplyFlags, Asset, Issue, XRPAmount, get_field_by_symbol};
    use std::sync::Arc;

    use crate::{ApplyViewImpl, Ledger};

    fn sf(name: &str) -> &'static protocol::SField {
        get_field_by_symbol(name)
    }

    #[test]
    fn reverse_send_max_uses_first_step_asset_not_deliver_asset() {
        let issuer = AccountID::from_array([7; 20]);
        let usd = protocol::currency_from_string("USD");
        let required_usd = StepAmount::new(STAmount::from_iou_amount(
            sf("sfAmount"),
            protocol::IOUAmount::from_parts(12, 0).expect("valid iou"),
            Issue::new(usd, issuer),
        ));
        let send_max_usd = STAmount::from_iou_amount(
            sf("sfAmount"),
            protocol::IOUAmount::from_parts(10, 0).expect("valid iou"),
            Issue::new(usd, issuer),
        );
        let deliver_xrp = STAmount::from_xrp_amount(XRPAmount::from_drops(1));

        assert_eq!(required_usd.greater_than(&send_max_usd), Some(true));
        // A USD requirement cannot be numerically compared with an XRP
        // delivery limit; the tagged amount rejects that operation.
        assert_eq!(required_usd.greater_than(&deliver_xrp), None);
    }

    fn quality(input: i64, output: i64) -> Quality {
        Quality::from_amounts(&protocol::Amounts::new(
            STAmount::from_xrp_amount(XRPAmount::from_drops(input)),
            STAmount::from_xrp_amount(XRPAmount::from_drops(output)),
        ))
    }

    #[test]
    fn active_strands_are_stably_sorted_best_quality_first() {
        let equal = quality(2, 3);
        let best = quality(1, 2);
        let mut candidates = vec![(7, equal), (4, best), (2, equal)];
        sort_candidates(&mut candidates);
        assert_eq!(
            candidates.iter().map(|entry| entry.0).collect::<Vec<_>>(),
            vec![4, 7, 2]
        );
    }

    #[test]
    fn resource_caps_match_rippled_flow() {
        assert_eq!(MAX_TRIES, 1000);
        assert_eq!(MAX_OFFERS_TO_CONSIDER, 1500);
    }

    #[test]
    fn book_debt_direction_distinguishes_payment_from_offer_crossing() {
        let issuer = AccountID::from_array([0x51; 20]);
        let issue = Issue::new(protocol::currency_from_string("USD"), issuer);
        let endpoint = super::super::StepKind::XrpEndpoint {
            account: issuer,
            is_last: true,
            reserve_reduction: 0,
        };
        let make_book = |owner_pays_transfer_fee| super::super::StepKind::Book {
            book_in: Asset::Issue(issue),
            book_out: Asset::Issue(protocol::xrp_issue()),
            domain: None,
            owner_pays_transfer_fee,
            remove_self_crossing: false,
        };
        let mut view = ApplyViewImpl::new(
            Arc::new(Ledger::from_ledger_seq_and_close_time(1, 1, false)),
            ApplyFlags::NONE,
        );

        let payment = vec![make_book(false), endpoint.clone()];
        let payment_context = preceding_step_contexts(&mut view, &payment, OfferCrossing::No)
            .expect("payment contexts");
        assert!(payment_context[1].0, "BookPaymentStep reports Redeems");

        let crossing = vec![make_book(true), endpoint];
        let crossing_context = preceding_step_contexts(&mut view, &crossing, OfferCrossing::Yes)
            .expect("offer-crossing contexts");
        assert!(
            !crossing_context[1].0,
            "BookOfferCrossingStep reports Issues"
        );
    }

    fn iou(mantissa: i64, exponent: i32) -> STAmount {
        let issuer = AccountID::from_array([0x42; 20]);
        STAmount::from_iou_amount(
            sf("sfAmount"),
            protocol::IOUAmount::from_parts(mantissa, exponent).expect("canonical IOU amount"),
            Issue::new(protocol::currency_from_string("USD"), issuer),
        )
    }

    #[test]
    fn sorted_pass_accumulation_reports_integral_overflow_as_none() {
        // rippled 578224f2e6: an XRP or MPT aggregate that would wrap i64 is a
        // dry path, not a silently wrapped total.
        let issue = protocol::MPTIssue::new(protocol::MPTID::default());
        let mpt = |value| {
            STAmount::from_mpt_amount(sf("sfAmount"), protocol::MPTAmount::from_value(value), issue)
        };
        let near_max = mpt(i64::MAX - 1);
        for check_iou in [false, true] {
            assert!(sum_sorted(&[mpt(1), near_max.clone()], &mpt(0), check_iou).is_some());
            assert!(sum_sorted(&[mpt(2), near_max.clone()], &mpt(0), check_iou).is_none());
            assert!(protocol::checked_step_add(&near_max, &mpt(2), check_iou).is_none());
            assert_eq!(
                protocol::checked_step_add(&mpt(3), &mpt(4), check_iou),
                Some(mpt(7))
            );
            // Issued amounts are Number-backed and never report integral overflow.
            let big = iou(9_999_999_999_999_999, -5);
            assert!(protocol::checked_step_add(&big, &big, check_iou).is_some());
        }
    }

    #[test]
    fn sorted_pass_accumulation_iou_overflow_is_gated_on_fix_cleanup_3_5_0() {
        // rippled 5bdfe63291: an issued aggregate above the IOU exponent range
        // is a dry path (None) under fixCleanup3_5_0. Without the amendment
        // std::overflow_error propagates exactly as before.
        let max = iou(9_999_999_999_999_999, 80);
        assert!(sum_sorted(&[max.clone(), max.clone()], &max.zeroed(), true).is_none());
        assert!(protocol::checked_step_add(&max, &max, true).is_none());
        let payload = basics::contract::try_catch(|| {
            sum_sorted(&[max.clone(), max.clone()], &max.zeroed(), false)
        })
        .expect_err("pre-amendment IOU overflow must still throw");
        assert!(basics::contract::exception_kind(payload.as_ref()).is_overflow());
        // A representable issued sum is unchanged by the flag.
        let small = iou(1_000_000_000_000_000, -15);
        assert_eq!(
            protocol::checked_step_add(&small, &small, true),
            protocol::checked_step_add(&small, &small, false)
        );
    }

    #[test]
    fn sorted_pass_accumulation_preserves_iou_dust() {
        let large = iou(1_000_000_000_000_000, -15);
        let dust = iou(6_000_000_000_000_000, -31);

        // Processing-order accumulation rounds each dust pass separately.
        let processing_order = large.clone() + dust.clone() + dust.clone();

        // rippled's flat_multiset adds both dust passes before the large pass.
        let mut passes = Vec::new();
        insert_sorted(&mut passes, large.clone());
        insert_sorted(&mut passes, dust.clone());
        insert_sorted(&mut passes, dust);
        let canonical = sum_sorted(&passes, &large.zeroed(), true).expect("no overflow");

        assert_eq!(processing_order, iou(1_000_000_000_000_002, -15));
        assert_eq!(canonical, iou(1_000_000_000_000_001, -15));
    }

    #[test]
    fn sorted_pass_totals_are_independent_of_liquidity_order() {
        let amounts = [
            iou(1_000_000_000_000_000, -15),
            iou(6_000_000_000_000_000, -31),
            iou(6_000_000_000_000_000, -31),
        ];
        let mut forward = Vec::new();
        let mut reverse = Vec::new();
        for amount in amounts.iter().cloned() {
            insert_sorted(&mut forward, amount);
        }
        for amount in amounts.iter().rev().cloned() {
            insert_sorted(&mut reverse, amount);
        }

        assert_eq!(forward, reverse);
        assert_eq!(
            sum_sorted(&forward, &amounts[0].zeroed(), true).expect("no overflow"),
            sum_sorted(&reverse, &amounts[0].zeroed(), true).expect("no overflow")
        );
    }

    #[test]
    fn sell_fill_or_kill_completes_when_all_input_is_consumed() {
        let delivered = STAmount::from_xrp_amount(XRPAmount::from_drops(50));
        let unlimited = STAmount::from_xrp_amount(XRPAmount::from_drops(100));
        let zero_in = STAmount::from_xrp_amount(XRPAmount::new());
        let remaining_in = STAmount::from_xrp_amount(XRPAmount::from_drops(1));
        let negative_rounding_dust = STAmount::from_xrp_amount(XRPAmount::from_drops(-1));

        assert_eq!(
            incomplete_offer_crossing_result(
                &delivered,
                &unlimited,
                false,
                OfferCrossing::Sell,
                Some(&zero_in),
            ),
            None
        );
        assert_eq!(
            incomplete_offer_crossing_result(
                &delivered,
                &unlimited,
                false,
                OfferCrossing::Sell,
                Some(&remaining_in),
            ),
            Some(Ter::TEC_PATH_PARTIAL)
        );
        assert_eq!(
            incomplete_offer_crossing_result(
                &delivered,
                &unlimited,
                false,
                OfferCrossing::Sell,
                Some(&negative_rounding_dust),
            ),
            Some(Ter::TEC_PATH_PARTIAL),
            "StrandFlow.h requires remainingIn to equal zero exactly"
        );
    }

    #[test]
    fn buy_fill_or_kill_requires_full_output() {
        // rippled #7366 retired fixFillOrKill: a buy FillOrKill is judged on
        // full output, never on input exhaustion.
        let delivered = STAmount::from_xrp_amount(XRPAmount::from_drops(50));
        let requested = STAmount::from_xrp_amount(XRPAmount::from_drops(100));
        let zero_in = STAmount::from_xrp_amount(XRPAmount::new());

        assert_eq!(
            incomplete_offer_crossing_result(
                &delivered,
                &requested,
                false,
                OfferCrossing::Yes,
                Some(&zero_in),
            ),
            Some(Ter::TEC_PATH_PARTIAL)
        );
    }

    #[test]
    fn amm_context_quality_mode_tracks_active_strands_before_estimation() {
        let context = AmmContext::new(AccountID::from_array([0x31; 20]), true);
        assert!(context.multi_path());

        let active = [2usize, 5usize];
        context.set_multi_path(active.len() > 1);
        let candidates = activate_candidates(active.to_vec(), |_| {
            assert!(context.multi_path());
            Ok(Some(quality(1, 1)))
        })
        .expect("quality estimation succeeds");
        assert_eq!(candidates.len(), 2);

        // A later pass with one surviving strand flips the mode before that
        // pass's quality callback, matching rippled's per-pass update.
        context.set_multi_path(false);
        let candidates = activate_candidates(vec![5], |_| {
            assert!(!context.multi_path());
            Ok(Some(quality(1, 1)))
        })
        .expect("quality estimation succeeds");
        assert_eq!(candidates.len(), 1);
    }

    #[test]
    fn single_active_strand_bypasses_quality_estimation_before_cleanup() {
        assert!(!quality_estimation_required(1));
        assert!(quality_estimation_required(2));
        let candidates = activate_candidates(vec![7], |_| {
            panic!("single-strand activation must not estimate/prune before cleanup")
        })
        .expect("single-strand activation bypasses estimation");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].0, 7);
    }

    #[test]
    fn quality_estimation_distinguishes_absent_liquidity_from_storage_failure() {
        let absent = activate_candidates(vec![1, 2], |_| Ok(None))
            .expect("absent liquidity is not a storage error");
        assert!(absent.is_empty());

        let failure = activate_candidates(vec![1, 2], |_| {
            Err(ViewError::Conversion("fault-injected quality read".into()))
        });
        assert!(matches!(failure, Err(ViewError::Conversion(_))));
    }
}
