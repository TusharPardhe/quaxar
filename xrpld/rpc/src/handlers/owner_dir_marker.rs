//! rippled `RPCHelpers.cpp` owner directory marker helpers: `isRelatedToAccount`
//! (#8274), the marker validator for `account_lines`, `account_offers` and
//! `account_channels`, and the 3.5.0 helpers `account_currencies` and
//! `noripple_check` page with (`isOnOwnerDirPage`, `getOwnerDirPage`,
//! `formatAccountMarker`, `ownerDirWalkCharge`; rippled efb3a1eb82).

use basics::base_uint::Uint256;
use protocol::{AccountID, JsonValue, LedgerEntryType, STLedgerEntry, get_field_by_symbol};

use crate::commands::rpc_helpers::{expected_field_error, rpc_error};
use crate::state::context::RpcLoadType;
use crate::status::RpcErrorCode;

/// UINT64 `sf*Node` fields that record a page number in an owner directory.
/// `sfBookNode` and `sfNFTokenOfferNode` are book-directory hints and are
/// deliberately absent; the coverage test below enforces the split.
pub const OWNER_DIR_NODE_FIELDS: [&str; 9] = [
    "sfOwnerNode",
    "sfLowNode",
    "sfHighNode",
    "sfDestinationNode",
    "sfIssuerNode",
    "sfSubjectNode",
    "sfSponseeNode",
    "sfLoanBrokerNode",
    "sfVaultNode",
];

/// rippled `parseAccountMarker`: `<hex key>,<page>`. The page may carry a
/// leading '+', and anything after a second comma is ignored.
pub fn parse_account_marker(marker: &str) -> Option<(Uint256, u64)> {
    let mut parts = marker.splitn(3, ',');
    let (Some(key), Some(hint)) = (parts.next(), parts.next()) else {
        return None;
    };
    let key = Uint256::from_hex(key).ok()?;
    // `str::parse::<u64>` accepts one leading '+', as rippled's
    // `remove_prefix` + `from_chars` does.
    let hint = hint.parse::<u64>().ok()?;
    Some((key, hint))
}

/// rippled `formatAccountMarker`: the marker `parse_account_marker` reads.
pub fn format_account_marker(key: Uint256, page: u64) -> String {
    format!("{key},{page}")
}

/// rippled rpc-spec `marker` validation for account_lines / account_channels
/// (#8573): a non-string marker is "Invalid field 'marker', not string.", one
/// that is not `<hex key>,<hint>` is "Invalid parameters.". Runs before
/// the ledger lookup, so these errors precede lgrNotFound and actNotFound.
pub fn parse_account_marker_param(params: &JsonValue) -> Result<Option<(Uint256, u64)>, JsonValue> {
    let JsonValue::Object(object) = params else {
        return Ok(None);
    };
    let Some(marker) = object.get("marker") else {
        return Ok(None);
    };
    let JsonValue::String(marker) = marker else {
        return Err(expected_field_error("marker", "string"));
    };
    parse_account_marker(marker)
        .map(Some)
        .ok_or_else(|| rpc_error(RpcErrorCode::InvalidParams))
}

/// rippled `getStartHint`: the owner directory page an entry's own node
/// field names for `account_id`. A trust line reads `sfLowNode` or
/// `sfHighNode` for the account's side; anything else reads `sfOwnerNode`.
/// An absent field is page 0.
pub fn get_start_hint(sle: &STLedgerEntry, account_id: AccountID) -> u64 {
    if sle.get_type() == LedgerEntryType::RippleState {
        if sle
            .get_field_amount(get_field_by_symbol("sfLowLimit"))
            .issue()
            .account
            == account_id
        {
            return sle.get_field_u64(get_field_by_symbol("sfLowNode"));
        }
        if sle
            .get_field_amount(get_field_by_symbol("sfHighLimit"))
            .issue()
            .account
            == account_id
        {
            return sle.get_field_u64(get_field_by_symbol("sfHighNode"));
        }
    }

    let owner_node = get_field_by_symbol("sfOwnerNode");
    if !sle.is_field_present(owner_node) {
        return 0;
    }
    sle.get_field_u64(owner_node)
}

