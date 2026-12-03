//! `quaxar version`: build information of this binary.

use crate::{EXIT_OK, ui};

pub fn run() -> u8 {
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let rows = [
        ("version", env!("CARGO_PKG_VERSION")),
        ("commit", env!("QUAXAR_GIT_COMMIT")),
        ("rustc", env!("QUAXAR_RUSTC_VERSION")),
        ("target", env!("TARGET")),
        ("profile", profile),
        ("built", env!("QUAXAR_BUILD_DATE")),
    ];
    if ui::json_mode() {
        let object: serde_json::Map<String, serde_json::Value> = rows
            .iter()
            .map(|(key, value)| ((*key).to_owned(), serde_json::json!(value)))
            .collect();
        ui::print_json(&serde_json::Value::Object(object));
    } else {
        ui::header("quaxar");
        for (key, value) in rows {
            ui::kv(&ui::label_for(key), value);
        }
    }
    EXIT_OK
}
