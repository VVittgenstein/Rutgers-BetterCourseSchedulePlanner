use std::process::Command;

#[test]
fn server_reports_invalid_configuration_and_exits() {
    assert_invalid_configuration(None);
}

#[test]
fn target_only_performance_log_keeps_startup_errors() {
    assert_invalid_configuration(Some("bcsp_performance=debug"));
}

fn assert_invalid_configuration(filter: Option<&str>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_bcsp-server"));
    child
        .env("BCSP_CI_NO_RUTGERS", "1")
        .env("RBCSP_SKIP_BROWSER_LAUNCH", "1")
        .env("BCSP_PUBLIC_ORIGIN", "http://planner.example.test")
        .env_remove("RUST_LOG");
    if let Some(filter) = filter {
        child.env("RUST_LOG", filter);
    }
    let output = child
        .output()
        .expect("start server with invalid public origin");
    assert_eq!(output.status.code(), Some(1));
    let log = String::from_utf8(output.stdout).expect("UTF-8 server log");
    assert!(
        log.contains(r#""code":"PUBLIC_EXTERNAL_ORIGIN_INVALID""#),
        "{log}"
    );
    assert!(log.contains(r#""level":"ERROR""#), "{log}");
    assert!(!log.contains(r#""target":"#), "{log}");
}
