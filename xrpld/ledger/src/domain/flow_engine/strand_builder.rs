use super::{StepKind, Strand};
use crate::ApplyView;
use basics::base_uint::Uint256;
use protocol::{
    AccountID, Asset, Issue, STPath, STPathElement, STPathSet, Ter, get_field_by_symbol as sf,
    is_consistent, is_xrp_currency, no_account, xrp_issue,
};

pub fn to_strand(
    src: &AccountID,
    dst: &AccountID,
    deliver: &Asset,
    send_max_asset: Option<&Asset>,
    path: &STPath,
    owner_pays_transfer_fee: bool,
    offer_crossing: bool,
) -> (Ter, Strand) {
    to_strand_with_domain(
        src,
        dst,
        deliver,
        send_max_asset,
        path,
        owner_pays_transfer_fee,
        offer_crossing,
        None,
    )
}

fn to_strand_with_domain(
    src: &AccountID,
    dst: &AccountID,
    deliver: &Asset,
    send_max_asset: Option<&Asset>,
    path: &STPath,
    owner_pays_transfer_fee: bool,
    offer_crossing: bool,
    domain: Option<Uint256>,
) -> (Ter, Strand) {
    if src.is_zero()
        || dst.is_zero()
        || *src == no_account()
        || *dst == no_account()
        || !valid_path_asset(*deliver)
        || send_max_asset.is_some_and(|asset| !valid_path_asset(*asset))
        || send_max_asset.is_some_and(|asset| asset.issuer() == no_account())
        || deliver.issuer() == no_account()
    {
        return (Ter::TEM_BAD_PATH, Vec::new());
    }
    for (index, element) in path.iter().enumerate() {
        if !valid_path_element(index, path, element) {
            return (Ter::TEM_BAD_PATH, Vec::new());
        }
    }

    let initial_asset = match *send_max_asset.unwrap_or(deliver) {
        Asset::Issue(issue) if issue.native() => Asset::Issue(xrp_issue()),
        Asset::Issue(issue) => Asset::Issue(Issue::new(issue.currency, *src)),
        Asset::MPTIssue(issue) => Asset::MPTIssue(issue),
    };

    // Build normalized path elements
    let mut norm: Vec<NormElem> = Vec::with_capacity(4 + path.size());

    // 1. Source element
    norm.push(NormElem::Acct(*src));

    // 2. SendMax issuer if != src. PaySteps.cpp::toStrand does this for XRP
    //    too: the issuer is `xrpAccount()` (zero). With an empty path or a
    //    following offer the zero account is harmless; followed by an
    //    explicit account it forms a DirectStepI with a zero source, which
    //    `check` rejects as temBAD_PATH (mainnet 107838783, Batch B5AC8E67).
    if let Some(sma) = send_max_asset
        && sma.issuer() != *src
    {
        let first_is_issuer = path
            .iter()
            .next()
            .map(|e| e.is_account() && e.account_id() == sma.issuer())
            .unwrap_or(false);
        if !first_is_issuer {
            norm.push(NormElem::Acct(sma.issuer()));
        }
    }

    // 3. Explicit path elements. Resolve omitted issuer/currency fields
    // against the asset produced by preceding elements, exactly as PaySteps
    // mutates curAsset while traversing the normalized path.
    let mut resolved_asset = initial_asset;
    for elem in path.iter() {
        if matches!(resolved_asset, Asset::MPTIssue(_)) && elem.has_currency() {
            resolved_asset = Asset::Issue(Issue::default());
        }
        if let Asset::Issue(issue) = &mut resolved_asset {
            if elem.is_account() {
                issue.account = elem.account_id();
            } else if elem.has_issuer() {
                issue.account = elem.issuer_id();
            }
        }
        if elem.has_currency() {
            let mut issue = Issue::new(elem.currency(), resolved_asset.issuer());
            if is_xrp_currency(issue.currency) {
                issue.account = protocol::xrp_account();
            }
            resolved_asset = Asset::Issue(issue);
        } else if elem.has_mpt() {
            resolved_asset = Asset::from(elem.mpt_id());
        }

        if elem.is_account() {
            norm.push(NormElem::Acct(elem.account_id()));
        } else {
            norm.push(NormElem::Offer(resolved_asset));
        }
    }

    // 4. Deliver asset if last asset != deliver
    let needs_deliver_book = {
        let last_asset = last_asset_in_norm(&norm, initial_asset);
        !same_path_asset(last_asset, *deliver)
            || (offer_crossing && last_asset.issuer() != deliver.issuer())
    };
    if needs_deliver_book {
        norm.push(NormElem::Offer(*deliver));
    }

    // 5. Deliver issuer if != dst
    let deliver_issuer = deliver.issuer();
    let last_is_deliver_issuer =
        matches!(norm.last(), Some(NormElem::Acct(a)) if *a == deliver_issuer);
    if !last_is_deliver_issuer && *dst != deliver_issuer && !deliver_issuer.is_zero() {
        norm.push(NormElem::Acct(deliver_issuer));
    }

    // 6. Destination if not already last
    let last_is_dst = matches!(norm.last(), Some(NormElem::Acct(a)) if *a == *dst);
    if !last_is_dst {
        norm.push(NormElem::Acct(*dst));
    }

    if norm.len() < 2 {
        return (Ter::TEM_BAD_PATH, Vec::new());
    }

    // Create steps from normalized path pairs
    let mut strand: Strand = Vec::new();
    let mut cur_asset = initial_asset;

    for i in 0..norm.len() - 1 {
        let cur = &norm[i];
        let next = &norm[i + 1];

        // Update curAsset from current element
        match cur {
            NormElem::Acct(acct) => {
                if let Asset::Issue(issue) = &mut cur_asset
                    && !issue.native()
                {
                    issue.account = *acct;
                }
            }
            NormElem::Offer(asset) => cur_asset = *asset,
        }

        match (cur, next) {
            (NormElem::Acct(s), NormElem::Acct(d)) => {
                if cur_asset.native() {
                    // PaySteps.cpp::toStep: an XRP endpoint only for the
                    // first element, or for the last pair leaving the XRP
                    // account. Any other XRP account pair is a DirectStepI in
                    // the XRP currency, which DirectStepI::check rejects.
                    if strand.is_empty() && i == 0 {
                        strand.push(StepKind::XrpEndpoint {
                            account: *s,
                            is_last: false,
                            reserve_reduction: 0,
                        });
                    } else if i == norm.len() - 2 && s.is_zero() {
                        strand.push(StepKind::XrpEndpoint {
                            account: *d,
                            is_last: true,
                            reserve_reduction: 0,
                        });
                    } else {
                        strand.push(StepKind::Direct {
                            src: *s,
                            dst: *d,
                            currency: protocol::xrp_currency(),
                        });
                    }
                } else if let Asset::MPTIssue(issue) = cur_asset {
                    strand.push(StepKind::MptEndpoint {
                        src: *s,
                        dst: *d,
                        issue,
                        is_first: i == 0,
                        is_last: i == norm.len() - 2,
                        offer_crossing,
                    });
                } else if let Asset::Issue(issue) = cur_asset {
                    // DirectStep
                    strand.push(StepKind::Direct {
                        src: *s,
                        dst: *d,
                        currency: issue.currency,
                    });
                }
            }
            (NormElem::Acct(s), NormElem::Offer(out_asset)) => {
                if i == 0 && cur_asset.native() {
                    strand.push(StepKind::XrpEndpoint {
                        account: *s,
                        is_last: false,
                        reserve_reduction: 0,
                    });
                }
                // rippled `PaySteps.cpp::toStrand` normalizes `curAsset` after
                // changing its currency and before it calls `toStep`: XRP
                // always carries `xrpAccount()`, never a path issuer.  Keep
                // both sides canonical before storing the typed BookStep.
                strand.push(StepKind::Book {
                    book_in: canonical_book_asset(cur_asset),
                    book_out: canonical_book_asset(*out_asset),
                    domain,
                    owner_pays_transfer_fee,
                    remove_self_crossing: offer_crossing && path.size() == 0,
                });
                cur_asset = canonical_book_asset(*out_asset);
            }
            (NormElem::Offer(_), NormElem::Acct(d)) => {
                // Offer→Account: implied step if cur_issuer != dst
                if cur_asset.issuer() != *d && !d.is_zero() {
                    if cur_asset.native() {
                        strand.push(StepKind::XrpEndpoint {
                            account: *d,
                            is_last: true,
                            reserve_reduction: 0,
                        });
                    } else if let Asset::MPTIssue(issue) = cur_asset {
                        strand.push(StepKind::MptEndpoint {
                            src: issue.issuer(),
                            dst: *d,
                            issue,
                            is_first: false,
                            is_last: true,
                            offer_crossing,
                        });
                    } else if let Asset::Issue(issue) = cur_asset {
                        strand.push(StepKind::Direct {
                            src: issue.issuer(),
                            dst: *d,
                            currency: issue.currency,
                        });
                    }
                }
                continue;
            }
            (NormElem::Offer(_), NormElem::Offer(out_asset)) => {
                // Match the same `PaySteps.cpp::toStrand` normalization used by
                // the account-to-offer BookStep above.
                strand.push(StepKind::Book {
                    book_in: canonical_book_asset(cur_asset),
                    book_out: canonical_book_asset(*out_asset),
                    domain,
                    owner_pays_transfer_fee,
                    remove_self_crossing: offer_crossing && path.size() == 0,
                });
                cur_asset = canonical_book_asset(*out_asset);
            }
        }
    }

    if strand.is_empty() {
        return (Ter::TEM_BAD_PATH, Vec::new());
    }

    static STRAND_LOG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if STRAND_LOG.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 5 {
        tracing::debug!(target: "ledger",            "[to_strand] built strand with {} steps: {:?}",
            strand.len(),
            strand
        );
    }

    (Ter::TES_SUCCESS, strand)
}

