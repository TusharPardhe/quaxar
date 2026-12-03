//! Amendment votes in the wallet database: rippled `createFeatureVotes`,
//! `readAmendments` and `voteAmendment` (src/libxrpl/server/Wallet.cpp).
//!
//! The `FeatureVotes` table is append-only. The newest row for an amendment
//! (highest ROWID) is its current vote. `Veto` holds rippled's integer
//! encoding: -1 obsolete, 0 up (accept), 1 down (reject).

use super::amendment_status::AmendmentVote;
use basics::base_uint::Uint256;
use rusqlite::Connection;

/// Create the `FeatureVotes` table when missing. Returns true when the table
/// already existed (rippled uses this to decide whether config votes are
/// copied into the database or ignored in favour of it).
pub fn create_feature_votes(conn: &Connection) -> Result<bool, String> {
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='FeatureVotes'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("FeatureVotes lookup failed: {error}"))?;
    if count > 0 {
        return Ok(true);
    }
    conn.execute(
        "CREATE TABLE FeatureVotes ( \
         AmendmentHash CHARACTER(64) NOT NULL, \
         AmendmentName TEXT, \
         Veto INTEGER NOT NULL )",
        [],
    )
    .map_err(|error| format!("cannot create FeatureVotes: {error}"))?;
    Ok(false)
}

/// One stored vote: amendment id, stored name, vote.
pub type StoredVote = (Uint256, String, AmendmentVote);

