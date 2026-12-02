use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::{LOCAL_DATA_DIRECTORY_NAME, LocalRuntimePaths};

pub const LOCAL_INSTANCE_LOCK_FILE_NAME: &str = "rbcsp.instance.lock";

const MAX_LOCK_CONTENT_BYTES: u64 = 128;
const HEALTH_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const HEALTH_IO_TIMEOUT: Duration = Duration::from_millis(500);
const DISCOVERY_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// The result of atomically claiming the package-local process slot.
///
/// A secondary process gets no storage or scheduler handles. It can only read
/// and health-check the URL published by the process that owns the lock.
pub enum LocalInstanceClaim {
    Primary(PrimaryInstanceLease),
    Secondary(ExistingLocalInstance),
}

impl LocalInstanceClaim {
    pub fn acquire(paths: &LocalRuntimePaths) -> Result<Self, LocalInstanceError> {
        let lock_path = checked_lock_path(paths)?;
        match try_acquire_primary(&lock_path)? {
            Some(file) => Ok(Self::Primary(PrimaryInstanceLease {
                file: Some(file),
                lock_path,
            })),
            None => Ok(Self::Secondary(ExistingLocalInstance { lock_path })),
        }
    }
}

/// An OS-owned first-instance lease.
///
/// On Windows, the open handle denies other writers and the operating system
/// releases that ownership if the process crashes. The file itself is only a
/// small rendezvous record and is not the source of ownership.
pub struct PrimaryInstanceLease {
    file: Option<File>,
    lock_path: PathBuf,
}

impl PrimaryInstanceLease {
    pub fn publish_browser_url(
        &mut self,
        browser_url: &str,
    ) -> Result<LoopbackBrowserUrl, LocalInstanceError> {
        let browser_url = LoopbackBrowserUrl::parse(browser_url)?;
        let file = self
            .file
            .as_mut()
            .ok_or(LocalInstanceError::LeaseReleased)?;
        file.set_len(0)
            .map_err(LocalInstanceError::WriteLockRecord)?;
        file.write_all(browser_url.as_str().as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.flush())
            .and_then(|()| file.sync_all())
            .map_err(LocalInstanceError::WriteLockRecord)?;
        Ok(browser_url)
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }
}

