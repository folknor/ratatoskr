//! Export the cargo profile this tool is built with as
//! `HARNESS_BUILD_PROFILE`. `brokkr run --with` builds the peer under the same
//! profile, so `run.toml` can record it without guessing from the peer's
//! path (a brokkr snapshot path carries a digest, not a profile).
//!
//! Cargo's `PROFILE` only says `debug` or `release`, even for custom
//! profiles like `harness`, so the name comes from `OUT_DIR` instead:
//! `<target>/[<triple>/]<profile>/build/<pkg>-<hash>/out`.

fn main() {
    let profile = std::env::var_os("OUT_DIR")
        .and_then(|out| {
            std::path::Path::new(&out)
                .ancestors()
                .nth(3)
                .and_then(|dir| dir.file_name())
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo::rustc-env=HARNESS_BUILD_PROFILE={profile}");
    println!("cargo::rerun-if-changed=build.rs");
}
