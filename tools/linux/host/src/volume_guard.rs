//! Persistent, exclusively locked recovery journal for Spotify's temporary mute.
//!
//! Hold `VolumeJournal` for the helper's entire lifetime. Save *before* setting
//! Volume=0; if saving fails, do not mute. Address D-Bus calls to the captured
//! unique owner (not the well-known name). Before restoring, re-read identity,
//! volume and playback; pause and observe Paused first if necessary. Clear only
//! after a successful restore, or when intentionally abandoning a stale record.
//! In particular, abandon the record on any observed nonzero/manual volume
//! change; do not retain it until a later zero looks like our mute again.
//!
//! MPRIS cannot distinguish our zero from a subsequent manual zero. The default
//! policy therefore refuses recovery. Opting into journaled recovery accepts
//! that ambiguity, but never permits restoring over an observed nonzero volume.
//! This module performs no D-Bus calls and never changes playback itself.

use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

use serde_json::{json, Value};

const RECORD: &str = "volume.json";
const TEMP: &str = "volume.tmp";
const LIMIT: u64 = 4096;
// Linux flags, kept local to avoid adding libc solely for open(2) flags.
const O_NOFOLLOW: i32 = 0x20000;
const O_NONBLOCK: i32 = 0x800;
const O_DIRECTORY: i32 = 0x10000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub pid: u32,
    pub start_time_ticks: u64,
    pub boot_id: String,
    pub bus_owner: String,
}

impl Identity {
    /// `pid` must come from GetConnectionUnixProcessID for `bus_owner`.
    /// Resolve the unique owner first, then query that owner, not Spotify's alias.
    pub fn from_process(pid: u32, bus_owner: &str) -> io::Result<Self> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let identity = Self {
            pid,
            start_time_ticks: start_time(&stat)?,
            boot_id: fs::read_to_string("/proc/sys/kernel/random/boot_id")?
                .trim()
                .to_owned(),
            bus_owner: bus_owner.to_owned(),
        };
        identity.validate()?;
        Ok(identity)
    }

    fn validate(&self) -> io::Result<()> {
        if self.pid == 0
            || self.start_time_ticks == 0
            || self.boot_id.len() != 36
            || !self
                .boot_id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-')
            || !self.bus_owner.starts_with(':')
            || self.bus_owner.len() < 2
            || self.bus_owner.len() > 255
            || !self.bus_owner.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(invalid("invalid Spotify process identity"));
        }
        Ok(())
    }
}

fn start_time(stat: &str) -> io::Result<u64> {
    // comm is parenthesized and can itself contain spaces and parentheses.
    stat.rsplit_once(") ")
        .and_then(|(_, fields)| fields.split_whitespace().nth(19))
        .and_then(|field| field.parse().ok())
        .filter(|ticks| *ticks > 0)
        .ok_or_else(|| invalid("invalid /proc process start time"))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecoveryPolicy {
    #[default]
    PreservePossibleManualMute,
    /// Explicitly accept that a later manual zero cannot be detected.
    RestoreJournaledMute,
}

/// App-specific persistent state directory, never a session/runtime directory.
pub fn default_state_dir() -> io::Result<PathBuf> {
    state_dir_from(env::var_os("XDG_STATE_HOME"), env::var_os("HOME"))
}

fn state_dir_from(
    xdg: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> io::Result<PathBuf> {
    let root = xdg
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            home.map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".local/state"))
        })
        .ok_or_else(|| invalid("no absolute XDG_STATE_HOME or HOME"))?;
    Ok(root.join("vi-radio"))
}

pub struct VolumeJournal {
    directory: File,
    // Never unlink the lock: doing so allows two instances to lock different inodes.
    _lock: File,
    uid: u32,
}

