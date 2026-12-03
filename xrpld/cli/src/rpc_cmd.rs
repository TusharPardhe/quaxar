//! `quaxar rpc <method> [params]`: send any RPC method and print the result.

use crate::ui;
use crate::{CliError, EXIT_OK, Rpc, report};

pub fn parse_params(params: Option<&str>) -> Result<Vec<serde_json::Value>, String> {
    let Some(params) = params else {
        return Ok(vec![serde_json::json!({})]);
    };
    let parsed: serde_json::Value =
        serde_json::from_str(params).map_err(|e| format!("invalid JSON params: {e}"))?;
    Ok(match parsed {
        serde_json::Value::Array(values) => values,
        value => vec![value],
    })
}

/// Print the `result` as pretty JSON (compact with `raw`).
pub fn run(rpc: &Rpc, method: &str, params: Option<&str>, raw: bool) -> u8 {
    let params = match parse_params(params) {
        Ok(params) => params,
        Err(error) => return crate::ledger::usage(CliError::usage(error)),
    };
    let result = {
        let _spinner = ui::Spinner::new("Waiting for the node...");
        rpc.call_params(method, params)
    };
    match result {
        Ok(result) => {
            if raw {
                println!("{result}");
            } else {
                ui::print_json(&result);
            }
            EXIT_OK
        }
        Err(error) => report(&error),
    }
}

#[cfg(test)]
mod tests {
    use super::parse_params;

    #[test]
    fn parse_params_defaults_to_single_empty_object() {
        assert_eq!(
            parse_params(None).expect("params"),
            vec![serde_json::json!({})]
        );
    }

    #[test]
    fn parse_params_accepts_object_or_array() {
        assert_eq!(
            parse_params(Some(r#"{"ledger_index":"validated"}"#)).expect("object"),
            vec![serde_json::json!({"ledger_index":"validated"})]
        );
        assert_eq!(
            parse_params(Some(r#"[{"a":1},{"b":2}]"#)).expect("array"),
            vec![serde_json::json!({"a":1}), serde_json::json!({"b":2})]
        );
        assert!(parse_params(Some("{bad")).is_err());
    }
}
