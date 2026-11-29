use brigade::render::sync_plan;
use brigade::roster::Roster;
use std::path::Path;

#[test]
fn committed_plugin_files_match_the_roster() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let plan = sync_plan(root, &Roster::built_in(), env!("CARGO_PKG_VERSION")).unwrap();
    let stale: Vec<String> = plan
        .write
        .iter()
        .map(|(path, _)| path.display().to_string())
        .chain(
            plan.remove
                .iter()
                .map(|path| format!("{} (no longer generated)", path.display())),
        )
        .collect();
    assert!(
        stale.is_empty(),
        "out of date, run `cargo run --example generate`: {stale:?}"
    );
}
