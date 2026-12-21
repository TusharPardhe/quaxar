//! `xrpl/protocol/Feature.h` compatibility surface.
//!
//! The Rust registry mirrors the the reference implementation `features.macro` list so callers
//! can reason about amendment names, support state, and default vote behavior
//! without inventing a second source of truth.

use basics::base_uint::Uint256;
use sha2::{Digest, Sha512};
use std::collections::HashSet;

pub const FEATURE_XRP_FEES_NAME: &str = "XRPFees";
pub const FEATURE_BATCH_NAME: &str = "Batch";
pub const FEATURE_BATCH_V1_1_NAME: &str = "BatchV1_1";
pub const FEATURE_AMM_NAME: &str = "AMM";
pub const FEATURE_CLAWBACK_NAME: &str = "Clawback";
pub const FEATURE_TOKEN_ESCROW_NAME: &str = "TokenEscrow";
pub const FEATURE_CONFIDENTIAL_TRANSFER_NAME: &str = "ConfidentialTransfer";
pub const FEATURE_CONFIDENTIAL_MPT_KEY_ROTATION_NAME: &str = "ConfidentialMPTKeyRotation";
pub const FIX_BATCH_V1_2_NAME: &str = "fixBatchV1_2";
pub const FIX_INNER_OBJ_TEMPLATE_NAME: &str = "fixInnerObjTemplate";
pub const FIX_INNER_OBJ_TEMPLATE2_NAME: &str = "fixInnerObjTemplate2";
pub const FIX_PREVIOUS_TXN_ID_NAME: &str = "fixPreviousTxnID";
pub const FEATURE_LENDING_PROTOCOL_NAME: &str = "LendingProtocol";
pub const FEATURE_LENDING_PROTOCOL_V1_1_NAME: &str = "LendingProtocolV1_1";
pub const FEATURE_LENDING_PROTOCOL_V1_2_NAME: &str = "LendingProtocolV1_2";
pub const FEATURE_SMART_ESCROW_NAME: &str = "SmartEscrow";
pub const FEATURE_SINGLE_ASSET_VAULT_NAME: &str = "SingleAssetVault";
pub const FEATURE_UNIVERSAL_NUMBER_NAME: &str = "fixUniversalNumber";
pub const FIX_AMMV1_1_NAME: &str = "fixAMMv1_1";
pub const FIX_AMMV1_3_NAME: &str = "fixAMMv1_3";
pub const FIX_CLEANUP_3_2_0_NAME: &str = "fixCleanup3_2_0";
pub const FIX_CLEANUP_3_3_0_NAME: &str = "fixCleanup3_3_0";
pub const FIX_CLEANUP_3_4_0_NAME: &str = "fixCleanup3_4_0";
pub const FIX_CLEANUP_3_6_0_NAME: &str = "fixCleanup3_6_0";
pub const FIX_CLEANUP_3_5_0_NAME: &str = "fixCleanup3_5_0";
pub const FIX_MPT_DELIVERED_AMOUNT_NAME: &str = "fixMPTDeliveredAmount";
pub const FEATURE_SPONSOR_NAME: &str = "Sponsor";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisteredFeatureVote {
    DefaultYes,
    DefaultNo,
    Obsolete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegisteredFeature {
    pub name: &'static str,
    pub supported: bool,
    pub vote: RegisteredFeatureVote,
}

impl RegisteredFeature {
    pub const fn new(name: &'static str, supported: bool, vote: RegisteredFeatureVote) -> Self {
        Self {
            name,
            supported,
            vote,
        }
    }
}

/// Returns effective support after applying runtime capability requirements.
/// ConfidentialTransfer is consensus-safe only when the official, ABI-tested
/// mpt-crypto implementation is available; every other amendment follows its
/// static registry declaration.
pub fn registered_feature_supported(feature: &RegisteredFeature) -> bool {
    if !feature.supported {
        return false;
    }
    feature.name != FEATURE_CONFIDENTIAL_TRANSFER_NAME
        || crate::confidential_transfer::confidential_crypto_available()
}

pub fn registered_feature_supported_with_confidential_crypto(
    feature: &RegisteredFeature,
    confidential_crypto_available: bool,
) -> bool {
    feature.supported
        && (feature.name != FEATURE_CONFIDENTIAL_TRANSFER_NAME || confidential_crypto_available)
}

pub const REGISTERED_FEATURES: &[RegisteredFeature] = &[
    // rippled 3.4.1: Batch inner transactions must be RawTransaction objects.
    RegisteredFeature::new(FIX_BATCH_V1_2_NAME, true, RegisteredFeatureVote::DefaultYes),
    RegisteredFeature::new(
        FEATURE_BATCH_V1_1_NAME,
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new(
        "ConfidentialTransfer",
        false,
        RegisteredFeatureVote::DefaultNo,
    ),
    // release-3.1: cleanup for expired NFT offers, MPToken locked amount,
    // credential deletion errors, PermissionedDEX hybrid validation.
    RegisteredFeature::new("fixCleanup3_1_3", true, RegisteredFeatureVote::DefaultYes),
    // rippled features.macro: Supported::Yes, VoteBehavior::DefaultNo.
    RegisteredFeature::new(
        FIX_CLEANUP_3_2_0_NAME,
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new(
        FIX_CLEANUP_3_3_0_NAME,
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    // Newer amendments are listed first, as in rippled's features.macro.
    // rippled #8681: introduced as a placeholder; gates rippled #8650,
    // #8739, #8772, #8869 and #8953.
    RegisteredFeature::new(
        FIX_CLEANUP_3_6_0_NAME,
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    // SmartEscrow and LendingProtocolV1_2 remain registered but unsupported:
    // their runtime implementations have not been ported yet.
    RegisteredFeature::new(
        FEATURE_SMART_ESCROW_NAME,
        false,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new(
        FEATURE_LENDING_PROTOCOL_V1_2_NAME,
        false,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new(
        FIX_CLEANUP_3_5_0_NAME,
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    // rippled #7915: key rotation for confidential MPT; unsupported upstream.
    RegisteredFeature::new(
        FEATURE_CONFIDENTIAL_MPT_KEY_ROTATION_NAME,
        false,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new(
        FIX_CLEANUP_3_4_0_NAME,
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new("Cosign", false, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new("MPTokensV2", false, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new("LendingProtocol", true, RegisteredFeatureVote::DefaultNo),
    // Closed-ended Vault/Lending V1.1 lifecycle parity is implemented and
    // differentially covered with the corresponding cleanup-era rules.
    RegisteredFeature::new(
        "LendingProtocolV1_1",
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new(
        "PermissionDelegationV1_1",
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new("fixDirectoryLimit", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new(
        "fixIncludeKeyletFields",
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new("DynamicMPT", false, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new("fixTokenEscrowV1", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new(
        "fixPriceOracleOrder",
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new(
        FIX_MPT_DELIVERED_AMOUNT_NAME,
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new(
        "fixAMMClawbackRounding",
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new("TokenEscrow", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new(
        "fixEnforceNFTokenTrustlineV2",
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new("fixAMMv1_3", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new("PermissionedDEX", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new("SingleAssetVault", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new(
        "fixPayChanCancelAfter",
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new("fixInvalidTxFlags", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new(
        "fixFrozenLPTokenTransfer",
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new("DeepFreeze", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new(
        "PermissionedDomains",
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new("DynamicNFT", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new("Credentials", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new("AMMClawback", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new("fixAMMv1_2", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new("MPTokensV1", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new(
        "fixNFTokenPageLinks",
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new(
        "fixInnerObjTemplate2",
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new(
        "fixEnforceNFTokenTrustline",
        true,
        RegisteredFeatureVote::DefaultNo,
    ),
    RegisteredFeature::new("fixReducedOffersV2", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new("NFTokenMintOffer", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new("fixPreviousTxnID", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new(
        "fixXChainRewardRounding",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new("fixEmptyDID", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new("PriceOracle", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new(
        "fixInnerObjTemplate",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new("fixNFTokenReserve", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fixFillOrKill", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("DID", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new(
        "fixDisallowIncomingV1",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new("XChainBridge", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("AMM", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("Clawback", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fixUniversalNumber", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("XRPFees", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new(
        "fixRemoveNFTokenAutoTrustLine",
        true,
        RegisteredFeatureVote::DefaultYes,
    ),
    RegisteredFeature::new("Sponsor", true, RegisteredFeatureVote::DefaultNo),
    RegisteredFeature::new("fix1201", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fix1368", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fix1373", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fix1512", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fix1513", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fix1515", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fix1523", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fix1528", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fix1543", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fix1571", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fix1578", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fix1623", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fix1781", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new(
        "fixAmendmentMajorityCalc",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    // Retired in rippled after its corrected max-offer and AMM invariant
    // semantics became unconditional.  Retired amendments remain registered
    // and supported because their IDs are still present in validated ledgers.
    RegisteredFeature::new("fixAMMOverflowOffer", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new(FIX_AMMV1_1_NAME, true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("fixCheckThreading", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new(
        "fixMasterKeyAsRegularKey",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new(
        "fixNonFungibleTokensV1_2",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new("fixNFTokenRemint", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new(
        "fixPayChanRecipientOwnerDir",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new(
        "fixQualityUpperBound",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new("fixReducedOffersV1", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new(
        "fixRmSmallIncreasedQOffers",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new(
        "fixSTAmountCanonicalize",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new(
        "fixTakerDryOfferRemoval",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new("fixTrustLinesToSelf", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("Checks", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new(
        "CheckCashMakesTrustLine",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new("CryptoConditions", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new(
        "CryptoConditionsSuite",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new("DeletableAccounts", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("DepositAuth", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("DepositPreauth", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("DisallowIncoming", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("Escrow", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("EnforceInvariants", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("ExpandedSignerList", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("FeeEscalation", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("Flow", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("FlowCross", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("FlowSortStrands", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("HardenedValidations", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new(
        "ImmediateOfferKilled",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new("MultiSign", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("MultiSignReserve", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("NegativeUNL", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new(
        "NonFungibleTokensV1_1",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new("PayChan", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new(
        "RequireFullyCanonicalSig",
        true,
        RegisteredFeatureVote::Obsolete,
    ),
    RegisteredFeature::new("SortedDirectories", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("TicketBatch", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("TickSize", true, RegisteredFeatureVote::Obsolete),
    RegisteredFeature::new("TrustSetAuth", true, RegisteredFeatureVote::Obsolete),
];

/// rippled `feature`: the amendment ID is `sha512Half(name)`. Transaction
/// code asks `rules.enabled(&fix_x())` many times per payment, so each thread
/// remembers the IDs it has computed. Only the first `FEATURE_ID_CACHE_CAP`
/// distinct names are kept, so arbitrary names (e.g. from RPC) cannot grow it.
pub fn feature_id(name: &str) -> Uint256 {
    const FEATURE_ID_CACHE_CAP: usize = 1024;
    thread_local! {
        static IDS: std::cell::RefCell<
            std::collections::HashMap<
                Box<str>,
                Uint256,
                std::hash::BuildHasherDefault<crate::serialization::sfield::FieldNameHasher>,
            >,
        > = std::cell::RefCell::default();
    }
    IDS.with(|ids| {
        if let Some(id) = ids.borrow().get(name) {
            return *id;
        }
        let id = compute_feature_id(name);
        let mut ids = ids.borrow_mut();
        if ids.len() < FEATURE_ID_CACHE_CAP {
            ids.insert(name.into(), id);
        }
        id
    })
}

fn compute_feature_id(name: &str) -> Uint256 {
    let mut hasher = Sha512::new();
    hasher.update(name.as_bytes());
    let digest = hasher.finalize();
    Uint256::from_slice(&digest[..32]).expect("SHA-512 half output must contain 32 bytes")
}

pub fn feature_xrp_fees() -> Uint256 {
    feature_id(FEATURE_XRP_FEES_NAME)
}

pub fn feature_batch() -> Uint256 {
    // The original Batch amendment was superseded before activation. Keep
    // this compatibility accessor pointed at the current transaction feature
    // so every shared preflight/preclaim path agrees with TxFormats.
    feature_id(FEATURE_BATCH_V1_1_NAME)
}

pub fn feature_batch_v1_1() -> Uint256 {
    feature_id(FEATURE_BATCH_V1_1_NAME)
}

pub fn fix_batch_v1_2() -> Uint256 {
    feature_id(FIX_BATCH_V1_2_NAME)
}

pub fn feature_amm() -> Uint256 {
    feature_id(FEATURE_AMM_NAME)
}

pub fn feature_clawback() -> Uint256 {
    feature_id(FEATURE_CLAWBACK_NAME)
}

pub fn feature_token_escrow() -> Uint256 {
    feature_id(FEATURE_TOKEN_ESCROW_NAME)
}

pub fn feature_confidential_transfer() -> Uint256 {
    feature_id(FEATURE_CONFIDENTIAL_TRANSFER_NAME)
}

pub fn fix_inner_obj_template() -> Uint256 {
    feature_id(FIX_INNER_OBJ_TEMPLATE_NAME)
}

pub fn fix_inner_obj_template2() -> Uint256 {
    feature_id(FIX_INNER_OBJ_TEMPLATE2_NAME)
}

pub fn fix_previous_txn_id() -> Uint256 {
    feature_id(FIX_PREVIOUS_TXN_ID_NAME)
}

pub fn feature_lending_protocol() -> Uint256 {
    feature_id(FEATURE_LENDING_PROTOCOL_NAME)
}

pub fn feature_lending_protocol_v1_1() -> Uint256 {
    feature_id(FEATURE_LENDING_PROTOCOL_V1_1_NAME)
}

pub fn feature_lending_protocol_v1_2() -> Uint256 {
    feature_id(FEATURE_LENDING_PROTOCOL_V1_2_NAME)
}

pub fn feature_smart_escrow() -> Uint256 {
    feature_id(FEATURE_SMART_ESCROW_NAME)
}

pub fn feature_confidential_mpt_key_rotation() -> Uint256 {
    feature_id(FEATURE_CONFIDENTIAL_MPT_KEY_ROTATION_NAME)
}

pub fn feature_single_asset_vault() -> Uint256 {
    feature_id(FEATURE_SINGLE_ASSET_VAULT_NAME)
}

pub fn feature_universal_number() -> Uint256 {
    feature_id(FEATURE_UNIVERSAL_NUMBER_NAME)
}

pub fn feature_mp_tokens_v1() -> Uint256 {
    feature_id("MPTokensV1")
}

pub fn feature_permissioned_domains() -> Uint256 {
    feature_id("PermissionedDomains")
}

pub fn feature_deep_freeze() -> Uint256 {
    feature_id("DeepFreeze")
}

pub fn feature_nftoken_mint_offer() -> Uint256 {
    feature_id("NFTokenMintOffer")
}

pub fn fix_nftoken_page_links() -> Uint256 {
    feature_id("fixNFTokenPageLinks")
}

pub fn fix_enforce_nftoken_trustline_v2() -> Uint256 {
    feature_id("fixEnforceNFTokenTrustlineV2")
}

pub fn fix_cleanup_3_1_3() -> Uint256 {
    feature_id("fixCleanup3_1_3")
}

pub fn fix_cleanup_3_2_0() -> Uint256 {
    feature_id(FIX_CLEANUP_3_2_0_NAME)
}

pub fn fix_cleanup_3_3_0() -> Uint256 {
    feature_id(FIX_CLEANUP_3_3_0_NAME)
}

pub fn fix_cleanup_3_4_0() -> Uint256 {
    feature_id(FIX_CLEANUP_3_4_0_NAME)
}

pub fn fix_cleanup_3_5_0() -> Uint256 {
    feature_id(FIX_CLEANUP_3_5_0_NAME)
}

pub fn fix_cleanup_3_6_0() -> Uint256 {
    feature_id(FIX_CLEANUP_3_6_0_NAME)
}

pub fn fix_token_escrow_v1() -> Uint256 {
    feature_id("fixTokenEscrowV1")
}

pub fn fix_mpt_delivered_amount() -> Uint256 {
    feature_id(FIX_MPT_DELIVERED_AMOUNT_NAME)
}

pub fn fix_ammv1_1() -> Uint256 {
    feature_id(FIX_AMMV1_1_NAME)
}

pub fn fix_ammv1_3() -> Uint256 {
    feature_id(FIX_AMMV1_3_NAME)
}

pub fn feature_sponsor() -> Uint256 {
    feature_id(FEATURE_SPONSOR_NAME)
}

pub fn registered_feature(feature: &Uint256) -> Option<&'static RegisteredFeature> {
    REGISTERED_FEATURES
        .iter()
        .find(|registered| feature_id(registered.name) == *feature)
}

pub fn feature_name(feature: &Uint256) -> Option<&'static str> {
    registered_feature(feature).map(|registered| registered.name)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeatureSet {
    features: HashSet<Uint256>,
}

impl FeatureSet {
    pub fn new<I>(features: I) -> Self
    where
        I: IntoIterator<Item = Uint256>,
    {
        Self {
            features: features.into_iter().collect(),
        }
    }

    pub fn contains(&self, feature: &Uint256) -> bool {
        self.features.contains(feature)
    }

    pub fn iter(&self) -> impl Iterator<Item = Uint256> + '_ {
        self.features.iter().copied()
    }

    pub fn len(&self) -> usize {
        self.features.len()
    }

    pub fn is_empty(&self) -> bool {
        self.features.is_empty()
    }
}

impl FromIterator<Uint256> for FeatureSet {
    fn from_iter<T: IntoIterator<Item = Uint256>>(iter: T) -> Self {
        Self::new(iter)
    }
}

impl IntoIterator for FeatureSet {
    type Item = Uint256;
    type IntoIter = std::collections::hash_set::IntoIter<Uint256>;

    fn into_iter(self) -> Self::IntoIter {
        self.features.into_iter()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FEATURE_AMM_NAME, FEATURE_BATCH_V1_1_NAME, FEATURE_CLAWBACK_NAME,
        FEATURE_CONFIDENTIAL_TRANSFER_NAME, FEATURE_LENDING_PROTOCOL_NAME,
        FEATURE_SINGLE_ASSET_VAULT_NAME, FEATURE_SPONSOR_NAME, FEATURE_TOKEN_ESCROW_NAME,
        FEATURE_UNIVERSAL_NUMBER_NAME, FEATURE_XRP_FEES_NAME,
        FIX_AMMV1_1_NAME, FIX_AMMV1_3_NAME, FIX_CLEANUP_3_4_0_NAME,
        FIX_INNER_OBJ_TEMPLATE_NAME, FIX_INNER_OBJ_TEMPLATE2_NAME, FIX_MPT_DELIVERED_AMOUNT_NAME,
        FIX_PREVIOUS_TXN_ID_NAME, FeatureSet, REGISTERED_FEATURES, RegisteredFeature,
        RegisteredFeatureVote, feature_amm, feature_batch, feature_clawback, feature_id,
        feature_lending_protocol, feature_name, feature_single_asset_vault, feature_token_escrow,
        feature_universal_number, feature_xrp_fees, fix_ammv1_1,
        fix_ammv1_3, fix_inner_obj_template, fix_inner_obj_template2,
        fix_mpt_delivered_amount, fix_previous_txn_id,
        registered_feature_supported_with_confidential_crypto,
    };
    use basics::base_uint::Uint256;

    #[test]
    fn feature_xrp_fees_matches_current_cpp_identifier() {
        let expected =
            Uint256::from_hex("93E516234E35E08CA689FA33A6D38E103881F8DCB53023F728C307AA89D515A7")
                .expect("expected feature hex should parse");

        assert_eq!(feature_xrp_fees(), expected);
        assert_eq!(feature_name(&expected), Some(FEATURE_XRP_FEES_NAME));
    }

    #[test]
    fn memoized_feature_ids_equal_sha512_half_of_the_name() {
        // Past the per-thread cap, names are still hashed correctly, just
        // not remembered.
        for round in 0..2 {
            for n in 0..1_100 {
                let name = format!("Amendment{n}");
                assert_eq!(
                    feature_id(&name),
                    super::compute_feature_id(&name),
                    "{round} {name}"
                );
            }
        }
        let expected = {
            let digest = <sha2::Sha512 as sha2::Digest>::digest(b"AMM");
            Uint256::from_slice(&digest[..32]).expect("32 bytes")
        };
        assert_eq!(feature_id(FEATURE_AMM_NAME), expected);
        assert_eq!(feature_id(FEATURE_AMM_NAME), expected);
    }

    #[test]
    fn feature_id_sha512_half_registration_rule() {
        assert_eq!(feature_id(FEATURE_BATCH_V1_1_NAME), feature_batch());
        assert_eq!(feature_id(FEATURE_CLAWBACK_NAME), feature_clawback());
        assert_eq!(
            feature_id(FEATURE_TOKEN_ESCROW_NAME),
            feature_token_escrow()
        );
        assert_eq!(feature_id(FEATURE_XRP_FEES_NAME), feature_xrp_fees());
        assert_eq!(
            feature_id(FEATURE_LENDING_PROTOCOL_NAME),
            feature_lending_protocol()
        );
        assert_eq!(feature_id(FIX_PREVIOUS_TXN_ID_NAME), fix_previous_txn_id());
        assert_eq!(
            feature_id(FEATURE_SINGLE_ASSET_VAULT_NAME),
            feature_single_asset_vault()
        );
        assert_eq!(
            feature_id(FEATURE_UNIVERSAL_NUMBER_NAME),
            feature_universal_number()
        );
        assert_eq!(feature_id(FIX_AMMV1_1_NAME), fix_ammv1_1());
        assert_eq!(feature_id(FIX_AMMV1_3_NAME), fix_ammv1_3());
        assert_eq!(
            feature_id(FIX_MPT_DELIVERED_AMOUNT_NAME),
            fix_mpt_delivered_amount()
        );
    }

    #[test]
    fn fix_mpt_delivered_amount_is_registered_as_supported() {
        let registered = REGISTERED_FEATURES
            .iter()
            .find(|registered| registered.name == FIX_MPT_DELIVERED_AMOUNT_NAME)
            .expect("fixMPTDeliveredAmount must be registered");
        assert!(registered.supported);
    }

    #[test]
    fn sponsor_matches_pinned_supported_default_no_registration() {
        let registered = REGISTERED_FEATURES
            .iter()
            .find(|registered| registered.name == FEATURE_SPONSOR_NAME)
            .expect("Sponsor must be registered");
        assert!(registered.supported);
        assert_eq!(registered.vote, RegisteredFeatureVote::DefaultNo);
    }

    #[test]
    fn cleanup_3_4_matches_pinned_supported_default_no_registration() {
        let registered = REGISTERED_FEATURES
            .iter()
            .find(|registered| registered.name == FIX_CLEANUP_3_4_0_NAME)
            .expect("fixCleanup3_4_0 must be registered");
        assert!(registered.supported);
        assert_eq!(registered.vote, RegisteredFeatureVote::DefaultNo);
    }

    #[test]
    fn retired_amm_fixes_remain_supported_and_obsolete() {
        for name in ["fixAMMOverflowOffer", FIX_AMMV1_1_NAME] {
            let registered = REGISTERED_FEATURES
                .iter()
                .find(|registered| registered.name == name)
                .expect("enabled retired amendments must remain registered");
            assert!(registered.supported);
            assert_eq!(registered.vote, RegisteredFeatureVote::Obsolete);
            assert_eq!(feature_name(&feature_id(name)), Some(name));
        }
    }

    #[test]
    fn feature_name_returns_none_for_unknown_ids() {
        assert_eq!(feature_name(&Uint256::from_array([0xFF; 32])), None);
    }

    #[test]
    fn registered_feature_table_stays_in_sync_with_lookup_helpers() {
        for registered in REGISTERED_FEATURES {
            let expected = feature_id(registered.name);
            assert_eq!(feature_name(&expected), Some(registered.name));
        }
    }

    #[test]
    fn batch_features_match_current_cpp_identifiers() {
        let batch =
            Uint256::from_hex("9F287AED3CDB50A7BD1ACEC24296A30C9B5230CCD136219317AC790E3B884377")
                .expect("expected batch hex should parse");
        let amm =
            Uint256::from_hex("8CC0774A3BF66D1D22E76BBDA8E8A232E6B6313834301B3B23E8601196AE6455")
                .expect("expected amm hex should parse");
        let clawback =
            Uint256::from_hex("56B241D7A43D40354D02A9DC4C8DF5C7A1F930D92A9035C4E12291B3CA3E1C2B")
                .expect("expected clawback hex should parse");
        let token_escrow =
            Uint256::from_hex("138B968F25822EFBF54C00F97031221C47B1EAB8321D93C7C2AEAF85F04EC5DF")
                .expect("expected token escrow hex should parse");
        let fix_inner_obj =
            Uint256::from_hex("C393B3AEEBF575E475F0C60D5E4241B2070CC4D0EB6C4846B1A07508FAEFC485")
                .expect("expected inner object template hex should parse");
        let fix_inner_obj_2 =
            Uint256::from_hex("9196110C23EA879B4229E51C286180C7D02166DA712559F634372F5264D0EC59")
                .expect("expected inner object template2 hex should parse");
        let previous_txn_fix =
            Uint256::from_hex("7BB62DC13EC72B775091E9C71BF8CF97E122647693B50C5E87A80DFD6FCFAC50")
                .expect("expected previous txn fix hex should parse");

        assert_eq!(feature_batch(), batch);
        assert_eq!(feature_name(&batch), Some(FEATURE_BATCH_V1_1_NAME));
        assert_eq!(feature_amm(), amm);
        assert_eq!(feature_name(&amm), Some(FEATURE_AMM_NAME));
        assert_eq!(feature_clawback(), clawback);
        assert_eq!(feature_name(&clawback), Some(FEATURE_CLAWBACK_NAME));
        assert_eq!(feature_token_escrow(), token_escrow);
        assert_eq!(feature_name(&token_escrow), Some(FEATURE_TOKEN_ESCROW_NAME));
        assert_eq!(fix_inner_obj_template(), fix_inner_obj);
        assert_eq!(
            feature_name(&fix_inner_obj),
            Some(FIX_INNER_OBJ_TEMPLATE_NAME)
        );
        assert_eq!(fix_inner_obj_template2(), fix_inner_obj_2);
        assert_eq!(
            feature_name(&fix_inner_obj_2),
            Some(FIX_INNER_OBJ_TEMPLATE2_NAME)
        );
        assert_eq!(fix_previous_txn_id(), previous_txn_fix);
        assert_eq!(
            feature_name(&previous_txn_fix),
            Some(FIX_PREVIOUS_TXN_ID_NAME)
        );
    }

    #[test]
    fn lending_and_single_asset_vault_features_match_current_cpp_identifiers() {
        let lending =
            Uint256::from_hex("565B90CA1AB2B9D42208ED10884188C64F9E19083DECB9634AAF06EB03299509")
                .expect("expected lending protocol hex should parse");
        let single_asset_vault =
            Uint256::from_hex("81BD2619B6B3C8625AC5D0BC01DE17F06C3F0AB95C7C87C93715B87A4FD240D8")
                .expect("expected single asset vault hex should parse");
        let universal_number =
            Uint256::from_hex("2E2FB9CF8A44EB80F4694D38AADAE9B8B7ADAFD2F092E10068E61C98C4F092B0")
                .expect("expected universal number hex should parse");

        assert_eq!(feature_lending_protocol(), lending);
        assert_eq!(feature_name(&lending), Some(FEATURE_LENDING_PROTOCOL_NAME));
        assert_eq!(feature_single_asset_vault(), single_asset_vault);
        assert_eq!(
            feature_name(&single_asset_vault),
            Some(FEATURE_SINGLE_ASSET_VAULT_NAME)
        );
        assert_eq!(feature_universal_number(), universal_number);
        assert_eq!(
            feature_name(&universal_number),
            Some(FEATURE_UNIVERSAL_NUMBER_NAME)
        );
    }

    #[test]
    fn feature_set_behaves_like_a_deduped_feature_collection() {
        let unknown = Uint256::from_array([0x11; 32]);
        let features = FeatureSet::new([feature_xrp_fees(), feature_xrp_fees(), unknown]);

        assert_eq!(features.len(), 2);
        assert!(features.contains(&feature_xrp_fees()));
        assert!(features.contains(&unknown));
        assert!(!features.is_empty());
    }

    #[test]
    fn confidential_support_is_conditioned_on_verified_runtime_crypto() {
        let confidential = RegisteredFeature::new(
            FEATURE_CONFIDENTIAL_TRANSFER_NAME,
            true,
            RegisteredFeatureVote::DefaultNo,
        );
        assert!(!registered_feature_supported_with_confidential_crypto(
            &confidential,
            false
        ));
        assert!(registered_feature_supported_with_confidential_crypto(
            &confidential,
            true
        ));

        let ordinary = RegisteredFeature::new("ordinary", true, RegisteredFeatureVote::DefaultNo);
        assert!(registered_feature_supported_with_confidential_crypto(
            &ordinary, false
        ));
        let unsupported = RegisteredFeature::new(
            FEATURE_CONFIDENTIAL_TRANSFER_NAME,
            false,
            RegisteredFeatureVote::DefaultNo,
        );
        assert!(!registered_feature_supported_with_confidential_crypto(
            &unsupported,
            true
        ));
    }
}