impl Drop for PrimaryInstanceLease {
    fn drop(&mut self) {
        #[cfg(windows)]
        drop(self.file.take());
        let _ = fs::remove_file(&self.lock_path);
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExistingLocalInstance {
    lock_path: PathBuf,
}

impl ExistingLocalInstance {
    pub fn wait_for_healthy_browser_url(
        &self,
        timeout: Duration,
    ) -> Result<LoopbackBrowserUrl, LocalInstanceError> {
        let started = Instant::now();
        loop {
            if let Ok(browser_url) = read_browser_url(&self.lock_path)
                && browser_url.is_healthy()
            {
                return Ok(browser_url);
            }
            if started.elapsed() >= timeout {
                return Err(LocalInstanceError::ExistingInstanceUnavailable);
            }
            thread::sleep(DISCOVERY_RETRY_INTERVAL.min(timeout.saturating_sub(started.elapsed())));
        }
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoopbackBrowserUrl {
    value: String,
    port: u16,
}

impl LoopbackBrowserUrl {
    pub fn parse(value: &str) -> Result<Self, LocalInstanceError> {
        let port_text = value
            .strip_prefix("http://127.0.0.1:")
            .and_then(|value| value.strip_suffix('/'))
            .ok_or(LocalInstanceError::InvalidBrowserUrl)?;
        if port_text.is_empty()
            || !port_text.bytes().all(|value| value.is_ascii_digit())
            || (port_text.len() > 1 && port_text.starts_with('0'))
        {
            return Err(LocalInstanceError::InvalidBrowserUrl);
        }
        let port = port_text
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or(LocalInstanceError::InvalidBrowserUrl)?;
        if value != format!("http://127.0.0.1:{port}/") {
            return Err(LocalInstanceError::InvalidBrowserUrl);
        }
        Ok(Self {
            value: value.to_owned(),
            port,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.value
    }

    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Whether something at this URL answers `GET /` with a 200, within half a
    /// second. A runtime that answers is serving; this does not say which
    /// runtime it is.
    pub(crate) fn is_healthy(&self) -> bool {
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.port);
        let Ok(mut stream) = TcpStream::connect_timeout(&address.into(), HEALTH_CONNECT_TIMEOUT)
        else {
            return false;
        };
        if stream.set_read_timeout(Some(HEALTH_IO_TIMEOUT)).is_err()
            || stream.set_write_timeout(Some(HEALTH_IO_TIMEOUT)).is_err()
        {
            return false;
        }
        let request = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            self.port
        );
        if stream.write_all(request.as_bytes()).is_err() || stream.flush().is_err() {
            return false;
        }
        let mut prefix = [0_u8; 17];
        let mut read = 0;
        while read < prefix.len() {
            match stream.read(&mut prefix[read..]) {
                Ok(0) => break,
                Ok(count) => read += count,
                Err(_) => return false,
            }
        }
        prefix.get(..12) == Some(b"HTTP/1.1 200")
    }
}

impl std::fmt::Display for LoopbackBrowserUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

fn checked_lock_path(paths: &LocalRuntimePaths) -> Result<PathBuf, LocalInstanceError> {
    fs::create_dir_all(paths.data_directory()).map_err(LocalInstanceError::CreateDataDirectory)?;
    let canonical_data = paths
        .data_directory()
        .canonicalize()
        .map_err(LocalInstanceError::CanonicalizeDataDirectory)?;
    if canonical_data.parent() != Some(paths.package_root())
        || canonical_data.file_name().and_then(|name| name.to_str())
            != Some(LOCAL_DATA_DIRECTORY_NAME)
    {
        return Err(LocalInstanceError::DataDirectoryEscapesPackageRoot);
    }
    let lock_path = canonical_data.join(LOCAL_INSTANCE_LOCK_FILE_NAME);
    match fs::symlink_metadata(&lock_path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            Err(LocalInstanceError::InvalidLockTarget)
        }
        Ok(_) => Ok(lock_path),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(lock_path),
        Err(source) => Err(LocalInstanceError::InspectLockTarget(source)),
    }
}

#[cfg(windows)]
fn try_acquire_primary(lock_path: &Path) -> Result<Option<File>, LocalInstanceError> {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;

    let result = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ)
        .open(lock_path);
    match result {
        Ok(file) => {
            file.set_len(0)
                .map_err(LocalInstanceError::WriteLockRecord)?;
            file.sync_all()
                .map_err(LocalInstanceError::WriteLockRecord)?;
            Ok(Some(file))
        }
        Err(source)
            if matches!(
                source.raw_os_error(),
                Some(ERROR_SHARING_VIOLATION) | Some(ERROR_LOCK_VIOLATION)
            ) =>
        {
            Ok(None)
        }
        Err(source) => Err(LocalInstanceError::AcquireLock(source)),
    }
}

#[cfg(not(windows))]
fn try_acquire_primary(lock_path: &Path) -> Result<Option<File>, LocalInstanceError> {
    match OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(lock_path)
    {
        Ok(file) => {
            file.try_lock()
                .map_err(|e| LocalInstanceError::AcquireLock(e.into()))?;
            Ok(Some(file))
        }
        Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
        Err(source) => Err(LocalInstanceError::AcquireLock(source)),
    }
}

/// Reuse only the exact, unlocked record checked to belong to a different installation.
#[cfg(unix)]
pub(crate) fn reclaim_foreign(
    paths: &LocalRuntimePaths,
    expected: &LoopbackBrowserUrl,
    deadline: Instant,
) -> Result<Option<PrimaryInstanceLease>, LocalInstanceError> {
    use std::os::unix::fs::MetadataExt;
    let path = checked_lock_path(paths)?;
    let mut file = match OpenOptions::new().read(true).write(true).open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(LocalInstanceError::AcquireLock(e)),
    };
    if file.try_lock().is_err() {
        return Ok(None);
    }
    let opened = file
        .metadata()
        .map_err(LocalInstanceError::InspectLockTarget)?;
    let current = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(LocalInstanceError::InspectLockTarget(e)),
    };
    if (opened.dev(), opened.ino()) != (current.dev(), current.ino()) {
        return Ok(None);
    }
    let mut content = Vec::new();
    (&mut file)
        .take(MAX_LOCK_CONTENT_BYTES + 1)
        .read_to_end(&mut content)
        .map_err(LocalInstanceError::ReadLockRecord)?;
    if content != format!("{}\n", expected.as_str()).as_bytes()
        || !crate::cli::foreign_package(expected, paths, deadline)
    {
        return Ok(None);
    }
    file.set_len(0)
        .map_err(LocalInstanceError::WriteLockRecord)?;
    std::io::Seek::rewind(&mut file).map_err(LocalInstanceError::WriteLockRecord)?;
    Ok(Some(PrimaryInstanceLease {
        file: Some(file),
        lock_path: path,
    }))
}

