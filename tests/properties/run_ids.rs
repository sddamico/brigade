//! Run ids as they come in from a command line, an MCP call or a state file.
//! One names a directory brigade reads, writes and deletes, so it must never
//! lead outside the runs directory.

use brigade_backend::runs::RunRecord;
use brigade_domain::run_id::RunId;
use proptest::prelude::*;
use std::path::{Component, Path};

/// A run.json as brigade stores one, but for its id.
const STORED_RUN: &str = include_str!("../fixtures/stored/run/waiting.json");

/// Ids, and what an id with something wrong with it looks like.
fn text() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        3 => "[a-z][a-z0-9-]{0,8}",
        3 => "[0-9a-f]{6}",
        1 => "[0-9a-fA-F]{5,7}",
        1 => prop::sample::select(vec!["/", "..", ".", "\\", "\0", "\n", " ", "~", "-", "é", "٣"]).prop_map(String::from),
        1 => any::<String>(),
    ];
    prop_oneof![
        prop::collection::vec(piece, 0..4).prop_map(|pieces| pieces.join("-")),
        "\\PC{0,3}[a-z][a-z0-9-]{0,8}-[0-9a-f]{6}\\PC{0,3}",
        (
            "[a-z][a-z0-9-]{0,8}-[0-9a-f]{6}",
            any::<char>(),
            any::<prop::sample::Index>()
        )
            .prop_map(|(mut id, c, at)| {
                id.insert(at.index(id.len() + 1), c);
                id
            }),
    ]
}

proptest! {
    #[test]
    fn a_run_id_only_ever_names_a_directory_right_inside_the_runs_directory(text in text()) {
        if let Ok(id) = RunId::parse(&text) {
            prop_assert_eq!(id.as_str(), &text);
            let named: Vec<Component> = Path::new(id.as_str()).components().collect();
            prop_assert_eq!(named, [Component::Normal(text.as_ref())]);
            prop_assert!(text.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'), "{:?}", text);
        }
    }

    #[test]
    fn every_way_in_takes_the_same_ids(text in text()) {
        let parsed = RunId::parse(&text);
        let mut stored: serde_json::Value = serde_json::from_str(STORED_RUN).unwrap();
        stored["id"] = text.into();
        let read = serde_json::from_value::<RunRecord>(stored.clone()).ok();
        prop_assert_eq!(read.as_ref().map(|run| &run.id), parsed.as_ref().ok());
        if let Some(run) = read {
            prop_assert_eq!(serde_json::to_value(&run).unwrap(), stored);
        }
    }

    #[test]
    fn an_agents_name_and_a_token_are_a_run_id(agent in "[a-z][a-z0-9-]{0,20}", token in 0..=0xff_ffff_u32) {
        let id = format!("{agent}-{token:06x}");
        prop_assert_eq!(RunId::parse(&id).map(String::from), Ok(id));
    }
}
