use std::time::Duration;

use dx_sandbox::Bubblewrap;

#[path = "support/codemode.rs"]
mod codemode_fixture;

#[tokio::test]
async fn missing_bubblewrap_does_not_run_the_worker() {
    let sandbox = Bubblewrap::new("/no-such-codemode-bwrap");
    let child = sandbox
        .spawn_codemode(&std::env::current_exe().unwrap())
        .await
        .unwrap()
        .child;
    let output = child.wait_with_output().await.unwrap();

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[tokio::test]
async fn launches_static_probe_with_no_host_root_or_environment() {
    let Some(probe) = codemode_fixture::fixture("DX_TEST_CODEMODE_PROBE") else {
        return;
    };
    let Some(sandbox) = codemode_fixture::backend_or_skip().await else {
        return;
    };

    let child = sandbox.spawn_codemode(&probe).await.unwrap().child;
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();

    assert!(output.status.success(), "probe failed: {}", output.status);
    assert_eq!(output.stdout, b"isolated worker probe passed\n");
}
