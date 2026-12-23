//! Brings the plugin's generated files in line with roster.toml and the
//! skills' templates.

#![expect(
    clippy::disallowed_methods,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    reason = "a development tool: it stops at the first thing that goes wrong"
)]

use brigade::render::sync_plan;
use brigade::roster::Roster;
use std::fs;
use std::path::Path;

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let plan = sync_plan(root, &Roster::built_in(), env!("CARGO_PKG_VERSION")).unwrap_or_else(|e| panic!("{e}"));
    for path in plan.remove {
        fs::remove_file(root.join(&path)).expect("stale files are removable");
        println!("removed {}", path.display());
    }
    for (path, contents) in plan.write {
        let full = root.join(&path);
        fs::create_dir_all(full.parent().expect("files live in a directory")).expect("directories are creatable");
        fs::write(&full, contents).expect("files are writable");
        println!("wrote {}", path.display());
    }
}
