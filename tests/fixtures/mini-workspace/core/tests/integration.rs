//! Integration test exercising the `tests/*.rs` harness path.

use mini_workspace_core::greeting;

#[test]
fn integration_greets() {
    assert!(greeting().contains("mini-workspace-core"));
}