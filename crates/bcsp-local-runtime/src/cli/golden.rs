//! Golden files of the unit tests, kept with those of the integration tests
//! under `tests/golden/cli/`. Set `BCSP_CLI_GOLDEN_UPDATE=1` to write them
//! again after a deliberate change, and read the difference.

use std::fs;
use std::path::{Path, PathBuf};

use super::output::RELEASE;

pub(crate) fn path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join("cli")
        .join(name)
}

/// Compares `actual` with golden file `name` byte for byte, reading any
/// CRLF a Windows checkout gave the file as LF. The release is written as
/// `<release>` in the file.
pub(crate) fn assert_matches(name: &str, actual: &str) {
    let actual = actual.replace(RELEASE, "<release>");
    let path = path(name);
    if std::env::var_os("BCSP_CLI_GOLDEN_UPDATE").is_some_and(|value| value == "1") {
        fs::create_dir_all(path.parent().expect("a golden folder")).expect("golden folder");
        fs::write(&path, &actual).expect("golden file written");
        return;
    }
    let expected = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .replace("\r\n", "\n");
    if expected != actual {
        let line = expected
            .lines()
            .zip(actual.lines())
            .position(|(left, right)| left != right)
            .map_or_else(
                || "the line counts differ".to_owned(),
                |index| format!("first difference at line {}", index + 1),
            );
        panic!(
            "{name} differs from its golden ({line}); set BCSP_CLI_GOLDEN_UPDATE=1 to rewrite \
             it\n--- actual ---\n{actual}"
        );
    }
}

/// `value` as indented JSON with a final line feed, the form golden files
/// hold.
pub(crate) fn pretty(value: &impl serde::Serialize) -> String {
    let mut text = serde_json::to_string_pretty(value).expect("JSON");
    text.push('\n');
    text
}