/// rippled `isOnOwnerDirPage`: true if `page` of the owner directory exists
/// and lists `key`. `read_owner_dir_page(n)` reads page `n` of the account's
/// owner directory (rippled `keylet::page(ownerDir, n)`).
pub fn is_on_owner_dir_page(
    key: &Uint256,
    page: u64,
    read_owner_dir_page: impl Fn(u64) -> Option<STLedgerEntry>,
) -> bool {
    read_owner_dir_page(page).is_some_and(|dir| {
        dir.get_field_v256(get_field_by_symbol("sfIndexes"))
            .value()
            .contains(key)
    })
}

/// rippled `findOwnerDirPage` (3.5.0): the owner directory page holding
/// `sle`. `get_start_hint`'s page is tried first, which is page 0 for an
/// entry whose node field is absent; then every other present owner
/// directory node field. At most `OWNER_DIR_NODE_FIELDS.len() + 1` reads.
pub fn find_owner_dir_page(
    sle: &STLedgerEntry,
    account_id: AccountID,
    read_owner_dir_page: impl Fn(u64) -> Option<STLedgerEntry>,
) -> Option<u64> {
    let hint = get_start_hint(sle, account_id);
    if is_on_owner_dir_page(sle.key(), hint, &read_owner_dir_page) {
        return Some(hint);
    }
    OWNER_DIR_NODE_FIELDS.iter().find_map(|symbol| {
        let field = get_field_by_symbol(symbol);
        if !sle.is_field_present(field) {
            return None;
        }
        let page = sle.get_field_u64(field);
        (page != hint && is_on_owner_dir_page(sle.key(), page, &read_owner_dir_page))
            .then_some(page)
    })
}

/// rippled `getOwnerDirPage`: like `find_owner_dir_page`, for an entry the
/// caller read from the owner directory. rippled asserts it is found and
/// falls back to page 0.
pub fn get_owner_dir_page(
    sle: &STLedgerEntry,
    account_id: AccountID,
    read_owner_dir_page: impl Fn(u64) -> Option<STLedgerEntry>,
) -> u64 {
    let page = find_owner_dir_page(sle, account_id, read_owner_dir_page);
    debug_assert!(page.is_some(), "entry is not in the owner directory");
    page.unwrap_or(0)
}

/// rippled `isRelatedToAccount`: the marker validator for `account_lines`,
/// `account_offers` and `account_channels`. Since 3.5.0 it finds the page as
/// `get_owner_dir_page` does, so an entry whose node field is absent (page 0)
/// is accepted.
pub fn is_related_to_account(
    sle: &STLedgerEntry,
    account_id: AccountID,
    read_owner_dir_page: impl Fn(u64) -> Option<STLedgerEntry>,
) -> bool {
    find_owner_dir_page(sle, account_id, read_owner_dir_page).is_some()
}

/// rippled `tuning::kOwnerDirWalkMediumEntries`.
pub const OWNER_DIR_WALK_MEDIUM_ENTRIES: usize = 400;

/// rippled `ownerDirWalkCharge`: an `account_currencies` or `noripple_check`
/// walk of at most 400 entries is charged medium, a longer one heavy.
pub fn owner_dir_walk_charge(entries: usize) -> RpcLoadType {
    if entries <= OWNER_DIR_WALK_MEDIUM_ENTRIES {
        RpcLoadType::MediumBurden
    } else {
        RpcLoadType::HeavyBurden
    }
}