/// The newest vote for each amendment.
pub fn read_amendments(conn: &Connection) -> Result<Vec<StoredVote>, String> {
    let mut statement = conn
        .prepare(
            "SELECT AmendmentHash, AmendmentName, Veto FROM \
             ( SELECT AmendmentHash, AmendmentName, Veto, RANK() OVER \
             ( PARTITION BY AmendmentHash ORDER BY ROWID DESC ) \
             as rnk FROM FeatureVotes ) WHERE rnk = 1",
        )
        .map_err(|error| format!("cannot read FeatureVotes: {error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })
        .map_err(|error| format!("cannot read FeatureVotes: {error}"))?;
    let mut votes = Vec::new();
    for row in rows {
        let (hash, name, vote) = row.map_err(|error| format!("bad FeatureVotes row: {error}"))?;
        let amendment = Uint256::from_hex(&hash)
            .map_err(|_| format!("Invalid amendment ID '{hash}' in wallet.db"))?;
        votes.push((
            amendment,
            name.unwrap_or_default(),
            vote_from_int(vote.unwrap_or(1)),
        ));
    }
    Ok(votes)
}

/// Append a vote row.
pub fn vote_amendment(
    conn: &Connection,
    amendment: &Uint256,
    name: &str,
    vote: AmendmentVote,
) -> Result<(), String> {
    conn.execute(
        "INSERT INTO FeatureVotes (AmendmentHash, AmendmentName, Veto) VALUES (?1, ?2, ?3)",
        rusqlite::params![amendment.to_string(), name, vote_to_int(vote)],
    )
    .map(|_| ())
    .map_err(|error| format!("cannot save amendment vote: {error}"))
}

pub fn vote_to_int(vote: AmendmentVote) -> i64 {
    match vote {
        AmendmentVote::Obsolete => -1,
        AmendmentVote::Up => 0,
        AmendmentVote::Down => 1,
    }
}

pub fn vote_from_int(value: i64) -> AmendmentVote {
    match value {
        -1 => AmendmentVote::Obsolete,
        0 => AmendmentVote::Up,
        _ => AmendmentVote::Down,
    }
}

/// rippled `parseSection` for `[amendments]` / `[veto_amendments]`: each line
/// is `<64 hex amendment id> <name>`. quaxar also accepts a bare id. Lines in
/// another shape are returned as errors so the caller can log them; quaxar's
/// `[amendments]` may also hold feature names used only for a fresh genesis.
pub fn parse_vote_section(lines: &[String]) -> (Vec<(Uint256, String)>, Vec<String>) {
    let mut parsed = Vec::new();
    let mut invalid = Vec::new();
    for line in lines {
        let mut tokens = line.split_whitespace();
        let Some(hex) = tokens.next() else {
            continue;
        };
        match (hex.len() == 64)
            .then(|| Uint256::from_hex(hex).ok())
            .flatten()
        {
            Some(id) => {
                let name = tokens.next().map(ToOwned::to_owned).unwrap_or_else(|| {
                    protocol::feature_name(&id)
                        .map(ToOwned::to_owned)
                        .unwrap_or_default()
                });
                parsed.push((id, name));
            }
            None => invalid.push(line.clone()),
        }
    }
    (parsed, invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amendments::amendment_status::AmendmentStatus;
    use protocol::{REGISTERED_FEATURES, RegisteredFeatureVote, feature_id};
    use quaxar_core::{DatabaseCon, WALLET_DB_INIT};
    use std::sync::Arc;

    fn wallet_db(dir: &std::path::Path) -> Arc<DatabaseCon> {
        Arc::new(
            DatabaseCon::new_at_path(dir, "wallet.db", &[], WALLET_DB_INIT).expect("wallet db"),
        )
    }

    fn feature_with_vote(vote: RegisteredFeatureVote) -> Uint256 {
        let feature = REGISTERED_FEATURES
            .iter()
            .find(|feature| feature.vote == vote && protocol::registered_feature_supported(feature))
            .expect("registered feature with this default vote");
        feature_id(feature.name)
    }

    #[test]
    fn veto_survives_restart_through_wallet_db() {
        let dir = tempfile::tempdir().expect("tempdir");
        let amendment = feature_with_vote(RegisteredFeatureVote::DefaultYes);

        let first = AmendmentStatus::new();
        first
            .load_votes(wallet_db(dir.path()), &[], &[])
            .expect("load");
        assert_eq!(first.vote(amendment), Some(AmendmentVote::Up));
        assert!(first.veto(amendment));
        assert!(!first.veto(amendment), "a second veto changes nothing");

        // A new process reading the same wallet.db keeps the veto.
        let second = AmendmentStatus::new();
        second
            .load_votes(wallet_db(dir.path()), &[], &[])
            .expect("reload");
        assert_eq!(second.vote(amendment), Some(AmendmentVote::Down));

        assert!(second.unveto(amendment));
        let third = AmendmentStatus::new();
        third
            .load_votes(wallet_db(dir.path()), &[], &[])
            .expect("reload");
        assert_eq!(third.vote(amendment), Some(AmendmentVote::Up));
    }

    #[test]
    fn unveto_accepts_a_default_no_amendment_like_rippled() {
        // rippled unVeto sets the vote to Up whenever it is Down; quaxar used
        // to reset to the default vote, so `accept` on a DefaultNo amendment
        // did nothing.
        let amendment = feature_with_vote(RegisteredFeatureVote::DefaultNo);
        let status = AmendmentStatus::new();
        assert_eq!(status.vote(amendment), Some(AmendmentVote::Down));
        assert!(status.unveto(amendment));
        assert_eq!(status.vote(amendment), Some(AmendmentVote::Up));
    }

    #[test]
    fn config_votes_are_copied_once_then_database_wins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let accept = feature_with_vote(RegisteredFeatureVote::DefaultNo);
        let reject = feature_with_vote(RegisteredFeatureVote::DefaultYes);
        let accepted = vec![format!("{accept} SomeName")];
        let vetoed = vec![format!("{reject} OtherName"), "not-a-vote".to_owned()];

        let first = AmendmentStatus::new();
        first
            .load_votes(wallet_db(dir.path()), &accepted, &vetoed)
            .expect("load");
        assert_eq!(first.vote(accept), Some(AmendmentVote::Up));
        assert_eq!(first.vote(reject), Some(AmendmentVote::Down));

        // The table now exists: config sections are ignored, stored votes apply.
        let second = AmendmentStatus::new();
        second
            .load_votes(wallet_db(dir.path()), &[], &[format!("{accept} SomeName")])
            .expect("reload");
        assert_eq!(second.vote(accept), Some(AmendmentVote::Up));
        assert_eq!(second.vote(reject), Some(AmendmentVote::Down));
    }

    #[test]
    fn vote_section_parsing_matches_rippled_shape() {
        let id = feature_with_vote(RegisteredFeatureVote::DefaultYes);
        let (parsed, invalid) =
            parse_vote_section(&[format!("{id} Name"), "AMM".to_owned(), String::new()]);
        assert_eq!(parsed, vec![(id, "Name".to_owned())]);
        assert_eq!(invalid, vec!["AMM".to_owned()]);
    }
}
