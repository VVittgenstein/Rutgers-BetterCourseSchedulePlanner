use std::process::Command;

#[test]
fn missing_public_origin_exits_before_opening_the_production_store() {
    let output = Command::new(env!("CARGO_BIN_EXE_bcsp-server"))
        .env_remove("BCSP_PUBLIC_ORIGIN")
        .env_remove("RUST_LOG")
        .env("BCSP_CI_NO_RUTGERS", "1")
        .env("RBCSP_SKIP_BROWSER_LAUNCH", "1")
        .output()
        .expect("run the server with a missing public origin");
    assert_eq!(output.status.code(), Some(1));
    let log = String::from_utf8(output.stdout).unwrap();
    assert!(
        log.contains(r#""code":"PUBLIC_EXTERNAL_ORIGIN_REQUIRED""#),
        "{log}"
    );
}