/// rippled `forEachItemAfter` over an account's owner directory. Calls `f`
/// with each entry after `after` (or every entry when `after` is zero), in
/// directory order. Stops once `f` has returned `true` `limit` times; a
/// `limit` of zero behaves as one. The hinted page is used only if it holds
/// `after`; otherwise the directory is scanned from page 0. Returns `false`
/// if `after` is non-zero and not in the directory. `f` gets `None` for an
/// index whose entry is missing, as rippled passes a null SLE.
pub fn for_each_owner_dir_item_after(
    after: Uint256,
    hint: u64,
    mut limit: u32,
    read_owner_dir_page: impl Fn(u64) -> Option<STLedgerEntry>,
    read_child_entry: impl Fn(Uint256) -> Option<STLedgerEntry>,
    mut f: impl FnMut(Option<&STLedgerEntry>) -> bool,
) -> bool {
    let indexes = get_field_by_symbol("sfIndexes");
    let index_next = get_field_by_symbol("sfIndexNext");
    let mut current = 0u64;
    let mut found = after.is_zero();
    if !found && is_on_owner_dir_page(&after, hint, &read_owner_dir_page) {
        current = hint;
    }

    loop {
        let Some(dir) = read_owner_dir_page(current) else {
            return found;
        };
        for key in dir.get_field_v256(indexes).value() {
            if !found {
                found = *key == after;
                continue;
            }
            let entry = read_child_entry(*key);
            if f(entry.as_ref()) {
                if limit <= 1 {
                    return true;
                }
                limit -= 1;
            }
        }
        let next = dir.get_field_u64(index_next);
        if next == 0 {
            return found;
        }
        current = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use basics::base_uint::Uint160;
    use protocol::{STVector256, SerializedTypeId, all_sfields, owner_dir_keylet};

    fn page_with(key: Uint256) -> STLedgerEntry {
        let mut page = STLedgerEntry::new(owner_dir_keylet(Uint160::from_array([0x11; 20])));
        let mut indexes = STVector256::with_field(get_field_by_symbol("sfIndexes"));
        indexes.push_back(key);
        page.set_field_v256(get_field_by_symbol("sfIndexes"), indexes);
        page
    }

    /// rippled 3.5.0 efb3a1eb82: `isRelatedToAccount` tries `getStartHint`'s
    /// page first, so an entry with no node field (page 0) is accepted. It
    /// was refused before, because no present node field named a page.
    #[test]
    fn an_entry_without_a_node_field_is_on_page_zero() {
        let account = AccountID::from_array([0x11; 20]);
        let offer = STLedgerEntry::from_type_and_key(
            LedgerEntryType::Offer,
            Uint256::from_array([0x42; 32]),
        );
        let key = *offer.key();
        let pages = |n: u64| (n == 0).then(|| page_with(key));
        assert!(is_related_to_account(&offer, account, pages));
        assert_eq!(find_owner_dir_page(&offer, account, pages), Some(0));
        assert!(!is_related_to_account(&offer, account, |_| None));
    }

    /// A node field other than the start hint, such as `sfDestinationNode`,
    /// is read when the hinted page does not hold the entry.
    #[test]
    fn the_page_is_found_through_another_node_field() {
        let account = AccountID::from_array([0x11; 20]);
        let mut check = STLedgerEntry::from_type_and_key(
            LedgerEntryType::Check,
            Uint256::from_array([0x43; 32]),
        );
        check.set_field_u64(get_field_by_symbol("sfOwnerNode"), 0);
        check.set_field_u64(get_field_by_symbol("sfDestinationNode"), 3);
        let key = *check.key();
        let pages = |n: u64| (n == 3).then(|| page_with(key));
        assert_eq!(get_owner_dir_page(&check, account, pages), 3);
        assert!(is_on_owner_dir_page(&key, 3, pages));
        assert!(!is_on_owner_dir_page(&key, 0, pages));
    }

    #[test]
    fn markers_round_trip_and_accept_one_plus() {
        let key = Uint256::from_array([0xAB; 32]);
        let marker = format_account_marker(key, 7);
        assert_eq!(parse_account_marker(&marker), Some((key, 7)));
        assert_eq!(parse_account_marker(&format!("{key},+7,x")), Some((key, 7)));
        assert_eq!(parse_account_marker(&format!("{key},++7")), None);
        assert_eq!(parse_account_marker(&format!("{key},-7")), None);
        assert_eq!(parse_account_marker(&key.to_string()), None);
    }

    #[test]
    fn owner_dir_walks_over_400_entries_are_heavy() {
        assert_eq!(owner_dir_walk_charge(0), RpcLoadType::MediumBurden);
        assert_eq!(owner_dir_walk_charge(400), RpcLoadType::MediumBurden);
        assert_eq!(owner_dir_walk_charge(401), RpcLoadType::HeavyBurden);
    }

    /// Mirrors rippled `RPCHelpers_test::testOwnerDirNodeFieldsCoverage`:
    /// every UINT64 `sf*Node` field is either an owner-directory page hint
    /// or one of the two book-directory hints.
    #[test]
    fn every_uint64_node_field_is_classified() {
        let book_dir = ["sfBookNode", "sfNFTokenOfferNode"];
        let mut seen = 0;
        for field in all_sfields() {
            let name = field.symbol_name();
            if field.field_type() != SerializedTypeId::UInt64 || !name.ends_with("Node") {
                continue;
            }
            seen += 1;
            assert!(
                OWNER_DIR_NODE_FIELDS.contains(&name) ^ book_dir.contains(&name),
                "{name} must be classified exactly once"
            );
        }
        assert_eq!(seen, OWNER_DIR_NODE_FIELDS.len() + book_dir.len());
    }
}
