//! `quaxar amendments`: list, show and vote on amendments (RPC `feature`).
//!
//! A vote is `feature {"feature": <name or id>, "vetoed": true|false}`
//! (admin only). The node saves it in wallet.db (`FeatureVotes`), so it
//! survives restarts and overrides `[amendments]` / `[veto_amendments]` in
//! the config, which are copied into wallet.db only the first time.

use serde_json::{Value, json};

use crate::ui::{self, Tone};
use crate::{AmendmentsAction, CliError, EXIT_OK, Rpc, VoteDecision, call, report, show};

/// Seconds between the Unix epoch and the XRPL epoch (2000-01-01).
const RIPPLE_EPOCH: i64 = 946_684_800;

/// One amendment from the `feature` response.
#[derive(Debug, Clone, PartialEq)]
pub struct Amendment {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub supported: bool,
    /// accept, reject, obsolete; None when enabled (no vote shown).
    pub vote: Option<String>,
    pub majority: Option<i64>,
    pub count: Option<u64>,
    pub threshold: Option<u64>,
    pub validations: Option<u64>,
}

impl Amendment {
    pub fn from_json(id: &str, value: &Value) -> Self {
        let vote = match value.get("vetoed") {
            Some(Value::Bool(true)) => Some("reject".to_owned()),
            Some(Value::Bool(false)) => Some("accept".to_owned()),
            Some(Value::String(text)) => Some(text.to_ascii_lowercase()),
            _ => None,
        };
        Self {
            id: id.to_owned(),
            name: value["name"].as_str().unwrap_or("").to_owned(),
            enabled: value["enabled"].as_bool().unwrap_or(false),
            supported: value["supported"].as_bool().unwrap_or(false),
            vote,
            majority: value["majority"].as_i64(),
            count: value["count"].as_u64(),
            threshold: value["threshold"].as_u64(),
            validations: value["validations"].as_u64(),
        }
    }

    pub fn display_name(&self) -> String {
        if self.name.is_empty() {
            ui::truncate(&self.id, 16)
        } else {
            self.name.clone()
        }
    }
}