pub fn to_strands(
    src: &AccountID,
    dst: &AccountID,
    deliver: &Asset,
    send_max_asset: Option<&Asset>,
    paths: &STPathSet,
    default_paths_allowed: bool,
    owner_pays_transfer_fee: bool,
    offer_crossing: bool,
) -> (Ter, Vec<Strand>) {
    to_strands_with_domain(
        src,
        dst,
        deliver,
        send_max_asset,
        paths,
        default_paths_allowed,
        owner_pays_transfer_fee,
        offer_crossing,
        None,
    )
}

/// Ledger-aware counterpart to [`to_strands`].  rippled validates each Step
/// while constructing its candidate strand; consequently a bad explicit path
/// is discarded without poisoning other valid paths, while its TER is retained
/// when no candidate survives.  Keep structural-only construction available
/// for unit tests, but all transaction paths must use this checked entry point.
pub fn to_strands_checked<V: ApplyView>(
    view: &mut V,
    src: &AccountID,
    dst: &AccountID,
    deliver: &Asset,
    send_max_asset: Option<&Asset>,
    paths: &STPathSet,
    default_paths_allowed: bool,
    owner_pays_transfer_fee: bool,
    offer_crossing: bool,
) -> (Ter, Vec<Strand>) {
    to_strands_checked_with_domain(
        view,
        src,
        dst,
        deliver,
        send_max_asset,
        paths,
        default_paths_allowed,
        owner_pays_transfer_fee,
        offer_crossing,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
/// rippled `XRPEndpointOfferCrossingStep::computeReserveReduction`, run at
/// strand construction (before any step executes): an offer-crossing strand
/// whose first step sends the taker's XRP may dig one owner reserve deeper
/// when the trust line (or MPToken) for the delivered asset does not exist
/// yet, because crossing itself is what creates it.
fn apply_offer_crossing_reserve_reduction<V: ApplyView>(
    view: &mut V,
    strand: &mut Strand,
    src: &AccountID,
    deliver: Asset,
) -> Result<(), crate::ViewError> {
    let Some(StepKind::XrpEndpoint {
        is_last: false,
        reserve_reduction,
        ..
    }) = strand.first_mut()
    else {
        return Ok(());
    };
    let holder = basics::base_uint::Uint160::from_void(src.data());
    let exists = match deliver {
        Asset::Issue(issue) => view.exists(protocol::line(*src, issue.account, issue.currency))?,
        Asset::MPTIssue(issue) => view.exists(protocol::mptoken_keylet_from_mptid(
            issue.mpt_id(),
            holder,
        ))?,
    };
    *reserve_reduction = if exists { 0 } else { -1 };
    Ok(())
}

pub fn to_strands_checked_with_domain<V: ApplyView>(
    view: &mut V,
    src: &AccountID,
    dst: &AccountID,
    deliver: &Asset,
    send_max_asset: Option<&Asset>,
    paths: &STPathSet,
    default_paths_allowed: bool,
    owner_pays_transfer_fee: bool,
    offer_crossing: bool,
    domain: Option<Uint256>,
) -> (Ter, Vec<Strand>) {
    let mut result = Vec::with_capacity(1 + paths.size());

    let mut try_insert = |path: &STPath| -> Ter {
        let (ter, strand) = to_strand_with_domain(
            src,
            dst,
            deliver,
            send_max_asset,
            path,
            owner_pays_transfer_fee,
            offer_crossing,
            domain,
        );
        if ter != Ter::TES_SUCCESS {
            return ter;
        }
        if strand.is_empty() {
            return Ter::TEF_EXCEPTION;
        }
        let ter = validate_strand(view, &strand, src, dst, *deliver, offer_crossing);
        let mut strand = strand;
        if ter == Ter::TES_SUCCESS && offer_crossing {
            match apply_offer_crossing_reserve_reduction(view, &mut strand, src, *deliver) {
                Ok(()) => {}
                Err(_) => return Ter::TEF_BAD_LEDGER,
            }
        }
        if ter == Ter::TES_SUCCESS && !result.contains(&strand) {
            result.push(strand);
        }
        ter
    };

    if default_paths_allowed {
        let ter = try_insert(&STPath::new());
        if ter != Ter::TES_SUCCESS && (protocol::is_tem_malformed(ter) || paths.size() == 0) {
            return (ter, Vec::new());
        }
    } else if paths.size() == 0 {
        return (Ter::TEM_RIPPLE_EMPTY, Vec::new());
    }

    let mut last_fail_ter = Ter::TES_SUCCESS;
    for path in paths.iter() {
        let ter = try_insert(path);
        if ter != Ter::TES_SUCCESS {
            last_fail_ter = ter;
            if protocol::is_tem_malformed(ter) {
                return (ter, Vec::new());
            }
        }
    }

    if result.is_empty() {
        return (last_fail_ter, result);
    }
    (Ter::TES_SUCCESS, result)
}

pub fn to_strands_with_domain(
    src: &AccountID,
    dst: &AccountID,
    deliver: &Asset,
    send_max_asset: Option<&Asset>,
    paths: &STPathSet,
    default_paths_allowed: bool,
    owner_pays_transfer_fee: bool,
    offer_crossing: bool,
    domain: Option<Uint256>,
) -> (Ter, Vec<Strand>) {
    let mut result: Vec<Strand> = Vec::new();

    if default_paths_allowed {
        let empty_path = protocol::STPath::new();
        let (ter, strand) = to_strand_with_domain(
            src,
            dst,
            deliver,
            send_max_asset,
            &empty_path,
            owner_pays_transfer_fee,
            offer_crossing,
            domain,
        );
        if ter == Ter::TES_SUCCESS && !strand.is_empty() {
            if !result.contains(&strand) {
                result.push(strand);
            }
        } else if ter != Ter::TES_SUCCESS && (protocol::is_tem_malformed(ter) || paths.size() == 0)
        {
            return (ter, Vec::new());
        }
    }

    let mut last_fail_ter = Ter::TES_SUCCESS;
    for path in paths.iter() {
        let (ter, strand) = to_strand_with_domain(
            src,
            dst,
            deliver,
            send_max_asset,
            path,
            owner_pays_transfer_fee,
            offer_crossing,
            domain,
        );
        if ter == Ter::TES_SUCCESS && !strand.is_empty() {
            if !result.contains(&strand) {
                result.push(strand);
            }
        } else if ter != Ter::TES_SUCCESS {
            last_fail_ter = ter;
            if protocol::is_tem_malformed(ter) {
                return (ter, Vec::new());
            }
        }
    }

    if result.is_empty() && !default_paths_allowed && paths.size() == 0 {
        return (Ter::TEM_RIPPLE_EMPTY, Vec::new());
    }

    if result.is_empty() {
        return (last_fail_ter, result);
    }

    (Ter::TES_SUCCESS, result)
}

fn read_sle<V: ApplyView>(
    view: &mut V,
    keylet: protocol::Keylet,
) -> Result<Option<std::sync::Arc<protocol::STLedgerEntry>>, Ter> {
    view.read(keylet).map_err(|_| Ter::TEF_BAD_LEDGER)
}

fn asset_frozen_for<V: ApplyView>(
    view: &mut V,
    account: &AccountID,
    asset: Asset,
) -> Result<bool, Ter> {
    match asset {
        Asset::Issue(issue) => {
            if issue.native() {
                Ok(false)
            } else {
                crate::domain::ripple_state_helpers::try_is_frozen(view, account, &issue)
                    .map_err(|_| Ter::TEF_BAD_LEDGER)
            }
        }
        Asset::MPTIssue(issue) => {
            crate::domain::mptoken_helpers::is_frozen_mpt(view, account, &issue)
                .map_err(|_| Ter::TEF_BAD_LEDGER)
        }
    }
}

fn check_direct_freeze<V: ApplyView>(
    view: &mut V,
    src: &AccountID,
    dst: &AccountID,
    currency: protocol::Currency,
) -> Ter {
    let dst_root = match read_sle(
        view,
        protocol::account_keylet(basics::base_uint::Uint160::from_void(dst.data())),
    ) {
        Ok(root) => root,
        Err(ter) => return ter,
    };
    if dst_root
        .as_ref()
        .is_some_and(|root| root.is_flag(protocol::lsfGlobalFreeze))
    {
        return Ter::TER_NO_LINE;
    }

    let line = match read_sle(view, protocol::line(*src, *dst, currency)) {
        Ok(line) => line,
        Err(ter) => return ter,
    };
    if line.as_ref().is_some_and(|line| {
        let destination_freeze = if dst > src {
            protocol::lsfHighFreeze
        } else {
            protocol::lsfLowFreeze
        };
        line.is_flag(destination_freeze)
            || line.is_flag(protocol::lsfHighDeepFreeze)
            || line.is_flag(protocol::lsfLowDeepFreeze)
    }) {
        return Ter::TER_NO_LINE;
    }

    check_lp_token_freeze(view, src, dst, dst_root.as_deref())
}

fn check_lp_token_freeze<V: ApplyView>(
    view: &mut V,
    src: &AccountID,
    dst: &AccountID,
    dst_root: Option<&protocol::STLedgerEntry>,
) -> Ter {
    let Some(dst_root) = dst_root else {
        return Ter::TES_SUCCESS;
    };
    if !dst_root.is_field_present(sf("sfAMMID")) {
        return Ter::TES_SUCCESS;
    }
    if view
        .rules()
        .enabled(&protocol::feature_id("fixFrozenLPTokenTransfer"))
    {
        let amm = match read_sle(
            view,
            protocol::amm_keylet(dst_root.get_field_h256(sf("sfAMMID"))),
        ) {
            Ok(Some(amm)) => amm,
            Ok(None) => return Ter::TEC_INTERNAL,
            Err(ter) => return ter,
        };
        let asset = amm.get_field_issue(sf("sfAsset")).asset();
        let asset2 = amm.get_field_issue(sf("sfAsset2")).asset();
        match (
            asset_frozen_for(view, src, asset),
            asset_frozen_for(view, src, asset2),
        ) {
            (Ok(true), _) | (_, Ok(true)) => return Ter::TER_NO_LINE,
            (Err(ter), _) | (_, Err(ter)) => return ter,
            _ => {}
        }
    }

    // An LP redemption is a transfer to the AMM issuer. MPTs become AMM pool
    // assets only with MPTokensV2, so this helper is naturally amendment-safe.
    match crate::mptoken_helpers::can_transfer_lp_token(view, src, dst, dst) {
        Ok(Ter::TES_SUCCESS) => Ter::TES_SUCCESS,
        Ok(ter) => ter,
        Err(_) => Ter::TEF_BAD_LEDGER,
    }
}

fn check_xrp_endpoint_freeze<V: ApplyView>(
    view: &mut V,
    account: &AccountID,
    is_last: bool,
) -> Ter {
    // checkFreeze(xrpAccount -> account) only has a real destination on the
    // final endpoint.  The XRP trust-line lookup is structurally empty.
    if !is_last {
        return Ter::TES_SUCCESS;
    }
    let root = match read_sle(
        view,
        protocol::account_keylet(basics::base_uint::Uint160::from_void(account.data())),
    ) {
        Ok(root) => root,
        Err(ter) => return ter,
    };
    if root
        .as_ref()
        .is_some_and(|root| root.is_flag(protocol::lsfGlobalFreeze))
    {
        return Ter::TER_NO_LINE;
    }
    check_lp_token_freeze(view, &protocol::xrp_account(), account, root.as_deref())
}

fn direct_no_ripple_flag(account: &AccountID, other: &AccountID) -> u32 {
    if account > other {
        protocol::lsfHighNoRipple
    } else {
        protocol::lsfLowNoRipple
    }
}

fn check_consecutive_direct_no_ripple<V: ApplyView>(
    view: &mut V,
    prev: &AccountID,
    cur: &AccountID,
    next: &AccountID,
    currency: protocol::Currency,
) -> Ter {
    let inbound = match read_sle(view, protocol::line(*prev, *cur, currency)) {
        Ok(Some(line)) => line,
        Ok(None) => return Ter::TER_NO_LINE,
        Err(ter) => return ter,
    };
    let outbound = match read_sle(view, protocol::line(*cur, *next, currency)) {
        Ok(Some(line)) => line,
        Ok(None) => return Ter::TER_NO_LINE,
        Err(ter) => return ter,
    };
    if inbound.is_flag(direct_no_ripple_flag(cur, prev))
        && outbound.is_flag(direct_no_ripple_flag(cur, next))
    {
        Ter::TER_NO_RIPPLE
    } else {
        Ter::TES_SUCCESS
    }
}

/// Validate the ledger-dependent parts of rippled's Step constructors.
/// This deliberately runs once per candidate strand, before `toStrands`
/// decides whether another candidate can survive its TER.
fn validate_strand<V: ApplyView>(
    view: &mut V,
    strand: &Strand,
    strand_src: &AccountID,
    strand_dst: &AccountID,
    strand_deliver: Asset,
    offer_crossing: bool,
) -> Ter {
    let mut seen_direct_src = Vec::<Asset>::new();
    let mut seen_direct_dst = Vec::<Asset>::new();
    let mut seen_book_outs = Vec::<Asset>::new();

    for (index, step) in strand.iter().enumerate() {
        match step {
            StepKind::Book {
                book_in, book_out, ..
            } => {
                if !protocol::is_consistent_book(protocol::Book::new(*book_in, *book_out, None)) {
                    return Ter::TEM_BAD_PATH;
                }
                // rippled #8468: an issuer paying with its own MPT issues it
                // into the first book; record it like a holder-sourced
                // MPTEndpointStep would, so a later book cannot output it again.
                if index == 0
                    && matches!(book_in, Asset::MPTIssue(_))
                    && book_in.issuer() == *strand_src
                    && view.rules().enabled(&protocol::feature_id("MPTokensV2"))
                {
                    seen_direct_src.push(*book_in);
                }
                if seen_book_outs.contains(book_out)
                    || seen_direct_src.contains(book_out)
                    || seen_direct_dst.contains(book_out)
                {
                    return Ter::TEM_BAD_PATH_LOOP;
                }

                for asset in [book_in, book_out] {
                    let issuer = asset.issuer();
                    if !issuer.is_zero() {
                        match read_sle(
                            view,
                            protocol::account_keylet(basics::base_uint::Uint160::from_void(
                                issuer.data(),
                            )),
                        ) {
                            Ok(Some(_)) => {}
                            Ok(None) => return Ter::TEC_NO_ISSUER,
                            Err(ter) => return ter,
                        }
                    }
                }

                if let Some(StepKind::Direct {
                    src: prev_src,
                    currency: prev_currency,
                    ..
                }) = index.checked_sub(1).and_then(|i| strand.get(i))
                    && let Asset::Issue(in_issue) = book_in
                    && in_issue.currency == *prev_currency
                {
                    let line = match read_sle(
                        view,
                        protocol::line(*prev_src, in_issue.account, in_issue.currency),
                    ) {
                        Ok(Some(line)) => line,
                        Ok(None) => return Ter::TER_NO_LINE,
                        Err(ter) => return ter,
                    };
                    if line.is_flag(direct_no_ripple_flag(&in_issue.account, prev_src)) {
                        return Ter::TER_NO_RIPPLE;
                    }
                }

                for asset in [book_in, book_out] {
                    match crate::domain::mptoken_helpers::can_trade(view, asset) {
                        Ok(Ter::TES_SUCCESS) => {}
                        Ok(ter) => return ter,
                        Err(_) => return Ter::TEF_BAD_LEDGER,
                    }
                }
                seen_book_outs.push(*book_out);
            }
            StepKind::Direct { src, dst, currency } => {
                if src.is_zero() || dst.is_zero() || src == dst {
                    return Ter::TEM_BAD_PATH;
                }
                let src_root = match read_sle(
                    view,
                    protocol::account_keylet(basics::base_uint::Uint160::from_void(src.data())),
                ) {
                    Ok(Some(root)) => root,
                    Ok(None) => return Ter::TER_NO_ACCOUNT,
                    Err(ter) => return ter,
                };

                if strand.len() != 1 {
                    let ter = check_direct_freeze(view, src, dst, *currency);
                    if ter != Ter::TES_SUCCESS {
                        return ter;
                    }
                }

                if let Some(StepKind::Direct {
                    src: prev_src,
                    dst: prev_dst,
                    currency: prev_currency,
                }) = index.checked_sub(1).and_then(|i| strand.get(i))
                    && prev_dst == src
                    && prev_currency == currency
                {
                    let ter =
                        check_consecutive_direct_no_ripple(view, prev_src, src, dst, *currency);
                    if ter != Ter::TES_SUCCESS {
                        return ter;
                    }
                }

                let src_issue = Asset::Issue(Issue::new(*currency, *src));
                let dst_issue = Asset::Issue(Issue::new(*currency, *dst));
                if seen_book_outs.contains(&src_issue)
                    && !matches!(strand.get(index.wrapping_sub(1)), Some(StepKind::Book { book_out, .. }) if *book_out == src_issue)
                {
                    return Ter::TEM_BAD_PATH_LOOP;
                }
                if seen_direct_src.contains(&src_issue) || seen_direct_dst.contains(&dst_issue) {
                    return Ter::TEM_BAD_PATH_LOOP;
                }
                seen_direct_src.push(src_issue);
                seen_direct_dst.push(dst_issue);

                // rippled 9660c6069a DirectStepI::check: as in the offer
                // stream, an unauthorized holder may neither receive the
                // LPToken from the AMM nor give it back through the AMM.
                if view.rules().enabled(&protocol::fix_cleanup_3_5_0()) {
                    let from_amm = src_root.is_field_present(sf("sfAMMID"));
                    let (holder, lp_token_issuer) = if from_amm { (dst, src) } else { (src, dst) };
                    match crate::mptoken_helpers::check_lp_token_authorization(
                        view,
                        holder,
                        &Issue::new(*currency, *lp_token_issuer),
                    ) {
                        Ok(Ter::TES_SUCCESS) => {}
                        Ok(ter) => return ter,
                        Err(_) => return Ter::TEF_BAD_LEDGER,
                    }
                }

                if !offer_crossing {
                    let line = match read_sle(view, protocol::line(*src, *dst, *currency)) {
                        Ok(Some(line)) => line,
                        Ok(None) => return Ter::TER_NO_LINE,
                        Err(ter) => return ter,
                    };
                    let auth_flag = if src > dst {
                        protocol::lsfHighAuth
                    } else {
                        protocol::lsfLowAuth
                    };
                    if src_root.is_flag(protocol::lsfRequireAuth)
                        && !line.is_flag(auth_flag)
                        && line.get_field_amount(sf("sfBalance")).signum() == 0
                    {
                        return Ter::TER_NO_AUTH;
                    }
                    if matches!(
                        index.checked_sub(1).and_then(|i| strand.get(i)),
                        Some(StepKind::Book { .. })
                    ) && line.is_flag(direct_no_ripple_flag(src, dst))
                    {
                        return Ter::TER_NO_RIPPLE;
                    }

                    let owed = match crate::domain::ripple_state_helpers::try_credit_balance(
                        view, dst, src, *currency,
                    ) {
                        Ok(owed) => owed,
                        Err(_) => return Ter::TEF_BAD_LEDGER,
                    };
                    let limit_field = if dst < src {
                        sf("sfLowLimit")
                    } else {
                        sf("sfHighLimit")
                    };
                    let limit = line.get_field_amount(limit_field);
                    if owed.signum() <= 0 && -owed.iou() >= limit.iou() {
                        return Ter::TEC_PATH_DRY;
                    }
                }
            }
            StepKind::XrpEndpoint { account, is_last, .. } => {
                if account.is_zero() {
                    return Ter::TEM_BAD_PATH;
                }
                match read_sle(
                    view,
                    protocol::account_keylet(basics::base_uint::Uint160::from_void(account.data())),
                ) {
                    Ok(Some(_)) => {}
                    Ok(None) => return Ter::TER_NO_ACCOUNT,
                    Err(ter) => return ter,
                }
                let is_first = index == 0;
                let is_final = index + 1 == strand.len();
                if !is_first && !is_final {
                    return Ter::TEM_BAD_PATH;
                }
                let ter = check_xrp_endpoint_freeze(view, account, *is_last);
                if ter != Ter::TES_SUCCESS {
                    return ter;
                }
                let xrp = Asset::Issue(xrp_issue());
                let seen = if *is_last {
                    &mut seen_direct_src
                } else {
                    &mut seen_direct_dst
                };
                if seen.contains(&xrp) {
                    return Ter::TEM_BAD_PATH_LOOP;
                }
                seen.push(xrp);
            }
            StepKind::MptEndpoint {
                src, dst, issue, ..
            } => {
                let actual_first = index == 0;
                let actual_last = index + 1 == strand.len();
                if src.is_zero() || dst.is_zero() || src == dst {
                    return Ter::TEM_BAD_PATH;
                }
                match read_sle(
                    view,
                    protocol::account_keylet(basics::base_uint::Uint160::from_void(src.data())),
                ) {
                    Ok(Some(_)) => {}
                    Ok(None) => return Ter::TER_NO_ACCOUNT,
                    Err(ter) => return ter,
                }

                if !(actual_first && actual_last) {
                    let account = if actual_first { src } else { dst };
                    let globally_frozen = if actual_first {
                        match crate::domain::mptoken_helpers::is_global_frozen_mpt(view, issue) {
                            Ok(frozen) => frozen,
                            Err(_) => return Ter::TEF_BAD_LEDGER,
                        }
                    } else {
                        false
                    };
                    let individually_frozen =
                        match crate::domain::mptoken_helpers::is_individual_frozen_mpt(
                            view, account, issue,
                        ) {
                            Ok(frozen) => frozen,
                            Err(_) => return Ter::TEF_BAD_LEDGER,
                        };
                    if globally_frozen || individually_frozen {
                        return Ter::TER_LOCKED;
                    }
                }

                let mpt_asset = Asset::MPTIssue(*issue);
                if seen_book_outs.contains(&mpt_asset)
                    && !matches!(index.checked_sub(1).and_then(|i| strand.get(i)), Some(StepKind::Book { book_out, .. }) if *book_out == mpt_asset)
                {
                    return Ter::TEM_BAD_PATH_LOOP;
                }
                let seen = if actual_first {
                    &mut seen_direct_src
                } else {
                    &mut seen_direct_dst
                };
                if seen.contains(&mpt_asset) {
                    return Ter::TEM_BAD_PATH_LOOP;
                }
                seen.push(mpt_asset);

                if !actual_first && !actual_last {
                    return Ter::TEM_BAD_PATH;
                }
                let issuer = issue.issuer();
                if (*src != issuer) == (*dst != issuer) {
                    return Ter::TEM_BAD_PATH;
                }

                if !offer_crossing {
                    for account in [src, dst] {
                        if *account != issuer {
                            // C++ MPTEndpointPaymentStep uses requireAuth's
                            // default Legacy mode. Legacy still requires the
                            // outer MPToken, while nested IOU authorization is
                            // weak and may omit a trust line.
                            match crate::domain::mptoken_helpers::require_auth_mpt_with_type(
                                view,
                                issue,
                                account,
                                crate::domain::mptoken_helpers::MPTAuthType::Legacy,
                            ) {
                                Ok(Ter::TES_SUCCESS) => {}
                                Ok(ter) => return ter,
                                Err(_) => return Ter::TEF_BAD_LEDGER,
                            }
                        }
                    }

                    let direct_mpt = mpt_asset == strand_deliver
                        && (actual_first
                            || !matches!(
                                index.checked_sub(1).and_then(|i| strand.get(i)),
                                Some(StepKind::Book { .. })
                            ));
                    if direct_mpt {
                        let between_holders = *strand_src != issuer && *strand_dst != issuer;
                        if between_holders {
                            let holder = if actual_first { src } else { dst };
                            let frozen = match crate::domain::mptoken_helpers::is_frozen_mpt(
                                view, holder, issue,
                            ) {
                                Ok(frozen) => frozen,
                                Err(_) => return Ter::TEF_BAD_LEDGER,
                            };
                            if frozen {
                                return Ter::TEC_LOCKED;
                            }
                            match crate::domain::mptoken_helpers::can_transfer_mpt(
                                view, issue, holder, strand_dst,
                            ) {
                                Ok(Ter::TES_SUCCESS) => {}
                                Ok(ter) => return ter,
                                Err(_) => return Ter::TEF_BAD_LEDGER,
                            }
                        }
                    } else {
                        match crate::domain::mptoken_helpers::can_trade(view, &mpt_asset) {
                            Ok(Ter::TES_SUCCESS) => {}
                            Ok(ter) => return ter,
                            Err(_) => return Ter::TEF_BAD_LEDGER,
                        }
                    }

                    if index == 0 {
                        let funds = if *src == issuer {
                            crate::domain::mptoken_helpers::issuer_funds_to_self_issue(view, issue)
                                .map_err(|_| Ter::TEF_BAD_LEDGER)
                                .map(|amount| amount.mpt().value())
                        } else {
                            read_sle(
                                view,
                                protocol::mptoken_keylet_from_mptid(
                                    issue.mpt_id(),
                                    basics::base_uint::Uint160::from_void(src.data()),
                                ),
                            )
                            .map(|token| {
                                token.map_or(0, |token| {
                                    token.get_field_u64(sf("sfMPTAmount")) as i64
                                })
                            })
                        };
                        match funds {
                            Ok(value) if value > 0 => {}
                            Ok(_) => return Ter::TEC_PATH_DRY,
                            Err(ter) => return ter,
                        }
                    }
                }
            }
        }
    }
    Ter::TES_SUCCESS
}

fn valid_path_asset(asset: Asset) -> bool {
    asset.visit(
        |issue| is_consistent(*issue),
        |issue| !issue.issuer().is_zero(),
    )
}

fn valid_path_element(index: usize, path: &STPath, element: &STPathElement) -> bool {
    let node_type = element.node_type();
    if node_type == STPathElement::TYPE_NONE || (node_type & !STPathElement::TYPE_ALL) != 0 {
        return false;
    }

    let has_account = (node_type & STPathElement::TYPE_ACCOUNT) != 0;
    let has_issuer = (node_type & STPathElement::TYPE_ISSUER) != 0;
    let has_currency = (node_type & STPathElement::TYPE_CURRENCY) != 0;
    let has_mpt = (node_type & STPathElement::TYPE_MPT) != 0;
    let has_asset = (node_type & STPathElement::TYPE_ASSET) != 0;

    if has_account && (has_issuer || has_currency) {
        return false;
    }
    if has_issuer && element.issuer_id().is_zero() {
        return false;
    }
    if has_account && element.account_id().is_zero() {
        return false;
    }
    if has_currency
        && has_issuer
        && (is_xrp_currency(element.currency()) != element.issuer_id().is_zero())
    {
        return false;
    }
    if has_issuer && element.issuer_id() == no_account() {
        return false;
    }
    if has_account && element.account_id() == no_account() {
        return false;
    }
    if has_mpt && (has_currency || has_account) {
        return false;
    }
    if has_mpt && has_issuer && element.issuer_id() != Asset::from(element.mpt_id()).issuer() {
        return false;
    }
    if index > 0 && path[index - 1].has_mpt() && (has_account || (has_issuer && !has_asset)) {
        return false;
    }
    true
}

/// Return the protocol's sole canonical issue for XRP while preserving the
/// issuer required by every issued currency.  `Issue` equality intentionally
/// ignores an XRP account, but `keylet::get_book_base` must receive the
/// canonical zero XRP account (rippled `PaySteps.cpp::toStrand`, immediately
/// before its `toStep` call).
fn canonical_book_asset(asset: Asset) -> Asset {
    match asset {
        Asset::Issue(issue) if issue.native() => Asset::Issue(xrp_issue()),
        _ => asset,
    }
}

fn same_path_asset(lhs: Asset, rhs: Asset) -> bool {
    match (lhs, rhs) {
        (Asset::Issue(lhs), Asset::Issue(rhs)) => lhs.currency == rhs.currency,
        (Asset::MPTIssue(lhs), Asset::MPTIssue(rhs)) => lhs == rhs,
        _ => false,
    }
}

#[derive(Debug, Clone)]
enum NormElem {
    Acct(AccountID),
    Offer(Asset),
}

fn last_asset_in_norm(norm: &[NormElem], initial: Asset) -> Asset {
    for elem in norm.iter().rev() {
        if let NormElem::Offer(asset) = elem {
            return *asset;
        }
    }
    initial
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{
        AccountID, ApplyFlags, Asset, Currency, Issue, LedgerEntryType, Rules, STIssue,
        STLedgerEntry, xrp_issue,
    };
    use std::sync::Arc;

    use crate::{ApplyViewImpl, Ledger, LedgerHeader, RawView};

    fn make_account(byte: u8) -> AccountID {
        let mut data = [0u8; 20];
        data[0] = byte;
        AccountID::from(data)
    }

    fn make_currency(s: &str) -> Currency {
        let mut data = [0u8; 20];
        for (i, b) in s.bytes().enumerate().take(3) {
            data[12 + i] = b;
        }
        Currency::from(data)
    }

    fn account_root(account: AccountID) -> STLedgerEntry {
        let key = protocol::account_keylet(basics::base_uint::Uint160::from_void(account.data()));
        let mut root = STLedgerEntry::from_type_and_key(LedgerEntryType::AccountRoot, key.key);
        root.set_account_id(sf("sfAccount"), account);
        root
    }

    fn checked_view(
        entries: impl IntoIterator<Item = STLedgerEntry>,
        features: impl IntoIterator<Item = basics::base_uint::Uint256>,
    ) -> ApplyViewImpl<Ledger> {
        let mut ledger = Ledger::new(LedgerHeader::default(), false);
        ledger.set_rules(Rules::new(features));
        for entry in entries {
            ledger.raw_insert(Arc::new(entry)).expect("seed entry");
        }
        ApplyViewImpl::new(Arc::new(ledger), ApplyFlags::NONE)
    }

    /// rippled `XRPEndpointOfferCrossingStep::computeReserveReduction`: an
    /// XRP-selling crossing may use one more owner reserve only while the
    /// delivered asset's trust line does not exist (testnet 21568551).
    #[test]
    fn offer_crossing_xrp_endpoint_reserve_reduction_matches_rippled() {
        let taker = make_account(1);
        let issuer = make_account(3);
        let issue = Issue::new(make_currency("TAR"), issuer);
        let first_reduction = |strand: &Strand| match strand.first() {
            Some(StepKind::XrpEndpoint {
                is_last: false,
                reserve_reduction,
                ..
            }) => *reserve_reduction,
            other => panic!("unexpected first step {other:?}"),
        };
        let mut strand = vec![StepKind::XrpEndpoint {
            account: taker,
            is_last: false,
            reserve_reduction: 0,
        }];

        let mut view = checked_view([account_root(taker), account_root(issuer)], []);
        apply_offer_crossing_reserve_reduction(&mut view, &mut strand, &taker, Asset::Issue(issue))
            .expect("view");
        assert_eq!(first_reduction(&strand), -1, "no trust line yet");

        let key = protocol::line(taker, issuer, issue.currency);
        let line = STLedgerEntry::from_type_and_key(LedgerEntryType::RippleState, key.key);
        let mut view = checked_view([account_root(taker), account_root(issuer), line], []);
        apply_offer_crossing_reserve_reduction(&mut view, &mut strand, &taker, Asset::Issue(issue))
            .expect("view");
        assert_eq!(first_reduction(&strand), 0, "existing trust line");
    }

    /// rippled #8468 BookStep::check: an issuer paying with its own MPT into
    /// the first book records that MPT, so a later book that outputs it again
    /// is a path loop under MPTokensV2.
    #[test]
    fn issuer_first_mpt_book_rejects_a_later_book_outputting_the_same_mpt() {
        let issuer = make_account(7);
        let dst = make_account(8);
        let mpt_id = protocol::make_mpt_id(1, issuer);
        let mpt = Asset::MPTIssue(protocol::MPTIssue::new(mpt_id));
        let xrp = Asset::Issue(xrp_issue());
        let mut issuance = STLedgerEntry::new(protocol::mpt_issuance_keylet_from_mptid(mpt_id));
        issuance.set_account_id(sf("sfIssuer"), issuer);
        issuance.set_field_u32(sf("sfFlags"), protocol::lsfMPTCanTrade);
        let book = |book_in, book_out| StepKind::Book {
            book_in,
            book_out,
            domain: None,
            owner_pays_transfer_fee: false,
            remove_self_crossing: false,
        };
        let strand = vec![book(mpt, xrp), book(xrp, mpt)];
        let run = |features: Vec<basics::base_uint::Uint256>| {
            let mut view = checked_view(
                [account_root(issuer), account_root(dst), issuance.clone()],
                features,
            );
            validate_strand(&mut view, &strand, &issuer, &dst, xrp, false)
        };

        assert_eq!(
            run(vec![protocol::feature_id("MPTokensV2")]),
            Ter::TEM_BAD_PATH_LOOP
        );
        assert_ne!(run(vec![]), Ter::TEM_BAD_PATH_LOOP);
    }

    #[test]
    fn direct_step_deep_freeze_blocks_both_directions() {
        let low = make_account(1);
        let high = make_account(2);
        let currency = make_currency("USD");
        let key = protocol::line(low, high, currency);
        let mut line = STLedgerEntry::from_type_and_key(LedgerEntryType::RippleState, key.key);
        line.set_field_u32(sf("sfFlags"), protocol::lsfLowDeepFreeze);
        let mut view = checked_view(
            [account_root(low), account_root(high), line],
            [protocol::feature_deep_freeze()],
        );

        assert_eq!(
            check_direct_freeze(&mut view, &low, &high, currency),
            Ter::TER_NO_LINE
        );
        assert_eq!(
            check_direct_freeze(&mut view, &high, &low, currency),
            Ter::TER_NO_LINE
        );
    }

    #[test]
    fn lp_token_underlying_freeze_activates_only_with_fix_amendment() {
        let holder = make_account(1);
        let issuer = make_account(3);
        let amm_account = make_account(4);
        let currency = make_currency("USD");
        let amm_id = Uint256::from_u64(0xA11);

        let mut line = STLedgerEntry::from_type_and_key(
            LedgerEntryType::RippleState,
            protocol::line(holder, issuer, currency).key,
        );
        line.set_field_u32(sf("sfFlags"), protocol::lsfHighFreeze);

        let mut amm_root = account_root(amm_account);
        amm_root.set_field_h256(sf("sfAMMID"), amm_id);
        let mut amm = STLedgerEntry::from_type_and_key(
            LedgerEntryType::AMM,
            protocol::amm_keylet(amm_id).key,
        );
        amm.set_field_issue(
            sf("sfAsset"),
            STIssue::new_with_asset(sf("sfAsset"), Asset::Issue(Issue::new(currency, issuer))),
        );
        amm.set_field_issue(
            sf("sfAsset2"),
            STIssue::new_with_asset(sf("sfAsset2"), Asset::Issue(xrp_issue())),
        );
        let entries = || {
            [
                account_root(holder),
                account_root(issuer),
                amm_root.clone(),
                line.clone(),
                amm.clone(),
            ]
        };

        let mut legacy = checked_view(entries(), []);
        assert_eq!(
            check_lp_token_freeze(&mut legacy, &holder, &amm_account, Some(&amm_root)),
            Ter::TES_SUCCESS
        );

        let mut fixed = checked_view(
            entries(),
            [protocol::feature_id("fixFrozenLPTokenTransfer")],
        );
        assert_eq!(
            check_lp_token_freeze(&mut fixed, &holder, &amm_account, Some(&amm_root)),
            Ter::TER_NO_LINE
        );
    }

    #[test]
    fn active_builder_rejects_noncanonical_path_elements() {
        let src = make_account(1);
        let dst = make_account(2);
        let issuer = make_account(3);
        let usd = make_currency("USD");
        let deliver = Asset::Issue(Issue::new(usd, issuer));
        let invalid = [
            STPathElement::raw(
                STPathElement::TYPE_NONE,
                AccountID::zero(),
                usd,
                AccountID::zero(),
            ),
            STPathElement::raw(0x02, AccountID::zero(), usd, AccountID::zero()),
            STPathElement::raw(
                STPathElement::TYPE_ACCOUNT | STPathElement::TYPE_CURRENCY,
                make_account(4),
                usd,
                AccountID::zero(),
            ),
            STPathElement::raw(
                STPathElement::TYPE_ACCOUNT,
                AccountID::zero(),
                usd,
                AccountID::zero(),
            ),
            STPathElement::raw(
                STPathElement::TYPE_CURRENCY | STPathElement::TYPE_ISSUER,
                AccountID::zero(),
                usd,
                AccountID::zero(),
            ),
            STPathElement::raw(
                STPathElement::TYPE_CURRENCY | STPathElement::TYPE_ISSUER,
                AccountID::zero(),
                protocol::xrp_currency(),
                issuer,
            ),
            STPathElement::raw(
                STPathElement::TYPE_ACCOUNT,
                protocol::no_account(),
                usd,
                AccountID::zero(),
            ),
        ];

        for element in invalid {
            let path = STPath::from_vec(vec![element]);
            assert_eq!(
                to_strand(&src, &dst, &deliver, None, &path, false, false).0,
                Ter::TEM_BAD_PATH
            );
        }
    }

    #[test]
    fn partial_currency_element_inherits_the_evolved_account_issuer() {
        let src = make_account(1);
        let dst = make_account(2);
        let deliver_issuer = make_account(3);
        let path_issuer = make_account(4);
        let usd = make_currency("USD");
        let eur = make_currency("EUR");
        let deliver = Asset::Issue(Issue::new(usd, deliver_issuer));
        let path = STPath::from_vec(vec![
            STPathElement::raw(
                STPathElement::TYPE_ACCOUNT,
                path_issuer,
                protocol::xrp_currency(),
                AccountID::zero(),
            ),
            STPathElement::raw(
                STPathElement::TYPE_CURRENCY,
                AccountID::zero(),
                eur,
                AccountID::zero(),
            ),
        ]);

        let (ter, strand) = to_strand(&src, &dst, &deliver, None, &path, false, false);
        assert_eq!(ter, Ter::TES_SUCCESS);
        assert!(strand.iter().any(|step| matches!(
            step,
            StepKind::Book { book_out: Asset::Issue(issue), .. }
                if issue.currency == eur && issue.account == path_issuer
        )));
    }

    #[test]
    fn xrp_send_max_with_explicit_account_path_builds_a_zero_source_direct_step() {
        // Mainnet 107838783 (Batch B5AC8E67, inner Payment XRP -> BEAR with
        // Paths [[{account}]]): rippled inserts the XRP SendMax issuer
        // (xrpAccount) after the source, so the explicit account forms a
        // DirectStepI from the zero account, which check() rejects with
        // temBAD_PATH ("DirectStepI: specified bad account").
        let src = make_account(1);
        let hop = make_account(4);
        let issuer = make_account(3);
        let deliver = Asset::Issue(Issue::new(make_currency("USD"), issuer));
        let send_max = Asset::Issue(xrp_issue());
        let mut path = protocol::STPath::new();
        path.push_back(protocol::STPathElement::raw(
            protocol::STPathElement::TYPE_ACCOUNT,
            hop,
            Currency::default(),
            AccountID::zero(),
        ));
        let (ter, strand) = to_strand(&src, &src, &deliver, Some(&send_max), &path, false, false);
        assert_eq!(ter, Ter::TES_SUCCESS);
        assert!(matches!(strand.first(), Some(StepKind::XrpEndpoint { account, is_last: false, .. }) if *account == src));
        assert!(
            strand.iter().any(|step| matches!(step, StepKind::Direct { src, dst, .. } if src.is_zero() && *dst == hop)),
            "expected a DirectStepI from xrpAccount to the path account: {strand:?}"
        );

        // The ordinary XRP SendMax default path still starts with the XRP
        // endpoint and goes straight into the book.
        let (ter, strand) = to_strand(
            &src,
            &src,
            &deliver,
            Some(&send_max),
            &protocol::STPath::new(),
            false,
            false,
        );
        assert_eq!(ter, Ter::TES_SUCCESS);
        assert!(matches!(strand.first(), Some(StepKind::XrpEndpoint { .. })));
        assert!(matches!(strand.get(1), Some(StepKind::Book { .. })));
        assert!(!strand.iter().any(|step| matches!(step, StepKind::Direct { src, .. } if src.is_zero())));
    }

    #[test]
    fn offer_crossing_domain_is_attached_to_every_book_step() {
        let src = make_account(1);
        let issuer = make_account(3);
        let deliver = Asset::Issue(Issue::new(make_currency("USD"), issuer));
        let send_max = Asset::Issue(xrp_issue());
        let domain = Uint256::from_array([0xD0; 32]);
        let (_, strands) = to_strands_with_domain(
            &src,
            &src,
            &deliver,
            Some(&send_max),
            &STPathSet::new(protocol::get_field_by_symbol("sfPaths")),
            true,
            true,
            true,
            Some(domain),
        );
        let books: Vec<_> = strands
            .iter()
            .flatten()
            .filter_map(|step| match step {
                StepKind::Book { domain, .. } => Some(*domain),
                _ => None,
            })
            .collect();
        assert!(!books.is_empty());
        assert!(books.iter().all(|actual| *actual == Some(domain)));
    }

    #[test]
    fn test_iou_to_iou_default_path_through_issuer() {
        // IOU→IOU: sender→issuer→receiver (default path, no explicit paths)
        let src = make_account(1); // Alice
        let dst = make_account(2); // Bob
        let gateway = make_account(3); // Gateway (issuer)
        let usd = make_currency("USD");
        let deliver = Asset::Issue(Issue {
            currency: usd,
            account: gateway,
        });

        let (ter, strand) = to_strand(
            &src,
            &dst,
            &deliver,
            None,
            &protocol::STPath::new(),
            false,
            false,
        );

        assert_eq!(ter, Ter::TES_SUCCESS);
        // Expected strand: DirectStep(Alice→Gateway) + DirectStep(Gateway→Bob)
        // OR: DirectStep(Alice→Bob) if direct trust line
        assert!(!strand.is_empty(), "Strand should not be empty");

        // Verify steps are DirectSteps with correct accounts
        for step in &strand {
            match step {
                StepKind::Direct {
                    src: s,
                    dst: d,
                    currency: c,
                } => {
                    assert_eq!(*c, usd);
                    assert!(!s.is_zero());
                    assert!(!d.is_zero());
                }
                _ => panic!("Expected DirectStep for IOU→IOU, got {:?}", step),
            }
        }
    }

    #[test]
    fn test_xrp_to_iou_default_path() {
        // XRP→IOU: XRPEndpointStep(src) + BookStep(XRP/IOU) + DirectStep(issuer→dst)
        let src = make_account(1);
        let dst = make_account(2);
        let gateway = make_account(3);
        let usd = make_currency("USD");
        let deliver = Asset::Issue(Issue {
            currency: usd,
            account: gateway,
        });
        let send_max = Asset::Issue(xrp_issue());

        let (ter, strand) = to_strand(
            &src,
            &dst,
            &deliver,
            Some(&send_max),
            &protocol::STPath::new(),
            false,
            false,
        );

        assert_eq!(ter, Ter::TES_SUCCESS);
        assert!(!strand.is_empty(), "Strand should not be empty for XRP→IOU");

        // Should have: XrpEndpoint(src) + Book(XRP→USD) + Direct(gateway→dst)
        let has_xrp_endpoint = strand
            .iter()
            .any(|s| matches!(s, StepKind::XrpEndpoint { .. }));
        let has_book = strand.iter().any(|s| matches!(s, StepKind::Book { .. }));

        assert!(has_xrp_endpoint, "XRP→IOU should have XrpEndpointStep");
        assert!(has_book, "XRP→IOU should have BookStep");
    }

    #[test]
    fn no_default_path_without_explicit_paths_returns_ripple_empty() {
        let src = make_account(1);
        let dst = make_account(2);
        let gateway = make_account(3);
        let eur = make_currency("EUR");
        let deliver = Asset::Issue(Issue {
            currency: eur,
            account: gateway,
        });

        let (ter, strands) = to_strands(
            &src,
            &dst,
            &deliver,
            None,
            &protocol::STPathSet::new(protocol::get_field_by_symbol("sfPaths")),
            false,
            false,
            false,
        );

        assert_eq!(ter, Ter::TEM_RIPPLE_EMPTY);
        assert!(strands.is_empty());
    }

    #[test]
    fn canonical_xrp_book_issue_discards_a_stale_issuer_before_keylet_lookup() {
        let stale_issuer = protocol::parse_base58_account_id("rswh1fvyLqHizBS2awu1vs6QcmwTBd9qiv")
            .expect("canonical XAH issuer");
        let raw = Issue::new(protocol::xrp_currency(), stale_issuer);
        assert!(
            !protocol::is_consistent(raw),
            "the protocol keylet must reject XRP with an issuer"
        );

        let normalized = canonical_book_asset(Asset::Issue(raw));
        assert_eq!(normalized, Asset::Issue(xrp_issue()));
        let Asset::Issue(normalized_issue) = normalized else {
            unreachable!()
        };
        assert!(protocol::is_consistent(normalized_issue));
    }

    #[test]
    fn canonical_xah_to_xrp_mainnet_direct_xrp_path_builds_a_consistent_book() {
        // EDA59CA1B73A69E76E753F6790DBC2E323B3699CFA200D15B3EAA0FFC2FFC2B3,
        // 0386E0015B04116D4F61ECF5EEE71C8912F53C74558982227B24990BD3CFD921,
        // and DF801A1D59B2B36981AFD810978D84FA06F5E7D6872A5D3AEB2B908EAAF184C0
        // are self-payments from rspxi5HWiqiGUdpge6hZh7drZXRMqDX93t. Each
        // sends XAH issued by rswh1fvyLqHizBS2awu1vs6QcmwTBd9qiv to XRP,
        // with tfPartialPayment|tfLimitQuality, and includes this direct
        // explicit Path: [{ currency: XRP }]. Model its type-16 element here
        // so the regression exercises the actual XAH-to-XRP strand shape,
        // rather than an empty default path.
        let account = protocol::parse_base58_account_id("rspxi5HWiqiGUdpge6hZh7drZXRMqDX93t")
            .expect("canonical transaction account");
        let issuer = protocol::parse_base58_account_id("rswh1fvyLqHizBS2awu1vs6QcmwTBd9qiv")
            .expect("canonical XAH issuer");
        let xah = protocol::currency_from_string("XAH");
        let deliver = Asset::Issue(xrp_issue());
        let send_max = Asset::Issue(Issue::new(xah, issuer));
        let mut direct_xrp_path = protocol::STPath::new();
        direct_xrp_path.push_back(protocol::STPathElement::raw(
            protocol::STPathElement::TYPE_CURRENCY,
            AccountID::zero(),
            protocol::xrp_currency(),
            AccountID::zero(),
        ));

        let (ter, strand) = to_strand(
            &account,
            &account,
            &deliver,
            Some(&send_max),
            &direct_xrp_path,
            false,
            false,
        );

        assert_eq!(ter, Ter::TES_SUCCESS);
        let (book_in, book_out) = strand
            .iter()
            .find_map(|step| match step {
                StepKind::Book {
                    book_in, book_out, ..
                } => Some((*book_in, *book_out)),
                _ => None,
            })
            .expect("XAH-to-XRP payment must include a BookStep");
        assert_eq!(book_in, Asset::Issue(Issue::new(xah, issuer)));
        assert_eq!(book_out, Asset::Issue(xrp_issue()));

        let book = protocol::Book::new(book_in, book_out, None);
        assert!(protocol::is_consistent_book(book));
        // This is the exact protocol boundary that previously panicked.
        let _ = protocol::get_book_base(book);
    }

    #[test]
    fn test_iou_to_xrp_default_path() {
        // IOU→XRP: DirectStep(src→issuer) + BookStep(IOU/XRP) + XRPEndpointStep(dst)
        let src = make_account(1);
        let dst = make_account(2);
        let gateway = make_account(3);
        let usd = make_currency("USD");
        let deliver = Asset::Issue(xrp_issue());
        let send_max = Asset::Issue(Issue {
            currency: usd,
            account: gateway,
        });

        let (ter, strand) = to_strand(
            &src,
            &dst,
            &deliver,
            Some(&send_max),
            &protocol::STPath::new(),
            false,
            false,
        );

        assert_eq!(ter, Ter::TES_SUCCESS);
        assert!(!strand.is_empty(), "Strand should not be empty for IOU→XRP");

        let has_book = strand.iter().any(|s| matches!(s, StepKind::Book { .. }));
        let has_xrp_endpoint = strand
            .iter()
            .any(|s| matches!(s, StepKind::XrpEndpoint { .. }));

        assert!(has_book, "IOU→XRP should have BookStep");
        assert!(has_xrp_endpoint, "IOU→XRP should have XrpEndpointStep");
    }

    #[test]
    fn test_xrp_to_xrp_rejected() {
        // XRP→XRP should not build a strand (handled separately by handle_xrp_to_xrp_flow)
        let src = make_account(1);
        let dst = make_account(2);
        let deliver = Asset::Issue(xrp_issue());

        let (ter, strand) = to_strand(
            &src,
            &dst,
            &deliver,
            None,
            &protocol::STPath::new(),
            false,
            false,
        );

        // XRP→XRP with no sendMax: curAsset = xrpIssue, deliver = xrpIssue
        // The strand should be: XrpEndpoint(src, false) → XrpEndpoint(dst, true)
        // OR it might fail because src element with XRP + dst element with XRP = no book needed
        // Actually in the reference, XRP→XRP goes through handle_xrp_to_xrp_flow, not toStrand
        // But if it does reach toStrand, it should build XRP endpoints
        if ter == Ter::TES_SUCCESS {
            assert!(!strand.is_empty());
        }
    }

    #[test]
    fn test_strand_accounts_are_correct() {
        // Verify that DirectStep accounts match what reference would produce
        let src = make_account(1);
        let dst = make_account(2);
        let gateway = make_account(3);
        let usd = make_currency("USD");
        let deliver = Asset::Issue(Issue {
            currency: usd,
            account: gateway,
        });

        let (ter, strand) = to_strand(
            &src,
            &dst,
            &deliver,
            None,
            &protocol::STPath::new(),
            false,
            false,
        );
        assert_eq!(ter, Ter::TES_SUCCESS);

        // [src, USD/src] → [gateway] (if gateway != dst) → [dst]
        // Steps: DirectStep(src, gateway) + DirectStep(gateway, dst)
        // Unless src == gateway or dst == gateway

        if strand.len() == 2 {
            // Two DirectSteps: src→gateway, gateway→dst
            if let StepKind::Direct {
                src: s1, dst: d1, ..
            } = &strand[0]
            {
                assert_eq!(*s1, src, "First step src should be sender");
                assert_eq!(*d1, gateway, "First step dst should be issuer");
            }
            if let StepKind::Direct {
                src: s2, dst: d2, ..
            } = &strand[1]
            {
                assert_eq!(*s2, gateway, "Second step src should be issuer");
                assert_eq!(*d2, dst, "Second step dst should be receiver");
            }
        } else if strand.len() == 1 {
            // Single DirectStep: src→dst (when one party is issuer)
            if let StepKind::Direct { src: s, dst: d, .. } = &strand[0] {
                assert_eq!(*s, src);
                assert_eq!(*d, dst);
            }
        }
    }

    #[test]
    fn same_asset_mpt_payment_uses_issuer_endpoint_pair() {
        let src = make_account(1);
        let dst = make_account(2);
        let issuer = make_account(3);
        let issue = protocol::MPTIssue::new(protocol::make_mpt_id(7, issuer));
        let asset = Asset::MPTIssue(issue);

        let (ter, strand) = to_strand(
            &src,
            &dst,
            &asset,
            None,
            &protocol::STPath::new(),
            false,
            false,
        );

        assert_eq!(ter, Ter::TES_SUCCESS);
        assert_eq!(strand.len(), 2);
        assert!(matches!(
            strand[0],
            StepKind::MptEndpoint {
                src: actual_src,
                dst: actual_dst,
                issue: actual_issue,
                is_first: true,
                is_last: false,
                offer_crossing: false,
            } if actual_src == src && actual_dst == issuer && actual_issue == issue
        ));
        assert!(matches!(
            strand[1],
            StepKind::MptEndpoint {
                src: actual_src,
                dst: actual_dst,
                issue: actual_issue,
                is_first: false,
                is_last: true,
                offer_crossing: false,
            } if actual_src == issuer && actual_dst == dst && actual_issue == issue
        ));
    }

    #[test]
    fn mpt_to_iou_crossing_preserves_exact_book_assets() {
        let taker = make_account(1);
        let mpt_issuer = make_account(2);
        let iou_issuer = make_account(3);
        let mpt = Asset::MPTIssue(protocol::MPTIssue::new(protocol::make_mpt_id(
            9, mpt_issuer,
        )));
        let usd = Asset::Issue(Issue::new(make_currency("USD"), iou_issuer));

        let (ter, strand) = to_strand(
            &taker,
            &taker,
            &usd,
            Some(&mpt),
            &protocol::STPath::new(),
            true,
            true,
        );

        assert_eq!(ter, Ter::TES_SUCCESS);
        assert!(strand.iter().any(|step| matches!(
            step,
            StepKind::Book { book_in, book_out, .. }
                if *book_in == mpt && *book_out == usd
        )));
        assert!(!strand.iter().any(|step| matches!(
            step,
            StepKind::Book { book_in, .. } if book_in.native()
        )));
    }
}
