//! Starting a headless instance that outlives the command that started it.
//!
//! The instance must not hold anything of its caller's. A caller that reads
//! the command's output through a pipe waits for the end of that pipe, and
//! a process created directly by the command line inherits the command
//! line's handles to it on Windows, so the caller would wait for the
//! instance to exit rather than for the command.
//!
//! On Windows the instance is therefore started the way the product already
//! opens the browser: `powershell.exe` runs `Start-Process`, which creates
//! the instance without inheriting any handle and with its console hidden.
//! The command text is a constant; the executable, the package folder and
//! the idle period reach it as environment variables, so no path is ever
//! parsed as PowerShell. `Start-Process` reads `-FilePath` and
//! `-WorkingDirectory` as wildcard patterns, in which `[` and `]` are
//! special, so both values are escaped as patterns first: a package folder
//! named `RBCSP [1]` is then that folder, not one named `RBCSP 1`. Elsewhere
//! the instance is spawned directly with null standard streams, in a process
//! group of its own.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::CliPackage;
use super::output::{CliError, CliErrorCode};
use crate::LocalHeadlessIdleExit;

/// The PowerShell command that starts the instance. Constant: what varies
/// is read from the environment, never spliced in. The two paths pass
/// through `WildcardPattern.Escape`, because `Start-Process` resolves both
/// as wildcard patterns.
#[cfg(any(windows, test))]
pub(crate) const WINDOWS_LAUNCH_SCRIPT: &str = "Start-Process \
     -FilePath ([Management.Automation.WildcardPattern]::Escape($env:RBCSP_CLI_EXE)) \
     -ArgumentList @('serve','--headless','--idle-exit',$env:RBCSP_CLI_IDLE) \
     -WorkingDirectory ([Management.Automation.WildcardPattern]::Escape($env:RBCSP_CLI_ROOT)) \
     -WindowStyle Hidden";

/// No console window for `powershell.exe` itself.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The longest the command line waits for `powershell.exe` to hand the
/// instance over to Windows.
#[cfg(windows)]
const LAUNCHER_WAIT: Duration = Duration::from_secs(15);

/// How the created process is kept apart from the command line that creates
/// it: on Windows, its creation flags.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Detach {
    pub(crate) creation_flags: u32,
}

/// How the created process is kept apart from the command line that creates
/// it: elsewhere, the process group it joins; 0 is a new group of its own.
#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Detach {
    pub(crate) process_group: i32,
}

/// One process to create, described before it is created so the parts can
/// be checked. Its standard streams are always the null device.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LaunchCommand {
    pub(crate) program: OsString,
    pub(crate) args: Vec<OsString>,
    pub(crate) envs: Vec<(OsString, OsString)>,
    pub(crate) current_dir: PathBuf,
    pub(crate) detach: Detach,
    /// Whether the command line waits for the process: the launcher on
    /// Windows, which ends once the instance is created; not the instance
    /// itself elsewhere.
    pub(crate) wait: bool,
}

/// The idle period as `serve --headless --idle-exit` reads it.
pub(crate) fn idle_exit_argument(idle_exit: LocalHeadlessIdleExit) -> String {
    format!("{}s", idle_exit.after().as_secs())
}

/// How the headless instance of the package of `executable` is started.
#[cfg(windows)]
pub(crate) fn headless_launch(
    executable: &Path,
    package_root: &Path,
    idle_exit: LocalHeadlessIdleExit,
) -> LaunchCommand {
    LaunchCommand {
        program: windows_powershell(),
        args: [
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            WINDOWS_LAUNCH_SCRIPT,
        ]
        .into_iter()
        .map(OsString::from)
        .collect(),
        envs: vec![
            ("RBCSP_CLI_EXE".into(), executable.as_os_str().to_owned()),
            ("RBCSP_CLI_ROOT".into(), package_root.as_os_str().to_owned()),
            (
                "RBCSP_CLI_IDLE".into(),
                idle_exit_argument(idle_exit).into(),
            ),
        ],
        current_dir: package_root.to_path_buf(),
        detach: Detach {
            creation_flags: CREATE_NO_WINDOW,
        },
        wait: true,
    }
}

/// How the headless instance of the package of `executable` is started.
#[cfg(not(windows))]
pub(crate) fn headless_launch(
    executable: &Path,
    package_root: &Path,
    idle_exit: LocalHeadlessIdleExit,
) -> LaunchCommand {
    LaunchCommand {
        program: executable.as_os_str().to_owned(),
        args: vec![
            "serve".into(),
            "--headless".into(),
            "--idle-exit".into(),
            idle_exit_argument(idle_exit).into(),
        ],
        envs: Vec::new(),
        current_dir: package_root.to_path_buf(),
        // Out of the caller's process group, so a signal the caller's
        // terminal sends to its foreground group does not end the instance.
        detach: Detach { process_group: 0 },
        wait: false,
    }
}