/// What a package's instance record says, read without claiming anything.
///
/// A client asks this before it talks to a runtime, and asking must not change
/// what it asks about: no data directory is created, no lock is taken, no
/// database is opened. A record a starting runtime is still writing is
/// reported as it stands, not waited for, so `Empty` and `Invalid` can each be
/// a moment in a healthy start-up as well as a lasting fault.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum LocalInstanceRecord {
    /// No data directory, or no record in it: no process owns this package.
    Absent,
    /// The record exists and holds nothing. A runtime truncates it when it
    /// takes the package and writes its URL once it is serving.
    Empty,
    /// The record is not one canonical loopback URL and a line feed, could not
    /// be read, or is not a regular file in a real data directory.
    Invalid,
    /// The record names this URL. Whether anything answers there is a
    /// separate question; see [`LoopbackBrowserUrl::is_healthy`].
    Published(LoopbackBrowserUrl),
}

/// Reads the instance record of the package `paths` names.
///
/// Read-only by construction: it never calls [`LocalInstanceClaim::acquire`]
/// or the directory preparation that goes with it. On Windows the record is
/// opened for reading while sharing read, write and delete access: the
/// runtime that owns the package keeps it open for writing, and removes it
/// as it exits -- a client polling for that removal must not be what makes
/// it fail.
pub(crate) fn read_local_instance_record(paths: &LocalRuntimePaths) -> LocalInstanceRecord {
    // `symlink_metadata`, as the claim does: a data directory or record that
    // is a link would lead outside the package, and a runtime refuses to
    // start on one, so it is never a record a runtime wrote.
    match fs::symlink_metadata(paths.data_directory()) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return LocalInstanceRecord::Invalid,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return LocalInstanceRecord::Absent;
        }
        Err(_) => return LocalInstanceRecord::Invalid,
    }
    let lock_path = paths.data_directory().join(LOCAL_INSTANCE_LOCK_FILE_NAME);
    match fs::symlink_metadata(&lock_path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => return LocalInstanceRecord::Invalid,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return LocalInstanceRecord::Absent;
        }
        Err(_) => return LocalInstanceRecord::Invalid,
    }
    let bytes = match open_lock_record_for_discovery(&lock_path).and_then(read_lock_record) {
        Ok(bytes) => bytes,
        // Removed between the check and the open: the runtime exited.
        Err(LocalInstanceError::ReadLockRecord(source))
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            return LocalInstanceRecord::Absent;
        }
        Err(_) => return LocalInstanceRecord::Invalid,
    };
    if bytes.is_empty() {
        return LocalInstanceRecord::Empty;
    }
    match parse_lock_record(bytes) {
        Ok(browser_url) => LocalInstanceRecord::Published(browser_url),
        Err(_) => LocalInstanceRecord::Invalid,
    }
}

