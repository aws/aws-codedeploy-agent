//! PID file management for the agent daemon.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use tracing::{debug, warn};

use super::is_process_alive;

const AGENT_PROCESS_NAME: &str = "codedeploy-agent";

/// Manages a PID file at `{dir}/{filename}`.
#[derive(Debug)]
pub struct PidFile {
    path: PathBuf,
    /// Mode policy from `restrict_agent_dir_permissions`: 0755/0644 by default
    /// (world-readable, so health checks can read the pidfile as non-root),
    /// 0700/0600 when hardened.
    restrict: bool,
    /// Executable name a live process must have to count as the agent.
    process_name: OsString,
}

impl PidFile {
    /// Create a new `PidFile` manager with the default (world-readable) modes.
    #[must_use]
    pub fn new(dir: &Path, filename: &str) -> Self {
        Self::with_policy(dir, filename, false)
    }

    /// Create a new `PidFile` manager with an explicit mode policy
    /// (`restrict_agent_dir_permissions`).
    #[must_use]
    pub fn with_policy(dir: &Path, filename: &str, restrict: bool) -> Self {
        Self { path: dir.join(filename), restrict, process_name: agent_process_name() }
    }

    /// Path to the PID file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Path to the lock file held by a running master.
    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        let mut name = self.path.as_os_str().to_os_string();
        name.push(".lock");
        PathBuf::from(name)
    }

    /// Take an exclusive lock on [`lock_path`](Self::lock_path), held until
    /// the returned [`PidLock`] is dropped. Returns `Ok(None)` if another
    /// process holds it.
    ///
    /// # Errors
    /// Returns an error if the lock file cannot be created or locked.
    pub fn try_lock(&self) -> io::Result<Option<PidLock>> {
        self.create_parent()?;
        let file = open_lock_file(&self.lock_path(), self.restrict)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(PidLock { _file: file })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }

    fn create_parent(&self) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            crate::system::create_deployment_dir(parent, 0o700, self.restrict)?;
        }
        Ok(())
    }

    /// Write the current process's PID to the file.
    ///
    /// Creates parent directories if needed. Removes stale PID files first.
    /// Uses atomic temp file + rename for crash safety.
    ///
    /// Modes follow the `restrict_agent_dir_permissions` policy: 0755 dir /
    /// 0644 file by default (non-root health checks read the pidfile),
    /// 0700/0600 under opt-in hardening.
    ///
    /// # Errors
    /// Returns an error if directory creation or file write fails.
    pub fn write(&self) -> io::Result<()> {
        use crate::system::{agent_file_mode, write_file_secure};

        self.create_parent()?;
        self.remove_stale()?;
        let pid = std::process::id();
        write_file_secure(&self.path, pid.to_string().as_bytes(), agent_file_mode(self.restrict))?;
        debug!("Wrote PID {pid} to {}", self.path.display());
        Ok(())
    }

    /// Read the PID from the file. Returns `None` if the file doesn't exist.
    ///
    /// # Errors
    /// Returns an error if the file exists but can't be read or parsed.
    pub fn read(&self) -> io::Result<Option<u32>> {
        match fs::read_to_string(&self.path) {
            Ok(contents) => {
                let pid = contents
                    .trim()
                    .parse::<u32>()
                    .map_err(|e| io::Error::other(format!("invalid PID: {e}")))?;
                Ok(Some(pid))
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Remove the PID file.
    ///
    /// # Errors
    /// Returns an error if the file exists but can't be removed.
    pub fn remove(&self) -> io::Result<()> {
        match fs::remove_file(&self.path) {
            Ok(()) => {
                debug!("Removed PID file {}", self.path.display());
                Ok(())
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Whether `pid` is a live agent process other than the current one.
    pub(crate) fn is_agent(&self, pid: u32) -> bool {
        pid != std::process::id()
            && is_process_alive(pid)
            && process_has_name(pid, &self.process_name)
    }

    /// Remove the PID file if it does not reference a running agent.
    fn remove_stale(&self) -> io::Result<()> {
        if let Some(pid) = self.read()?
            && !self.is_agent(pid)
        {
            warn!("Removing stale PID file (pid {pid} is not a running agent)");
            self.remove()?;
        }
        Ok(())
    }

    /// Return the PID if the file exists and references a running agent.
    ///
    /// Returns `Ok(None)` when the PID file is absent or stale. Returns `Err`
    /// only on I/O errors reading the file.
    ///
    /// # Errors
    /// Returns an I/O error if the PID file cannot be read or parsed.
    pub fn running_pid(&self) -> io::Result<Option<u32>> {
        match self.read()? {
            Some(pid) if self.is_agent(pid) => Ok(Some(pid)),
            _ => Ok(None),
        }
    }

    /// Convenience wrapper over [`running_pid`](Self::running_pid).
    ///
    /// Returns `true` if the PID file exists and the process is running.
    /// Swallows I/O errors; use [`running_pid`](Self::running_pid) if you
    /// need to distinguish "not running" from "could not read PID file".
    #[must_use]
    pub fn is_running(&self) -> bool {
        matches!(self.running_pid(), Ok(Some(_)))
    }
}

/// Exclusive lock on a PID lock file. Released when dropped or when the
/// holding process exits.
#[derive(Debug)]
pub struct PidLock {
    _file: fs::File,
}

/// Opens the lock file with the agent-state file mode. Only under
/// `restrict` (0600) can other users not open it and take the lock.
#[cfg(unix)]
fn open_lock_file(path: &Path, restrict: bool) -> io::Result<fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mode = crate::system::agent_file_mode(restrict);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(mode)
        .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    Ok(file)
}

#[cfg(windows)]
fn open_lock_file(path: &Path, _restrict: bool) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn agent_process_name() -> OsString {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.file_name().map(OsStr::to_os_string))
        .unwrap_or_else(|| OsString::from(AGENT_PROCESS_NAME))
}

/// Process title of a version 1.x agent master.
#[cfg(unix)]
const V1_MASTER_TITLE: &[u8] = b"codedeploy-agent: master";

/// Whether the file name of `argv0` is `name`, or `argv0` is a 1.x master title.
#[cfg(unix)]
fn argv0_has_name(argv0: &[u8], name: &OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt;
    Path::new(OsStr::from_bytes(argv0)).file_name() == Some(name)
        || argv0.starts_with(V1_MASTER_TITLE)
}

/// Whether the live process `pid` was started as `name`. Returns `true`
/// when the process cannot be inspected.
#[cfg(target_os = "linux")]
fn process_has_name(pid: u32, name: &OsStr) -> bool {
    match fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(cmdline) => {
            let argv0 = cmdline.split(|b| *b == 0).next().unwrap_or_default();
            argv0_has_name(argv0, name)
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => is_process_alive(pid),
        Err(_) => true,
    }
}

/// Whether the live process `pid` was started as `name`. Returns `true`
/// when the process cannot be inspected.
#[cfg(all(unix, not(target_os = "linux")))]
fn process_has_name(pid: u32, name: &OsStr) -> bool {
    match ps_comm(pid) {
        Ok(Some(comm)) => comm_has_name(&comm, name),
        Ok(None) => is_process_alive(pid),
        Err(_) => true,
    }
}

/// `ps -o comm=` output for `pid`, or `None` if `ps` reports no such process.
#[cfg(all(unix, not(target_os = "linux")))]
fn ps_comm(pid: u32) -> io::Result<Option<Vec<u8>>> {
    let out = std::process::Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()?;
    Ok(out.status.success().then(|| out.stdout.trim_ascii().to_vec()))
}

/// Longest process name the kernel keeps when `ps` cannot read the full path.
#[cfg(all(unix, any(test, not(target_os = "linux"))))]
const MAXCOMLEN: usize = 16;

/// Whether a `ps -o comm=` value names `name`: a path, a 1.x master title,
/// or the kernel's short name, optionally in parentheses.
#[cfg(all(unix, any(test, not(target_os = "linux"))))]
fn comm_has_name(comm: &[u8], name: &OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt;
    if argv0_has_name(comm, name) {
        return true;
    }
    let short = comm.strip_prefix(b"(").and_then(|c| c.strip_suffix(b")")).unwrap_or(comm);
    let name = name.as_bytes();
    !short.is_empty() && short == &name[..name.len().min(MAXCOMLEN)]
}

#[cfg(windows)]
fn process_has_name(_pid: u32, _name: &OsStr) -> bool {
    true
}

/// Set once a spawned test process could not be observed, so later tests
/// skip without waiting again.
#[cfg(all(test, unix))]
static PROCESSES_UNOBSERVABLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// A live child process for tests. [`FakeAgent::agent`] runs under the
/// current executable's name, so a default [`PidFile`] treats it as the agent.
///
/// Constructors return `None`, and the calling test skips, when this host
/// does not show the spawned process as running its executable.
#[cfg(all(test, unix))]
pub(crate) struct FakeAgent {
    child: std::process::Child,
}

#[cfg(all(test, unix))]
impl FakeAgent {
    pub(crate) fn agent() -> Option<Self> {
        Self::spawn(&Path::new("/fake-agent").join(agent_process_name()))
    }

    pub(crate) fn other() -> Option<Self> {
        Self::spawn(Path::new("/bin/sleep"))
    }

    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Runs `/bin/sleep` with `argv0` as its argv[0] and waits until the
    /// process shows it.
    fn spawn(argv0: &Path) -> Option<Self> {
        use std::os::unix::process::CommandExt;
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};
        if PROCESSES_UNOBSERVABLE.load(Ordering::Relaxed) {
            return None;
        }
        let child = std::process::Command::new("/bin/sleep")
            .arg0(argv0)
            .arg("3600")
            .spawn()
            .unwrap();
        let agent = Self { child };
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if shows_argv0(agent.pid(), argv0) {
                return Some(agent);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        eprintln!(
            "skipping: {} (pid {}) not observable: {}",
            argv0.display(),
            agent.pid(),
            observed(agent.pid())
        );
        PROCESSES_UNOBSERVABLE.store(true, Ordering::Relaxed);
        None
    }
}

/// Whether `pid` has finished exec with `argv0` as its argv[0].
#[cfg(all(test, target_os = "linux"))]
fn shows_argv0(pid: u32, argv0: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    fs::read(format!("/proc/{pid}/cmdline"))
        .is_ok_and(|c| c.split(|b| *b == 0).next() == Some(argv0.as_os_str().as_bytes()))
}

/// Whether `ps` shows `pid` under the name of `argv0`.
#[cfg(all(test, unix, not(target_os = "linux")))]
fn shows_argv0(pid: u32, argv0: &Path) -> bool {
    argv0.file_name().is_some_and(|name| {
        ps_comm(pid).ok().flatten().is_some_and(|comm| comm_has_name(&comm, name))
    })
}

#[cfg(all(test, target_os = "linux"))]
fn observed(pid: u32) -> String {
    let read = |p: String| {
        fs::read(&p).map_or_else(
            |e| format!("{p}: {e}"),
            |b| format!("{p}: {:?}", String::from_utf8_lossy(&b).replace('\0', " ")),
        )
    };
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| s.split_whitespace().take(4).collect::<Vec<_>>().join(" "));
    format!(
        "alive={}, {}, /proc/{pid}/stat: {stat:?}, /proc/self -> {:?} (own pid {})",
        is_process_alive(pid),
        read(format!("/proc/{pid}/cmdline")),
        fs::read_link("/proc/self"),
        std::process::id()
    )
}

#[cfg(all(test, unix, not(target_os = "linux")))]
fn observed(pid: u32) -> String {
    format!("alive={}, ps comm={:?}", is_process_alive(pid), ps_comm(pid))
}

#[cfg(all(test, unix))]
impl Drop for FakeAgent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn pid_file(dir: &TempDir) -> PidFile {
        PidFile::new(dir.path(), "test.pid")
    }

    #[test]
    fn write_and_read_pid() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        pf.write().unwrap();
        let pid = pf.read().unwrap();
        assert_eq!(pid, Some(std::process::id()));
    }

    #[test]
    fn read_nonexistent_returns_none() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        assert_eq!(pf.read().unwrap(), None);
    }

    #[test]
    fn read_invalid_content_returns_error() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        std::fs::write(pf.path(), "not-a-number").unwrap();
        assert!(pf.read().is_err());
    }

    #[test]
    fn remove_nonexistent_is_ok() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        assert!(pf.remove().is_ok());
    }

    #[test]
    fn remove_existing_file() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        pf.write().unwrap();
        assert!(pf.path().exists());
        pf.remove().unwrap();
        assert!(!pf.path().exists());
    }

    #[test]
    fn is_running_false_for_current_process() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        pf.write().unwrap();
        assert!(!pf.is_running());
    }

    #[cfg(unix)]
    #[test]
    fn running_pid_returns_live_agent() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        let Some(agent) = FakeAgent::agent() else {
            return;
        };
        std::fs::write(pf.path(), agent.pid().to_string()).unwrap();
        assert_eq!(pf.running_pid().unwrap(), Some(agent.pid()));
    }

    #[cfg(unix)]
    #[test]
    fn running_pid_ignores_live_non_agent() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        let Some(other) = FakeAgent::other() else {
            return;
        };
        std::fs::write(pf.path(), other.pid().to_string()).unwrap();
        assert_eq!(pf.running_pid().unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn write_replaces_pid_of_non_agent() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        let Some(other) = FakeAgent::other() else {
            return;
        };
        std::fs::write(pf.path(), other.pid().to_string()).unwrap();
        pf.write().unwrap();
        assert_eq!(pf.read().unwrap(), Some(std::process::id()));
    }

    #[cfg(unix)]
    #[test]
    fn argv0_name_matching() {
        let name = OsStr::new("codedeploy-agent");
        assert!(argv0_has_name(b"/opt/codedeploy-agent/bin/codedeploy-agent", name));
        assert!(argv0_has_name(b"codedeploy-agent", name));
        assert!(!argv0_has_name(b"/usr/bin/amazon-ssm-agent", name));
        assert!(!argv0_has_name(b"/bin/bash", name));
        assert!(!argv0_has_name(b"", name));
        assert!(argv0_has_name(b"codedeploy-agent: master 2104", name));
        assert!(!argv0_has_name(b"codedeploy-agent: child 0", name));
    }

    #[cfg(unix)]
    #[test]
    fn comm_name_matching() {
        let name = OsStr::new("codedeploy_agent-f664cf0ea0b4b801");
        assert!(comm_has_name(b"/tmp/x/codedeploy_agent-f664cf0ea0b4b801", name));
        assert!(comm_has_name(b"codedeploy_agent", name));
        assert!(comm_has_name(b"(codedeploy_agent)", name));
        assert!(comm_has_name(b"codedeploy-agent: master 2104", name));
        assert!(!comm_has_name(b"codedeploy_agen", name));
        assert!(!comm_has_name(b"(sleep)", name));
        assert!(!comm_has_name(b"()", name));
        assert!(!comm_has_name(b"", name));
        assert!(comm_has_name(b"(codedeploy-agent)", OsStr::new("codedeploy-agent")));
    }

    #[test]
    fn lock_path_appends_lock_suffix() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        assert_eq!(pf.lock_path(), dir.path().join("test.pid.lock"));
    }

    #[test]
    fn try_lock_excludes_second_holder_until_dropped() {
        let dir = TempDir::new().unwrap();
        let first = pid_file(&dir).try_lock().unwrap();
        assert!(first.is_some());
        assert!(pid_file(&dir).try_lock().unwrap().is_none());
        drop(first);
        assert!(lock_within_2s(&pid_file(&dir)).is_some());
    }

    /// A concurrent test's fork shares open descriptors until it execs.
    fn lock_within_2s(pf: &PidFile) -> Option<PidLock> {
        for _ in 0..400 {
            if let Some(lock) = pf.try_lock().unwrap() {
                return Some(lock);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn try_lock_creates_parent_dirs() {
        let dir = TempDir::new().unwrap();
        let pf = PidFile::new(&dir.path().join("nested"), "test.pid");
        assert!(pf.try_lock().unwrap().is_some());
        assert!(pf.lock_path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn try_lock_makes_lock_file_world_readable_by_default() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        std::fs::write(pf.lock_path(), "").unwrap();
        std::fs::set_permissions(pf.lock_path(), std::fs::Permissions::from_mode(0o600)).unwrap();
        let _lock = pf.try_lock().unwrap().unwrap();
        let mode = std::fs::metadata(pf.lock_path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
    }

    #[cfg(unix)]
    #[test]
    fn try_lock_makes_lock_file_owner_only_when_restricted() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let pf = PidFile::with_policy(dir.path(), "test.pid", true);
        std::fs::write(pf.lock_path(), "").unwrap();
        std::fs::set_permissions(pf.lock_path(), std::fs::Permissions::from_mode(0o644)).unwrap();
        let _lock = pf.try_lock().unwrap().unwrap();
        let mode = std::fs::metadata(pf.lock_path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn try_lock_refuses_symlinked_lock_file() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        let target = dir.path().join("target");
        std::fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, pf.lock_path()).unwrap();
        assert!(pf.try_lock().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn lock_is_not_held_by_spawned_child() {
        let dir = TempDir::new().unwrap();
        let lock = pid_file(&dir).try_lock().unwrap();
        let Some(_child) = FakeAgent::other() else {
            return;
        };
        drop(lock);
        assert!(lock_within_2s(&pid_file(&dir)).is_some());
    }

    #[test]
    fn is_running_false_when_no_file() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        assert!(!pf.is_running());
    }

    #[test]
    fn is_running_false_for_dead_pid() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        std::fs::write(pf.path(), "99999999").unwrap();
        assert!(!pf.is_running());
    }

    #[test]
    fn write_creates_parent_dirs() {
        let dir = TempDir::new().unwrap();
        let pf = PidFile::new(&dir.path().join("nested").join("dir"), "test.pid");
        pf.write().unwrap();
        assert!(pf.path().exists());
    }

    #[test]
    fn write_removes_stale_pid_file() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        std::fs::write(pf.path(), "99999999").unwrap();
        pf.write().unwrap();
        assert_eq!(pf.read().unwrap(), Some(std::process::id()));
    }

    #[test]
    fn path_returns_correct_path() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        assert_eq!(pf.path(), dir.path().join("test.pid"));
    }

    #[cfg(unix)]
    #[test]
    fn read_permission_error() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::Uid::effective().is_root() {
            // Root bypasses DAC permission checks, so the denial this test
            // relies on never happens (e.g. in CI build containers).
            return;
        }
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        std::fs::write(pf.path(), "12345").unwrap();
        std::fs::set_permissions(pf.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(pf.read().is_err());
        std::fs::set_permissions(pf.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn remove_permission_error() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::Uid::effective().is_root() {
            // Root bypasses DAC permission checks, so the denial this test
            // relies on never happens (e.g. in CI build containers).
            return;
        }
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        pf.write().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(pf.remove().is_err());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn write_rename_failure() {
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        // A non-empty directory at the PID path makes the atomic rename fail.
        // (A read-only parent dir no longer works to force this: the
        // policy-driven dir creation heals agent-owned dirs back to the
        // policy mode, restoring writability.)
        std::fs::create_dir(pf.path()).unwrap();
        std::fs::write(pf.path().join("occupied"), "x").unwrap();
        assert!(pf.write().is_err());
    }

    #[test]
    fn write_with_no_parent() {
        let pf = PidFile::new(Path::new(""), "test.pid");
        // Should handle path with no parent gracefully
        let _ = pf.write();
    }

    #[cfg(unix)]
    #[test]
    fn write_default_creates_world_readable_pid_file() {
        // Non-root health checks read the pidfile.
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let pf = pid_file(&dir);
        pf.write().unwrap();
        let mode = std::fs::metadata(pf.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "PID file must be 0644 by default, got {mode:#o}");
    }

    #[cfg(unix)]
    #[test]
    fn write_default_creates_world_readable_parent_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("nested/state");
        let pf = PidFile::new(&nested, "agent.pid");
        pf.write().unwrap();
        let mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "PID parent dir must be 0755 by default, got {mode:#o}");
    }

    #[cfg(unix)]
    #[test]
    fn write_restricted_creates_hardened_pid_file_and_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("nested/state");
        let pf = PidFile::with_policy(&nested, "agent.pid", true);
        pf.write().unwrap();
        let dir_mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(pf.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "hardened PID dir must be 0700, got {dir_mode:#o}");
        assert_eq!(file_mode, 0o600, "hardened PID file must be 0600, got {file_mode:#o}");
    }
}