/// Windows PowerShell from the system folder when it is there, so a file
/// named powershell.exe beside RBCSP.exe is never the one that runs; the
/// ordinary search otherwise.
#[cfg(windows)]
fn windows_powershell() -> OsString {
    if let Some(root) = std::env::var_os("SystemRoot") {
        let path = Path::new(&root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if path.is_file() {
            return path.into_os_string();
        }
    }
    OsString::from("powershell.exe")
}

impl LaunchCommand {
    /// The process, with null standard streams and detached as
    /// [`Self::detach`] says.
    pub(crate) fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .envs(self.envs.iter().map(|(name, value)| (name, value)))
            .current_dir(&self.current_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        apply_detach(&mut command, self.detach);
        command
    }
}

#[cfg(windows)]
fn apply_detach(command: &mut Command, detach: Detach) {
    use std::os::windows::process::CommandExt;

    command.creation_flags(detach.creation_flags);
}

#[cfg(not(windows))]
fn apply_detach(command: &mut Command, detach: Detach) {
    use std::os::unix::process::CommandExt;

    command.process_group(detach.process_group);
}

/// Starts the headless instance of `package` with `idle_exit`, waiting for
/// the launcher no later than `deadline`, the end of the command.
///
/// Success says only that the process was created; whether an instance is
/// running is decided by discovery afterwards. A launcher that cannot be
/// created, or that reports a failure, is INSTANCE_START_FAILED.
pub(crate) fn launch(
    package: &CliPackage,
    idle_exit: LocalHeadlessIdleExit,
    deadline: Instant,
) -> Result<(), CliError> {
    let executable = package.executable()?;
    let root = package.root()?;
    run(&headless_launch(executable, root, idle_exit), deadline)
}

fn run(launch: &LaunchCommand, deadline: Instant) -> Result<(), CliError> {
    let failed = |message: String| CliError::cli(CliErrorCode::InstanceStartFailed, message);
    let mut child = launch.command().spawn().map_err(|error| {
        failed(format!(
            "{} could not be started: {error}",
            Path::new(&launch.program).display()
        ))
    })?;
    if !launch.wait {
        return Ok(());
    }
    match wait_for_launcher(&mut child, launcher_deadline(deadline)) {
        Ok(Some(status)) if status.success() => Ok(()),
        Ok(Some(status)) => Err(failed(format!(
            "{} could not start the instance ({status})",
            Path::new(&launch.program).display()
        ))),
        // Ended at the limit: whether it created the instance first is for
        // discovery to say.
        Ok(None) => Ok(()),
        Err(error) => Err(failed(format!(
            "the launcher could not be watched: {error}"
        ))),
    }
}

/// Waits for the launcher to exit, until `until`. `Some` with its status
/// when it exits in time; `None` when it was still running at `until` and
/// was ended there.
///
/// A launcher is not left behind: it was created with the inheritable
/// handles of this command line, which can include the pipe a caller reads
/// this command's output from, and the caller would then wait for the
/// launcher as well as for the command.
fn wait_for_launcher(
    child: &mut Child,
    until: Instant,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let now = Instant::now();
        if now >= until {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20).min(until - now));
    }
}

#[cfg(windows)]
fn launcher_deadline(deadline: Instant) -> Instant {
    (Instant::now() + LAUNCHER_WAIT).min(deadline)
}

