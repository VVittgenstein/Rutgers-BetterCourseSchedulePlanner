use std::path::PathBuf;
use std::process::Command;

use bcsp_local_runtime::PreparedLocalRuntime;

fn required_environment(name: &str) -> String {
    std::env::var(name)
        .unwrap_or_else(|_| panic!("{name} is required for the embedded browser test"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the locked Node runtime and a real Chromium-family browser"]
async fn real_browser_loads_embedded_ui_api_and_websocket_from_rust() {
    let node = required_environment("BCSP_NODE_EXECUTABLE");
    let browser = required_environment("BCSP_BROWSER_EXECUTABLE");
    let temp = tempfile::tempdir().unwrap();
    let package_root = temp.path().join("package");
    std::fs::create_dir_all(&package_root).unwrap();
    let executable = package_root.join("RBCSP.exe");
    std::fs::write(&executable, b"test executable anchor").unwrap();

    let runtime = PreparedLocalRuntime::from_executable(executable)
        .unwrap()
        .without_upstream_refresh()
        .start()
        .await
        .unwrap();
    // Chromium-family browsers can write diagnostics next to their temporary profiles.
    let browser_temp = temp.path().join("browser");
    std::fs::create_dir(&browser_temp).unwrap();

    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let frontend = manifest.join("../../frontend");
    let script = frontend.join("tools/verify-embedded-local-runtime.mjs");
    let output = Command::new(node)
        .arg(script)
        .current_dir(frontend)
        .env("TEMP", &browser_temp)
        .env("TMP", &browser_temp)
        .env("TMPDIR", &browser_temp)
        .env("BCSP_EMBEDDED_RUNTIME_URL", runtime.origin())
        .env("BCSP_BROWSER_EXECUTABLE", browser)
        .output();

    runtime.shutdown().await.unwrap();
    temp.close()
        .expect("release browser profiles, diagnostics and SQLite");

    let output = output.expect("run the embedded browser smoke script");
    assert!(
        output.status.success(),
        "browser smoke failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