pub(crate) fn read_browser_url(lock_path: &Path) -> Result<LoopbackBrowserUrl, LocalInstanceError> {
    parse_lock_record(read_lock_record(open_lock_record_for_read(lock_path)?)?)
}

/// At most one byte more than a valid record, so an oversized one is seen
/// without reading all of it.
fn read_lock_record(mut file: File) -> Result<Vec<u8>, LocalInstanceError> {
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(MAX_LOCK_CONTENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(LocalInstanceError::ReadLockRecord)?;
    Ok(bytes)
}

fn parse_lock_record(mut bytes: Vec<u8>) -> Result<LoopbackBrowserUrl, LocalInstanceError> {
    if bytes.len() as u64 > MAX_LOCK_CONTENT_BYTES
        || bytes.last() != Some(&b'\n')
        || bytes[..bytes.len().saturating_sub(1)].contains(&b'\n')
        || bytes.contains(&b'\r')
    {
        return Err(LocalInstanceError::InvalidLockRecord);
    }
    bytes.pop();
    let value = String::from_utf8(bytes).map_err(|_| LocalInstanceError::InvalidLockRecord)?;
    LoopbackBrowserUrl::parse(&value)
}

#[cfg(windows)]
fn open_lock_record_for_read(lock_path: &Path) -> Result<File, LocalInstanceError> {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;

    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(lock_path)
        .map_err(LocalInstanceError::ReadLockRecord)
}

#[cfg(not(windows))]
fn open_lock_record_for_read(lock_path: &Path) -> Result<File, LocalInstanceError> {
    File::open(lock_path).map_err(LocalInstanceError::ReadLockRecord)
}

/// Opens the record for [`read_local_instance_record`].
///
/// Unlike [`open_lock_record_for_read`], this also shares DELETE access. The
/// runtime removes its record as it exits, once, ignoring a failure, and
/// Windows refuses that removal while any handle that withholds delete
/// sharing is open. A client polling for the removal can hold its handle at
/// that moment, which would leave a stale record behind.
#[cfg(windows)]
fn open_lock_record_for_discovery(lock_path: &Path) -> Result<File, LocalInstanceError> {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;

    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(lock_path)
        .map_err(LocalInstanceError::ReadLockRecord)
}

/// Opens the record for [`read_local_instance_record`]. An open file never
/// keeps a removal from succeeding here.
#[cfg(not(windows))]
fn open_lock_record_for_discovery(lock_path: &Path) -> Result<File, LocalInstanceError> {
    File::open(lock_path).map_err(LocalInstanceError::ReadLockRecord)
}

#[derive(Debug, Error)]
pub enum LocalInstanceError {
    #[error("failed to create the package-local data directory for the instance lock")]
    CreateDataDirectory(#[source] std::io::Error),
    #[error("failed to canonicalize the package-local data directory for the instance lock")]
    CanonicalizeDataDirectory(#[source] std::io::Error),
    #[error("the instance lock data directory escaped the package root")]
    DataDirectoryEscapesPackageRoot,
    #[error("failed to inspect the package-local instance lock")]
    InspectLockTarget(#[source] std::io::Error),
    #[error("the package-local instance lock target is not a regular file")]
    InvalidLockTarget,
    #[error("failed to acquire the package-local instance lock")]
    AcquireLock(#[source] std::io::Error),
    #[error("the primary instance lease was already released")]
    LeaseReleased,
    #[error("failed to write the package-local instance record")]
    WriteLockRecord(#[source] std::io::Error),
    #[error("failed to read the package-local instance record")]
    ReadLockRecord(#[source] std::io::Error),
    #[error("the package-local instance record is malformed")]
    InvalidLockRecord,
    #[error("the published browser URL is not a canonical IPv4 loopback URL")]
    InvalidBrowserUrl,
    #[error("the existing local instance did not publish a healthy browser URL")]
    ExistingInstanceUnavailable,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An unpacked package: the executable and nothing else. The directory
    /// is returned so it outlives the test's reads.
    fn package() -> (tempfile::TempDir, LocalRuntimePaths) {
        let temp = tempfile::tempdir().expect("temporary package directory");
        let executable = temp.path().join("RBCSP.exe");
        fs::write(&executable, b"test executable").expect("test executable");
        let paths = LocalRuntimePaths::from_executable(executable).expect("package paths");
        (temp, paths)
    }

    fn lock_path(paths: &LocalRuntimePaths) -> PathBuf {
        paths.data_directory().join(LOCAL_INSTANCE_LOCK_FILE_NAME)
    }

    fn write_record(paths: &LocalRuntimePaths, bytes: &[u8]) {
        fs::create_dir_all(paths.data_directory()).expect("data directory");
        fs::write(lock_path(paths), bytes).expect("instance record");
    }

    #[cfg(windows)]
    fn create_file_symlink(source: &Path, target: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_file(source, target)
    }

    #[cfg(not(windows))]
    fn create_file_symlink(source: &Path, target: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(source, target)
    }

    #[test]
    fn a_package_that_never_ran_has_no_instance_and_gains_no_data_directory() {
        let (_temp, paths) = package();
        assert_eq!(
            read_local_instance_record(&paths),
            LocalInstanceRecord::Absent
        );
        // Asking is not starting: a client that only looked must leave the
        // package exactly as it found it.
        assert!(!paths.data_directory().exists());
    }

    #[test]
    fn a_data_directory_without_a_record_has_no_instance() {
        let (_temp, paths) = package();
        fs::create_dir_all(paths.data_directory()).unwrap();
        assert_eq!(
            read_local_instance_record(&paths),
            LocalInstanceRecord::Absent
        );
        assert!(!lock_path(&paths).exists());
    }

    #[test]
    fn an_empty_record_is_told_apart_from_a_malformed_one() {
        let (_temp, paths) = package();
        write_record(&paths, b"");
        assert_eq!(
            read_local_instance_record(&paths),
            LocalInstanceRecord::Empty
        );
    }

    #[test]
    fn a_record_that_is_not_one_canonical_url_line_is_invalid() {
        let (_temp, paths) = package();
        let oversized = format!("http://127.0.0.1:49152/{}\n", "a".repeat(200));
        let contents: [&[u8]; 9] = [
            // Written but not yet terminated: a runtime between its two writes.
            b"http://127.0.0.1:49152/",
            b"\n",
            b"http://127.0.0.1:49152/\r\n",
            b"http://127.0.0.1:49152/\n\n",
            b"http://localhost:49152/\n",
            b"http://127.0.0.1:0/\n",
            b"http://127.0.0.1:49152/?session=x\n",
            b"\xff\xfe\n",
            oversized.as_bytes(),
        ];
        for content in contents {
            write_record(&paths, content);
            assert_eq!(
                read_local_instance_record(&paths),
                LocalInstanceRecord::Invalid,
                "{:?}",
                String::from_utf8_lossy(content)
            );
        }
    }

    #[test]
    fn a_record_or_data_directory_that_is_not_what_a_runtime_writes_is_invalid() {
        let (_temp, paths) = package();
        fs::create_dir_all(lock_path(&paths)).unwrap();
        assert_eq!(
            read_local_instance_record(&paths),
            LocalInstanceRecord::Invalid
        );

        let (_temp, paths) = package();
        fs::write(paths.data_directory(), b"not a directory").unwrap();
        assert_eq!(
            read_local_instance_record(&paths),
            LocalInstanceRecord::Invalid
        );

        // A record that is a link to a well-formed URL elsewhere is still
        // not one a runtime wrote. A junction also exercises the invalid-target check.
        let (temp, paths) = package();
        fs::create_dir_all(paths.data_directory()).unwrap();
        let outside = temp.path().join("outside.lock");
        fs::write(&outside, b"http://127.0.0.1:49152/\n").unwrap();
        let target = lock_path(&paths);
        let link = create_file_symlink(&outside, &target);
        #[cfg(unix)]
        link.unwrap();
        #[cfg(windows)]
        if let Err(error) = link {
            assert_eq!(error.raw_os_error(), Some(1314), "{error}");
            let outside = temp.path().join("outside directory");
            fs::create_dir(&outside).unwrap();
            let status=std::process::Command::new("powershell.exe")
                .args(["-NoProfile","-NonInteractive","-Command","$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:RBCSP_TEST_LINK -Target $env:RBCSP_TEST_TARGET | Out-Null"])
                .env("RBCSP_TEST_LINK",&target).env("RBCSP_TEST_TARGET",&outside).status().unwrap();
            assert!(status.success());
        }
        assert_eq!(
            read_local_instance_record(&paths),
            LocalInstanceRecord::Invalid
        );
        assert!(matches!(
            LocalInstanceClaim::acquire(&paths),
            Err(LocalInstanceError::InvalidLockTarget)
        ));
    }

    #[test]
    fn a_published_record_names_its_url() {
        let (_temp, paths) = package();
        write_record(&paths, b"http://127.0.0.1:49152/\n");
        let LocalInstanceRecord::Published(browser_url) = read_local_instance_record(&paths) else {
            panic!("a canonical record must be reported as published");
        };
        assert_eq!(browser_url.as_str(), "http://127.0.0.1:49152/");
        assert_eq!(browser_url.port(), 49152);
    }

    #[test]
    fn the_record_of_a_running_primary_is_read_without_disturbing_it() {
        let (_temp, paths) = package();
        let LocalInstanceClaim::Primary(mut lease) = LocalInstanceClaim::acquire(&paths).unwrap()
        else {
            panic!("the first claim must own the package");
        };
        // Taken and not yet serving. On Windows the primary also holds the
        // record open for writing; reading it must still succeed.
        assert_eq!(
            read_local_instance_record(&paths),
            LocalInstanceRecord::Empty
        );
        lease
            .publish_browser_url("http://127.0.0.1:49153/")
            .unwrap();
        assert_eq!(
            read_local_instance_record(&paths),
            LocalInstanceRecord::Published(
                LoopbackBrowserUrl::parse("http://127.0.0.1:49153/").unwrap()
            )
        );
        // Reading took nothing: the primary still owns the package.
        assert!(matches!(
            LocalInstanceClaim::acquire(&paths).unwrap(),
            LocalInstanceClaim::Secondary(_)
        ));

        drop(lease);
        assert_eq!(
            read_local_instance_record(&paths),
            LocalInstanceRecord::Absent
        );
    }

    #[test]
    fn a_record_being_read_is_still_removed_when_its_runtime_exits() {
        let (_temp, paths) = package();
        let LocalInstanceClaim::Primary(mut lease) = LocalInstanceClaim::acquire(&paths).unwrap()
        else {
            panic!("the first claim must own the package");
        };
        lease
            .publish_browser_url("http://127.0.0.1:49154/")
            .unwrap();

        // A client polling for the record to disappear has it open at the
        // moment the runtime exits and removes it.
        let reading = open_lock_record_for_discovery(&lock_path(&paths)).unwrap();
        drop(lease);
        drop(reading);
        assert!(
            !lock_path(&paths).exists(),
            "the runtime's one removal must not fail because a client was reading"
        );
        assert_eq!(
            read_local_instance_record(&paths),
            LocalInstanceRecord::Absent
        );
    }
}