#[cfg(not(windows))]
fn launcher_deadline(deadline: Instant) -> Instant {
    deadline
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle(seconds: u64) -> LocalHeadlessIdleExit {
        LocalHeadlessIdleExit::new(Duration::from_secs(seconds)).unwrap()
    }

    #[test]
    fn the_idle_period_is_passed_in_whole_seconds() {
        assert_eq!(idle_exit_argument(LocalHeadlessIdleExit::default()), "600s");
        assert_eq!(idle_exit_argument(idle(5)), "5s");
        // What the instance reads back is the same period.
        assert_eq!(
            crate::cli::args::parse_duration(&idle_exit_argument(idle(7_200))),
            Ok(Duration::from_secs(7_200))
        );
    }

    #[test]
    fn the_powershell_text_is_a_constant_that_reads_everything_from_the_environment() {
        assert!(!WINDOWS_LAUNCH_SCRIPT.contains(":\\"));
        for name in [
            "$env:RBCSP_CLI_EXE",
            "$env:RBCSP_CLI_IDLE",
            "$env:RBCSP_CLI_ROOT",
        ] {
            assert_eq!(WINDOWS_LAUNCH_SCRIPT.matches(name).count(), 1, "{name}");
        }
        // Both paths are escaped as wildcard patterns before Start-Process
        // resolves them as such.
        assert!(WINDOWS_LAUNCH_SCRIPT.contains(
            "-FilePath ([Management.Automation.WildcardPattern]::Escape($env:RBCSP_CLI_EXE))"
        ));
        assert!(WINDOWS_LAUNCH_SCRIPT.contains(
            "-WorkingDirectory ([Management.Automation.WildcardPattern]::Escape($env:RBCSP_CLI_ROOT))"
        ));
        assert!(WINDOWS_LAUNCH_SCRIPT.contains("-WindowStyle Hidden"));
        assert!(WINDOWS_LAUNCH_SCRIPT.contains("'serve','--headless','--idle-exit'"));
        // Neither redirection nor -NoNewWindow: either would hand the
        // instance this process's console or pipes.
        assert!(!WINDOWS_LAUNCH_SCRIPT.contains("-Redirect"));
        assert!(!WINDOWS_LAUNCH_SCRIPT.contains("-NoNewWindow"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_starts_powershell_with_the_paths_only_in_the_environment() {
        let executable = Path::new(r"C:\Program Files\RBCSP 'quoted' $(x) [1]\RBCSP.exe");
        let root = Path::new(r"C:\Program Files\RBCSP 'quoted' $(x) [1]");
        let launch = headless_launch(executable, root, idle(90));
        assert_eq!(
            Path::new(&launch.program)
                .file_name()
                .map(|name| name.to_ascii_lowercase()),
            Some(OsString::from("powershell.exe"))
        );
        assert_eq!(
            launch.args,
            [
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                WINDOWS_LAUNCH_SCRIPT
            ]
            .map(OsString::from)
            .to_vec()
        );
        for argument in &launch.args {
            let argument = argument.to_string_lossy();
            assert!(!argument.contains("Program Files"), "{argument}");
        }
        assert_eq!(
            launch.envs,
            vec![
                (
                    OsString::from("RBCSP_CLI_EXE"),
                    executable.as_os_str().to_owned()
                ),
                (
                    OsString::from("RBCSP_CLI_ROOT"),
                    root.as_os_str().to_owned()
                ),
                (OsString::from("RBCSP_CLI_IDLE"), OsString::from("90s")),
            ]
        );
        assert_eq!(launch.current_dir, root);
        assert_eq!(
            launch.detach,
            Detach {
                creation_flags: CREATE_NO_WINDOW
            },
            "powershell.exe gets no console window"
        );
        assert!(
            launch.wait,
            "the launcher is waited for; the instance is not"
        );

        let command = launch.command();
        assert_eq!(command.get_program(), launch.program.as_os_str());
        assert_eq!(command.get_args().count(), 4);
        assert_eq!(command.get_current_dir(), Some(root));
        assert_eq!(command.get_envs().count(), 3);
    }

    /// The text run by the real `powershell.exe`, with a batch file standing
    /// in for RBCSP.exe: it records the folder it ran from and its working
    /// folder. The package folder has brackets in its name, and a sibling
    /// those brackets would match as a wildcard.
    #[cfg(windows)]
    #[test]
    fn powershell_starts_the_file_in_a_folder_whose_name_has_brackets() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("ran.txt");
        let written = temp.path().join("ran.tmp");
        for folder in ["RBCSP [1]", "RBCSP 1"] {
            let folder = temp.path().join(folder);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                folder.join("run.bat"),
                format!(
                    "@echo off\r\necho %~dp0^|%CD%> \"{}\"\r\nmove /y \"{}\" \"{}\" >nul\r\n",
                    written.display(),
                    written.display(),
                    marker.display()
                ),
            )
            .unwrap();
        }
        let root = temp.path().join("RBCSP [1]");
        let launch = headless_launch(&root.join("run.bat"), &root, idle(5));
        run(&launch, Instant::now() + Duration::from_secs(30))
            .expect("powershell.exe hands the file over");
        let deadline = Instant::now() + Duration::from_secs(15);
        let text = loop {
            if let Ok(text) = std::fs::read_to_string(&marker) {
                break text;
            }
            assert!(Instant::now() < deadline, "the batch file never ran");
            thread::sleep(Duration::from_millis(50));
        };
        let (ran_from, working) = text.trim().split_once('|').expect("folder|working folder");
        let expected = std::fs::canonicalize(&root).unwrap();
        assert_eq!(std::fs::canonicalize(ran_from).unwrap(), expected, "{text}");
        assert_eq!(std::fs::canonicalize(working).unwrap(), expected, "{text}");
    }

    /// What the created process writes goes nowhere the caller can read:
    /// the same program with its own standard streams prints to them.
    #[cfg(windows)]
    #[test]
    fn the_created_process_writes_nothing_its_creator_can_read() {
        let program = std::env::var_os("ComSpec").unwrap_or_else(|| OsString::from("cmd.exe"));
        let args: Vec<OsString> = [
            "/d", "/c", "echo", "visible", "&", "echo", "visible", "1>&2",
        ]
        .map(OsString::from)
        .to_vec();
        let shown = Command::new(&program).args(&args).output().unwrap();
        assert!(String::from_utf8_lossy(&shown.stdout).contains("visible"));
        assert!(String::from_utf8_lossy(&shown.stderr).contains("visible"));

        let launch = LaunchCommand {
            program,
            args,
            envs: Vec::new(),
            current_dir: std::env::temp_dir(),
            detach: Detach {
                creation_flags: CREATE_NO_WINDOW,
            },
            wait: true,
        };
        let hidden = launch.command().output().unwrap();
        assert!(hidden.status.success());
        assert!(hidden.stdout.is_empty(), "{:?}", hidden.stdout);
        assert!(hidden.stderr.is_empty(), "{:?}", hidden.stderr);
    }

    #[cfg(not(windows))]
    #[test]
    fn elsewhere_the_instance_is_spawned_directly_and_not_waited_for() {
        let executable = Path::new("/opt/rbcsp package/RBCSP.exe");
        let root = Path::new("/opt/rbcsp package");
        let launch = headless_launch(executable, root, idle(90));
        assert_eq!(launch.program, executable.as_os_str());
        assert_eq!(
            launch.args,
            ["serve", "--headless", "--idle-exit", "90s"]
                .map(OsString::from)
                .to_vec()
        );
        assert!(launch.envs.is_empty());
        assert_eq!(launch.detach, Detach { process_group: 0 });
        assert!(!launch.wait);
        let command = launch.command();
        assert_eq!(command.get_program(), executable.as_os_str());
        assert_eq!(command.get_current_dir(), Some(root));
    }

    /// The created process gets null standard streams and a process group
    /// of its own, read back from inside it through /proc.
    #[cfg(target_os = "linux")]
    #[test]
    fn elsewhere_the_created_process_has_null_streams_and_its_own_process_group() {
        let temp = tempfile::tempdir().unwrap();
        let report = temp.path().join("report");
        let launch = LaunchCommand {
            program: OsString::from("/bin/sh"),
            args: vec![
                OsString::from("-c"),
                OsString::from(
                    "echo visible; echo visible >&2; set -- $(cat /proc/$$/stat); echo \"$5 $1\" > \"$0\"",
                ),
                report.clone().into_os_string(),
            ],
            envs: Vec::new(),
            current_dir: temp.path().to_path_buf(),
            detach: Detach { process_group: 0 },
            wait: true,
        };
        let output = launch.command().output().unwrap();
        assert!(output.status.success());
        assert!(output.stdout.is_empty(), "{:?}", output.stdout);
        assert!(output.stderr.is_empty(), "{:?}", output.stderr);
        let text = std::fs::read_to_string(&report).unwrap();
        let mut fields = text.split_whitespace();
        let group = fields.next().expect("the process group");
        let pid = fields.next().expect("the process ID");
        assert_eq!(group, pid, "a group of its own has the process's ID");
    }

    #[test]
    fn a_launcher_that_cannot_be_created_is_a_start_failure() {
        #[cfg(windows)]
        let detach = Detach { creation_flags: 0 };
        #[cfg(not(windows))]
        let detach = Detach { process_group: 0 };
        let launch = LaunchCommand {
            program: OsString::from("rbcsp-launcher-that-does-not-exist-7f3a"),
            args: Vec::new(),
            envs: Vec::new(),
            current_dir: std::env::temp_dir(),
            detach,
            wait: true,
        };
        let error =
            run(&launch, Instant::now() + Duration::from_secs(5)).expect_err("no such program");
        assert_eq!(error.code_name(), "INSTANCE_START_FAILED");
        assert_eq!(
            error.exit(),
            crate::cli::output::ExitStatus::InstanceUnavailable
        );
    }

    #[test]
    fn a_launcher_still_running_at_the_limit_is_ended_rather_than_left_behind() {
        #[cfg(windows)]
        let mut child = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let started = Instant::now();
        let waited = wait_for_launcher(&mut child, Instant::now() + Duration::from_millis(300))
            .expect("the launcher can be watched");
        assert_eq!(waited, None, "it was still running at the limit");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(
            child.try_wait().unwrap().is_some(),
            "the launcher is gone once the wait has given up on it"
        );
    }
}