/// Every amendment in a `feature` response, sorted: not yet enabled first,
/// then by name.
pub fn parse_features(result: &Value) -> Vec<Amendment> {
    let mut list: Vec<Amendment> = result["features"]
        .as_object()
        .map(|features| {
            features
                .iter()
                .map(|(id, value)| Amendment::from_json(id, value))
                .collect()
        })
        .unwrap_or_default();
    list.sort_by(|a, b| {
        a.enabled
            .cmp(&b.enabled)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
    list
}

/// The single amendment in a `feature {"feature": X}` response.
pub fn parse_single(result: &Value) -> Option<Amendment> {
    result.as_object()?.iter().find_map(|(id, value)| {
        (id.len() == 64 && value.is_object()).then(|| Amendment::from_json(id, value))
    })
}

pub fn majority_date(majority: i64) -> String {
    chrono::DateTime::from_timestamp(majority + RIPPLE_EPOCH, 0)
        .map(|date| date.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| majority.to_string())
}

fn vote_cell(amendment: &Amendment) -> String {
    match amendment.vote.as_deref() {
        Some("accept") => ui::paint(Tone::Success, "accept"),
        Some("reject") => ui::paint(Tone::Danger, "reject"),
        Some(other) => ui::muted(other),
        None => ui::muted("—"),
    }
}

fn support_text(amendment: &Amendment) -> String {
    match (amendment.majority, amendment.count, amendment.threshold) {
        (Some(majority), _, _) => format!("majority since {}", majority_date(majority)),
        (None, Some(count), Some(threshold)) => format!("{count}/{threshold} votes"),
        (None, Some(count), None) => format!("{count} votes"),
        _ => String::new(),
    }
}

pub fn run(rpc: &Rpc, action: Option<AmendmentsAction>, limit: Option<usize>) -> u8 {
    match action {
        None | Some(AmendmentsAction::List) => list(rpc, limit),
        Some(AmendmentsAction::Show { amendment }) => show_one(rpc, &amendment),
        Some(AmendmentsAction::Vote {
            amendment,
            decision,
        }) => vote(rpc, &amendment, decision),
    }
}

fn list(rpc: &Rpc, limit: Option<usize>) -> u8 {
    show(
        call(rpc, "feature", json!({}), "Fetching amendments..."),
        |result| {
            let amendments = parse_features(result);
            let enabled = amendments.iter().filter(|a| a.enabled).count();
            let supported = amendments.iter().filter(|a| a.supported).count();
            let rejected = amendments
                .iter()
                .filter(|a| a.vote.as_deref() == Some("reject"))
                .count();
            let majority = amendments.iter().filter(|a| a.majority.is_some()).count();
            ui::header_with("Amendments", &format!("{} known", amendments.len()));
            ui::kv("Enabled", &enabled.to_string());
            ui::kv("Not enabled", &(amendments.len() - enabled).to_string());
            ui::kv("Supported", &supported.to_string());
            ui::kv("Not supported", &(amendments.len() - supported).to_string());
            ui::kv("Voting reject", &rejected.to_string());
            ui::kv("With majority", &majority.to_string());
            if amendments.iter().any(|a| a.enabled && !a.supported) {
                ui::gap();
                ui::status_line(
                    Tone::Danger,
                    "Unsupported amendment enabled",
                    "upgrade quaxar or the node will be amendment blocked",
                );
            }
            ui::gap();
            let shown = ui::apply_limit(amendments.len(), limit);
            let mut table = ui::table(["Name", "ID", "Enabled", "Supported", "Vote", "Support"]);
            for amendment in amendments.iter().take(shown) {
                table.add_row(vec![
                    amendment.display_name(),
                    amendment.id.chars().take(8).collect(),
                    if amendment.enabled {
                        ui::paint(Tone::Success, "yes")
                    } else {
                        "no".to_owned()
                    },
                    if amendment.supported {
                        "yes".to_owned()
                    } else {
                        ui::paint(Tone::Warning, "no")
                    },
                    vote_cell(amendment),
                    support_text(amendment),
                ]);
            }
            ui::print_table(&table);
            ui::limit_note(shown, amendments.len());
            ui::gap();
            ui::note("vote with `quaxar amendments vote <name> accept|reject`");
        },
    )
}

fn render_detail(amendment: &Amendment) {
    ui::header(&amendment.display_name());
    ui::kv("ID", &amendment.id);
    ui::kv_tone(
        "Enabled",
        if amendment.enabled { "yes" } else { "no" },
        if amendment.enabled {
            Tone::Success
        } else {
            Tone::Muted
        },
    );
    ui::kv("Supported", if amendment.supported { "yes" } else { "no" });
    ui::kv("This node votes", &vote_cell(amendment));
    if let Some(count) = amendment.count {
        ui::kv("Trusted votes", &count.to_string());
    }
    if let Some(threshold) = amendment.threshold {
        ui::kv("Votes needed", &threshold.to_string());
    }
    if let Some(validations) = amendment.validations {
        ui::kv("Validations", &validations.to_string());
    }
    if let Some(majority) = amendment.majority {
        ui::kv("Majority since", &majority_date(majority));
        ui::kv(
            "Activates around",
            &majority_date(majority + 14 * 24 * 3600),
        );
    }
}

fn show_one(rpc: &Rpc, name: &str) -> u8 {
    show(
        call(rpc, "feature", json!({"feature": name}), "Fetching..."),
        |result| match parse_single(result) {
            Some(amendment) => render_detail(&amendment),
            None => ui::tree(result),
        },
    )
}

/// Before/after text for a vote.
pub fn vote_change(before: Option<&str>, after: Option<&str>) -> String {
    let show = |vote: Option<&str>| vote.unwrap_or("none").to_owned();
    if before == after {
        format!("vote unchanged: {}", show(after))
    } else {
        format!("vote changed: {} → {}", show(before), show(after))
    }
}

fn vote(rpc: &Rpc, name: &str, decision: VoteDecision) -> u8 {
    let before = match call(rpc, "feature", json!({"feature": name}), "Fetching...") {
        Ok(result) => parse_single(&result),
        Err(error) => return report(&error),
    };
    if before
        .as_ref()
        .is_some_and(|a| a.vote.as_deref() == Some("obsolete"))
    {
        return report(&CliError::new(format!(
            "{name} is obsolete; its vote cannot be changed"
        )));
    }
    let vetoed = decision == VoteDecision::Reject;
    let result = match call(
        rpc,
        "feature",
        json!({"feature": name, "vetoed": vetoed}),
        "Voting...",
    ) {
        Ok(result) => result,
        Err(error) => return report(&error),
    };
    let after = parse_single(&result);
    let validator = rpc
        .call("server_info", json!({}))
        .ok()
        .and_then(|info| {
            info["info"]["pubkey_validator"]
                .as_str()
                .map(ToOwned::to_owned)
        })
        .filter(|key| key != "none");

    let before_vote = before.as_ref().and_then(|a| a.vote.clone());
    let after_vote = after.as_ref().and_then(|a| a.vote.clone());
    if ui::json_mode() {
        ui::print_json(&json!({
            "amendment": after.as_ref().map(|a| a.id.clone()),
            "name": after.as_ref().map(|a| a.name.clone()),
            "before": before_vote,
            "after": after_vote,
            "changed": before_vote != after_vote,
            "validator": validator.is_some(),
            "result": result,
        }));
        return EXIT_OK;
    }
    let label = after
        .as_ref()
        .map_or_else(|| name.to_owned(), Amendment::display_name);
    if after.as_ref().is_some_and(|a| a.enabled) {
        ui::success(&format!(
            "{label} is already enabled on the ledger; votes no longer matter"
        ));
        return EXIT_OK;
    }
    ui::success(&format!(
        "{label}: {}",
        vote_change(before_vote.as_deref(), after_vote.as_deref())
    ));
    ui::gap();
    if after.as_ref().is_some_and(|a| !a.supported) {
        ui::note("this build does not support the amendment, so it never votes for it");
    }
    if validator.is_none() {
        ui::warn("this node is not a validator: its vote is not sent to the network");
    }
    ui::note(
        "saved in wallet.db; it survives restarts and overrides [amendments] / [veto_amendments] in the config",
    );
    EXIT_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response() -> Value {
        json!({"features": {
            "B".repeat(64): {"name": "Zeta", "enabled": true, "supported": true},
            "A".repeat(64): {"name": "AMM", "enabled": false, "supported": true, "vetoed": false, "count": 20, "threshold": 28, "validations": 35},
            "C".repeat(64): {"name": "Old", "enabled": false, "supported": true, "vetoed": "Obsolete"},
            "D".repeat(64): {"name": "beta", "enabled": false, "supported": false, "vetoed": true, "majority": 800000000},
        }})
    }

    #[test]
    fn features_are_all_listed_and_sorted() {
        let list = parse_features(&response());
        assert_eq!(list.len(), 4, "no amendment is dropped");
        let names: Vec<_> = list.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["AMM", "beta", "Old", "Zeta"]);
        assert_eq!(list[0].vote.as_deref(), Some("accept"));
        assert_eq!(list[1].vote.as_deref(), Some("reject"));
        assert_eq!(list[2].vote.as_deref(), Some("obsolete"));
        assert_eq!(list[3].vote, None);
        assert_eq!(support_text(&list[0]), "20/28 votes");
        assert!(support_text(&list[1]).starts_with("majority since 2025-"));
    }

    #[test]
    fn single_feature_reply() {
        let reply = json!({"A".repeat(64): {"name": "AMM", "enabled": false, "supported": true, "vetoed": true}, "majority": 5});
        let amendment = parse_single(&reply).expect("one amendment");
        assert_eq!(amendment.name, "AMM");
        assert_eq!(amendment.vote.as_deref(), Some("reject"));
    }

    #[test]
    fn vote_change_text() {
        assert_eq!(
            vote_change(Some("reject"), Some("accept")),
            "vote changed: reject → accept"
        );
        assert_eq!(
            vote_change(Some("accept"), Some("accept")),
            "vote unchanged: accept"
        );
    }
}