impl VolumeJournal {
    /// `state_dir` is an app-private directory, e.g. `default_state_dir()`.
    /// Returns WouldBlock when another helper owns the journal.
    pub fn open(state_dir: impl AsRef<Path>) -> io::Result<Self> {
        let state_dir = state_dir.as_ref();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(state_dir)?;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(O_DIRECTORY | O_NOFOLLOW)
            .open(state_dir)?;
        let uid = fs::metadata("/proc/self")?.uid();
        let meta = directory.metadata()?;
        if meta.uid() != uid || meta.mode() & 0o077 != 0 {
            return Err(invalid(
                "volume state directory must be private and user-owned",
            ));
        }
        let anchored = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        let lock = private_open(&anchored.join("volume.lock"), true, uid)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "volume journal in use",
                ));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        directory.sync_all()?;
        if let Some(parent) = state_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            File::open(parent)?.sync_all()?;
        }
        Ok(Self {
            directory,
            _lock: lock,
            uid,
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.directory.as_raw_fd())).join(name)
    }

    /// Durable replacement. Never overwrite an unresolved recovery record.
    /// A zero baseline is harmless and allowed, though it yields no candidate.
    pub fn save(&mut self, identity: &Identity, volume: f64) -> io::Result<()> {
        identity.validate()?;
        validate_volume(volume)?;
        match fs::symlink_metadata(self.path(RECORD)) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "unresolved volume journal",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let data = json!({
            "version": 1,
            "pid": identity.pid,
            "start_time_ticks": identity.start_time_ticks,
            "boot_id": identity.boot_id,
            "bus_owner": identity.bus_owner,
            "volume": volume,
        });
        // A leftover temp file is never recovery evidence; replace it under lock.
        match fs::remove_file(self.path(TEMP)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(self.path(TEMP))?;
        file.write_all(data.to_string().as_bytes())?;
        file.sync_all()?;
        fs::rename(self.path(TEMP), self.path(RECORD))?;
        self.directory.sync_all()
    }

    /// A candidate is not permission to play: keep Spotify paused during restore.
    /// `observed_paused` must be a fresh observation, not just a successful Pause
    /// call. Nonzero volume or identity mismatch never produces a candidate.
    pub fn recover_candidate(
        &self,
        identity: &Identity,
        current_volume: f64,
        observed_paused: bool,
        policy: RecoveryPolicy,
    ) -> io::Result<Option<f64>> {
        identity.validate()?;
        validate_volume(current_volume)?;
        Ok(self.pending_volume(identity)?.filter(|volume| {
            *volume > 0.0
                && policy == RecoveryPolicy::RestoreJournaledMute
                && observed_paused
                && current_volume == 0.0
        }))
    }

    /// Read the baseline for this exact Spotify identity, including zero.
    /// This is evidence of pending state, not permission to restore. A normal
    /// startup at zero with a positive pending baseline should preserve the
    /// record and direct the user to explicit `--recover-volume` recovery.
    pub fn pending_volume(&self, identity: &Identity) -> io::Result<Option<f64>> {
        identity.validate()?;
        let mut file = match private_open(&self.path(RECORD), false, self.uid) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LIMIT {
            return Err(invalid("volume journal exceeds size limit"));
        }
        let data: Value =
            serde_json::from_slice(&bytes).map_err(|_| invalid("invalid volume journal"))?;
        let saved = Identity {
            pid: data["pid"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .ok_or_else(|| invalid("invalid journal pid"))?,
            start_time_ticks: data["start_time_ticks"]
                .as_u64()
                .ok_or_else(|| invalid("invalid journal start time"))?,
            boot_id: data["boot_id"]
                .as_str()
                .ok_or_else(|| invalid("invalid journal boot id"))?
                .into(),
            bus_owner: data["bus_owner"]
                .as_str()
                .ok_or_else(|| invalid("invalid journal bus owner"))?
                .into(),
        };
        saved.validate()?;
        let volume = data["volume"]
            .as_f64()
            .ok_or_else(|| invalid("invalid journal volume"))?;
        validate_volume(volume)?;
        if data["version"].as_u64() != Some(1) {
            return Err(invalid("unsupported volume journal version"));
        }
        Ok((saved == *identity).then_some(volume))
    }

    /// Use after confirmed restore, or explicitly abandoning stale/manual state.
    pub fn clear(&mut self) -> io::Result<()> {
        match fs::remove_file(self.path(RECORD)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        self.directory.sync_all()
    }
}

fn private_open(path: &Path, create: bool, uid: u32) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(create)
        .create(create)
        .mode(0o600)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
        return Err(invalid(
            "volume journal file must be private, regular and user-owned",
        ));
    }
    if !create && meta.len() > LIMIT {
        return Err(invalid("volume journal exceeds size limit"));
    }
    Ok(file)
}

