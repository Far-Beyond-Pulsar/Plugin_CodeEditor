//! This repository's CI workflow.

/// `setup-rust-toolchain` sets `RUSTFLAGS=-D warnings` unless told otherwise. CI builds the plugin
/// inside Pulsar's workspace, where that also fails on a warning in a path dependency (the UI
/// library), before any of this plugin's code is linted.
#[test]
fn the_toolchain_step_does_not_deny_warnings_in_dependencies() {
    let workflow = include_str!("../.github/workflows/ci.yml");
    let steps: Vec<&str> = workflow
        .split("\n      - ")
        .filter(|s| s.contains("setup-rust-toolchain@"))
        .collect();
    assert!(!steps.is_empty());
    for step in steps {
        assert!(
            step.lines().any(|l| l.trim() == "rustflags: \"\""),
            "{step}"
        );
    }
}
