//! Scratch directories for unit tests, under the cargo target dir.
//!
//! Resolved at runtime from the test binary's own location
//! (`<target>/<profile>/deps/<bin>`), so the scratch tree follows whatever
//! target dir the build used and never lands in `/tmp`.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Mutex;

static ALLOCATED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// A fresh, empty directory unique to `(module, name)`. Panics if the same
/// pair is requested twice in one process, since two tests sharing a
/// scratch dir would race.
pub(crate) fn scratch(module: &str, name: &str) -> PathBuf {
    let key = format!("{module}/{name}");
    assert!(
        ALLOCATED.lock().unwrap().insert(key.clone()),
        "scratch dir {key} allocated twice"
    );
    let exe = std::env::current_exe().unwrap();
    let profile_dir = exe
        .parent()
        .and_then(std::path::Path::parent)
        .unwrap()
        .to_path_buf();
    let dir = profile_dir
        .join("harness-test-scratch")
        .join(module)
        .join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