fn validate_volume(volume: f64) -> io::Result<()> {
    if !volume.is_finite() || volume < 0.0 {
        return Err(invalid("volume must be finite and nonnegative"));
    }
    Ok(())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{symlink, PermissionsExt},
        sync::{
            atomic::{AtomicU64, Ordering},
            Mutex, MutexGuard,
        },
    };

    static NEXT: AtomicU64 = AtomicU64::new(0);
    // Avoid fork/exec briefly inheriting another test's locked descriptor.
    static DIRECTORIES: Mutex<()> = Mutex::new(());
    struct TestDir(PathBuf, #[allow(dead_code)] MutexGuard<'static, ()>);
    impl TestDir {
        fn new() -> Self {
            let guard = DIRECTORIES
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let path = std::env::temp_dir().join(format!(
                "volume-guard-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path, guard)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn identity() -> Identity {
        Identity {
            pid: 42,
            start_time_ticks: 12345,
            boot_id: "01234567-89ab-cdef-0123-456789abcdef".into(),
            bus_owner: ":1.42".into(),
        }
    }
    fn candidate(journal: &VolumeJournal, id: &Identity) -> io::Result<Option<f64>> {
        journal.recover_candidate(id, 0.0, true, RecoveryPolicy::RestoreJournaledMute)
    }

    #[test]
    fn persistent_recovery_requires_all_evidence_and_explicit_policy() {
        let dir = TestDir::new();
        let id = identity();
        {
            let mut journal = VolumeJournal::open(&dir.0).unwrap();
            journal.save(&id, 0.73).unwrap();
            assert_eq!(
                fs::metadata(dir.0.join(RECORD)).unwrap().mode() & 0o777,
                0o600
            );
        }
        let mut journal = VolumeJournal::open(&dir.0).unwrap();
        assert_eq!(journal.pending_volume(&id).unwrap(), Some(0.73));
        assert_eq!(candidate(&journal, &id).unwrap(), Some(0.73));
        assert_eq!(
            journal
                .recover_candidate(&id, 0.0, true, RecoveryPolicy::default())
                .unwrap(),
            None
        );
        assert_eq!(
            journal
                .recover_candidate(&id, 0.0, false, RecoveryPolicy::RestoreJournaledMute)
                .unwrap(),
            None
        );
        assert_eq!(
            journal
                .recover_candidate(&id, 0.2, true, RecoveryPolicy::RestoreJournaledMute)
                .unwrap(),
            None
        );
        for changed in [
            Identity {
                pid: 43,
                ..id.clone()
            },
            Identity {
                start_time_ticks: 12346,
                ..id.clone()
            },
            Identity {
                bus_owner: ":1.43".into(),
                ..id.clone()
            },
            Identity {
                boot_id: "11234567-89ab-cdef-0123-456789abcdef".into(),
                ..id.clone()
            },
        ] {
            assert_eq!(journal.pending_volume(&changed).unwrap(), None);
            assert_eq!(candidate(&journal, &changed).unwrap(), None);
        }
        assert_eq!(
            journal.save(&id, 0.8).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        journal.clear().unwrap();
        journal.clear().unwrap();
        assert_eq!(journal.pending_volume(&id).unwrap(), None);
        assert_eq!(candidate(&journal, &id).unwrap(), None);
    }

    #[test]
    fn exclusive_lock_survives_clear_and_releases_on_drop() {
        let dir = TestDir::new();
        let mut first = VolumeJournal::open(&dir.0).unwrap();
        assert_eq!(
            VolumeJournal::open(&dir.0).err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        first.clear().unwrap();
        assert_eq!(
            VolumeJournal::open(&dir.0).err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(first);
        assert!(VolumeJournal::open(&dir.0).is_ok());
    }

    #[test]
    fn lock_excludes_another_process() {
        let dir = TestDir::new();
        let _journal = VolumeJournal::open(&dir.0).unwrap();
        let module = module_path!().split_once("::").unwrap().1;
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{module}::lock_probe")])
            .env("VI_RADIO_VOLUME_LOCK_TEST", &dir.0)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    fn lock_probe() {
        if let Some(path) = std::env::var_os("VI_RADIO_VOLUME_LOCK_TEST") {
            assert_eq!(
                VolumeJournal::open(PathBuf::from(path))
                    .err()
                    .unwrap()
                    .kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn interrupted_temp_write_is_not_recovery_evidence() {
        let dir = TestDir::new();
        fs::write(dir.0.join(TEMP), b"interrupted write").unwrap();
        let mut journal = VolumeJournal::open(&dir.0).unwrap();
        assert_eq!(candidate(&journal, &identity()).unwrap(), None);
        journal.save(&identity(), 0.5).unwrap();
        assert_eq!(candidate(&journal, &identity()).unwrap(), Some(0.5));
        assert!(!dir.0.join(TEMP).exists());
    }

    #[test]
    fn rejects_invalid_volumes_and_zero_is_not_restored() {
        let dir = TestDir::new();
        let mut journal = VolumeJournal::open(&dir.0).unwrap();
        for value in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(journal.save(&identity(), value).is_err());
            assert!(journal
                .recover_candidate(&identity(), value, true, RecoveryPolicy::default())
                .is_err());
        }
        journal.save(&identity(), 0.0).unwrap();
        assert_eq!(journal.pending_volume(&identity()).unwrap(), Some(0.0));
        assert_eq!(candidate(&journal, &identity()).unwrap(), None);
    }

    #[test]
    fn malformed_oversized_and_unversioned_records_fail_closed() {
        let dir = TestDir::new();
        let mut journal = VolumeJournal::open(&dir.0).unwrap();
        for bytes in [
            b"{".to_vec(),
            vec![b' '; LIMIT as usize + 1],
            b"{}".to_vec(),
        ] {
            fs::write(dir.0.join(RECORD), bytes).unwrap();
            fs::set_permissions(dir.0.join(RECORD), fs::Permissions::from_mode(0o600)).unwrap();
            assert!(candidate(&journal, &identity()).is_err());
        }
        journal.clear().unwrap();
        journal.save(&identity(), 1.5).unwrap(); // MPRIS allows amplification > 1.
        let path = dir.0.join(RECORD);
        let text = fs::read_to_string(&path)
            .unwrap()
            .replace("\"version\":1", "\"version\":2");
        fs::write(path, text).unwrap();
        assert!(candidate(&journal, &identity()).is_err());
    }

    #[test]
    fn rejects_symlinks_and_public_state() {
        let dir = TestDir::new();
        let alias = dir.0.join("alias");
        symlink(&dir.0, &alias).unwrap();
        assert!(VolumeJournal::open(&alias).is_err());
        let journal = VolumeJournal::open(&dir.0).unwrap();
        symlink("/dev/null", dir.0.join(RECORD)).unwrap();
        assert!(candidate(&journal, &identity()).is_err());
        drop(journal);
        fs::remove_file(dir.0.join("volume.lock")).unwrap();
        symlink("/dev/null", dir.0.join("volume.lock")).unwrap();
        assert!(VolumeJournal::open(&dir.0).is_err());
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(VolumeJournal::open(&dir.0).is_err());
    }

    #[test]
    fn state_paths_do_not_mutate_environment() {
        assert_eq!(
            state_dir_from(Some("/state".into()), Some("/home/test".into())).unwrap(),
            PathBuf::from("/state/vi-radio")
        );
        for xdg in [None, Some("".into()), Some("relative".into())] {
            assert_eq!(
                state_dir_from(xdg, Some("/home/test".into())).unwrap(),
                PathBuf::from("/home/test/.local/state/vi-radio")
            );
        }
        assert!(state_dir_from(None, None).is_err());
        assert!(state_dir_from(None, Some("relative".into())).is_err());
    }

    #[test]
    fn proc_start_time_handles_parentheses_in_comm() {
        let fields = format!("S {} 98765 0 0", vec!["0"; 18].join(" "));
        assert_eq!(
            start_time(&format!("42 (name ) with ( spaces) {fields}")).unwrap(),
            98765
        );
        assert!(start_time("invalid").is_err());
        assert!(Identity::from_process(std::process::id(), ":1.42").is_ok());
    }
}
