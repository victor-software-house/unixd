use std::fs;

use indoc::indoc;
use tempfile::TempDir;

#[expect(
    clippy::expect_used,
    reason = "test fixture helper panics on setup failure"
)]
pub(crate) fn stage_socket_units() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join("tether-v1.socket"), "[Socket]\n").expect("primary");
    fs::write(
        dir.path().join("tether-v1-mcp.socket"),
        indoc! {"
            [Socket]
            Service=tether-v1.service
        "},
    )
    .expect("owned extra");
    fs::write(
        dir.path().join("tether-v1-mcp-v1.socket"),
        indoc! {"
            [Socket]
            Service=tether-v1-mcp-v1.service
        "},
    )
    .expect("sibling service primary");
    dir
}
