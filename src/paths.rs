#[cfg(unix)]
use crate::error::fail;
use anyhow::{Context, Result};
use std::{
    borrow::Cow,
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

// 表示時だけ拡張パスを通常の形式に戻す。保存・実行・IPC 用のパスは変更しない。
pub fn readable_path(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    {
        use std::{
            ffi::OsString,
            os::windows::ffi::{OsStrExt, OsStringExt},
            path::{Component, Prefix},
        };
        if let Some(Component::Prefix(prefix)) = path.components().next() {
            let (skip, mut wide) = match prefix.kind() {
                Prefix::VerbatimDisk(_) => (4, Vec::new()),
                Prefix::VerbatimUNC(..) => (8, vec![u16::from(b'\\'); 2]),
                // デバイスやボリュームのパスには通常形式への変換を適用しない。
                _ => return Cow::Borrowed(path),
            };
            wide.extend(path.as_os_str().encode_wide().skip(skip));
            return Cow::Owned(PathBuf::from(OsString::from_wide(&wide)));
        }
    }
    Cow::Borrowed(path)
}

#[derive(Clone, Debug)]
pub struct Paths {
    pub home: PathBuf,
    pub configs: PathBuf,
    pub logs: PathBuf,
    pub runtime: PathBuf,
    pub singleton: PathBuf,
    #[cfg(windows)]
    pub user_sid: String,
}

impl Paths {
    /// 保存先を作らずに、使用する保存先のパスだけを決める。
    pub fn resolve_home(home: Option<PathBuf>) -> Result<PathBuf> {
        let home = home
            .or_else(|| std::env::var_os("SVCNEST_HOME").map(PathBuf::from))
            .map(Ok)
            .unwrap_or_else(default_home)?;
        Ok(if home.is_absolute() {
            home
        } else {
            std::env::current_dir()?.join(home)
        })
    }

    pub fn discover(home: Option<PathBuf>) -> Result<Self> {
        let home = Self::resolve_home(home)?;
        private_dir(&home)?;
        let home = fs::canonicalize(home)?;
        #[cfg(unix)]
        let runtime = PathBuf::from("/tmp").join(format!(
            "svcnest-{}-{:016x}",
            unsafe { libc::geteuid() },
            path_hash(&home)
        ));
        #[cfg(windows)]
        let runtime = home.join("runtime");
        #[cfg(unix)]
        let singleton =
            PathBuf::from("/tmp").join(format!("svcnest-user-{}", unsafe { libc::geteuid() }));
        #[cfg(windows)]
        let singleton = crate::platform::windows::user_runtime_directory()?;
        let paths = Self {
            configs: home.join("services"),
            logs: home.join("logs"),
            home,
            runtime,
            singleton,
            #[cfg(windows)]
            user_sid: crate::platform::windows::user_sid()?,
        };
        for dir in [
            &paths.configs,
            &paths.logs,
            &paths.runtime,
            &paths.singleton,
        ] {
            private_dir(dir)?;
        }
        Ok(paths)
    }

    pub fn config(&self, name: &str) -> PathBuf {
        self.configs.join(format!("svc-{name}.toml"))
    }
    pub fn log(&self, name: &str) -> PathBuf {
        self.logs.join(format!("svc-{name}.log"))
    }
    pub fn service_lock(&self, name: &str) -> PathBuf {
        self.runtime.join(format!("svc-{name}.lock"))
    }
    pub fn daemon_lock(&self) -> PathBuf {
        self.singleton.join("daemon.lock")
    }
    pub fn status(&self, name: &str) -> PathBuf {
        self.runtime.join(format!("svc-{name}.json"))
    }
    #[cfg(unix)]
    pub fn endpoint(&self) -> PathBuf {
        self.runtime.join("daemon.sock")
    }
    #[cfg(windows)]
    pub fn endpoint(&self) -> String {
        format!(
            r"\\.\pipe\svcnest-{}-{:016x}",
            self.user_sid,
            path_hash(&self.home)
        )
    }
}

fn default_home() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(|p| PathBuf::from(p).join("svcnest"))
            .context("LOCALAPPDATA is not set")
    }
    #[cfg(unix)]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is not set")?;
        #[cfg(target_os = "macos")]
        {
            Ok(home.join("Library/Application Support/svcnest"))
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| home.join(".config"))
                .join("svcnest"))
        }
    }
}

pub fn path_hash(path: &Path) -> u64 {
    // バージョンが変わっても同じ IPC 名になるように固定のハッシュを使う。
    path.as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf29ce484222325, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        })
}

pub fn private_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        match builder.create(path) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Cannot create {}", readable_path(path).display()));
            }
        }
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_dir()
            || metadata.file_type().is_symlink()
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            return fail(
                "UNSAFE_DIRECTORY",
                format!(
                    "Directory is not owned by the current user: {}",
                    readable_path(path).display()
                ),
            );
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    {
        fs::create_dir_all(path)?;
        crate::platform::windows::private_directory(path)?;
    }
    Ok(())
}

pub struct Lock {
    _file: File,
    #[cfg(windows)]
    _mutex: windows_sys::Win32::Foundation::HANDLE,
}

impl Lock {
    pub fn try_acquire(path: &Path) -> Result<Option<Self>> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(path)?;
        match file.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        };
        #[cfg(windows)]
        {
            let mutex = named_mutex(path)?;
            match mutex {
                Some(mutex) => Ok(Some(Self {
                    _file: file,
                    _mutex: mutex,
                })),
                None => Ok(None),
            }
        }
        #[cfg(not(windows))]
        Ok(Some(Self { _file: file }))
    }
}

/// ロックや状態ファイルの更新日時を進める間隔。
#[cfg(unix)]
pub const KEEP_FRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// /tmp の定期掃除（macOS の tmp_cleaner は 3 日、Linux の systemd-tmpfiles は既定で 10 日）は、
/// 長く触られていない通常ファイルを使用中でも削除する。ロックファイルが消えると、次に取得した側が
/// 新しいファイルでロックを取れてしまい、daemon やサービスの二重起動を防げない。
/// 消されたファイルは作り直さず、存在するものの更新日時だけを進める。
#[cfg(unix)]
pub fn keep_fresh(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(());
    }
    file.set_modified(SystemTime::now())
}

/// daemon が使う /tmp 配下のファイル（daemon のロック、各サービスのロック・状態、daemon.pid）。
#[cfg(unix)]
pub fn runtime_files(paths: &Paths) -> Vec<PathBuf> {
    let mut files = vec![paths.daemon_lock()];
    if let Ok(entries) = fs::read_dir(&paths.runtime) {
        files.extend(entries.filter_map(|entry| entry.ok().map(|entry| entry.path())));
    }
    files
}

/// `files` が返すファイルの更新日時を、起動直後と一定間隔ごとに進めるタスクを開始する。
#[cfg(unix)]
pub fn spawn_keep_fresh(
    mut files: impl FnMut() -> Vec<PathBuf> + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(KEEP_FRESH_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            for file in files() {
                let _ = keep_fresh(&file);
            }
        }
    })
}

#[cfg(windows)]
fn named_mutex(path: &Path) -> Result<Option<windows_sys::Win32::Foundation::HANDLE>> {
    use std::{os::windows::ffi::OsStrExt, ptr::null_mut};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::{CreateMutexW, WaitForSingleObject},
    };

    // Global 名前空間を使い、同じユーザーの別セッションからも同じ singleton
    // パスに対する二重起動を防ぐ。
    let name = format!(
        r"Global\svcnest-lock-{}-{:016x}",
        crate::platform::windows::user_sid()?,
        path_hash(path)
    );
    let wide = std::ffi::OsStr::new(&name)
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let mutex = unsafe { CreateMutexW(null_mut(), 0, wide.as_ptr()) };
    if mutex.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    let result = unsafe { WaitForSingleObject(mutex, 0) };
    match result {
        WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(mutex)),
        WAIT_TIMEOUT => {
            unsafe { CloseHandle(mutex) };
            Ok(None)
        }
        _ => {
            unsafe { CloseHandle(mutex) };
            Err(std::io::Error::last_os_error().into())
        }
    }
}

#[cfg(windows)]
impl Drop for Lock {
    fn drop(&mut self) {
        use windows_sys::Win32::{Foundation::CloseHandle, System::Threading::ReleaseMutex};
        unsafe {
            ReleaseMutex(self._mutex);
            CloseHandle(self._mutex);
        }
    }
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().context("File has no parent directory")?;
    let (mut temp, temporary) = atomic_temp(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    let result = (|| {
        temp.write_all(bytes)?;
        temp.sync_all()?;
        drop(temp);
        #[cfg(windows)]
        persist_windows(&temporary, path)?;
        #[cfg(not(windows))]
        fs::rename(&temporary, path)?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

static NEXT_ATOMIC_TEMP: AtomicU64 = AtomicU64::new(0);

fn atomic_temp(parent: &Path) -> Result<(File, PathBuf)> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for _ in 0..100 {
        let sequence = NEXT_ATOMIC_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(
            ".svcnest-atomic-{}-{stamp}-{sequence}",
            std::process::id()
        ));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(anyhow::anyhow!(
        "Cannot allocate a unique temporary file for atomic update"
    ))
}

#[cfg(windows)]
fn persist_windows(temporary_path: &Path, path: &Path) -> Result<()> {
    use std::{os::windows::ffi::OsStrExt, ptr::null, thread, time::Duration};
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, ReplaceFileW,
    };

    let wide = |value: &Path| {
        value
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let temporary = wide(temporary_path);
    let destination = wide(path);

    let mut last_error = None;
    for _ in 0..500 {
        let replaced = if path.is_file() {
            unsafe {
                ReplaceFileW(
                    destination.as_ptr(),
                    temporary.as_ptr(),
                    null(),
                    0,
                    null(),
                    null(),
                )
            }
        } else {
            unsafe {
                MoveFileExW(
                    temporary.as_ptr(),
                    destination.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            }
        };
        if replaced != 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(5 | 32 | 33)) {
            return Err(error.into());
        }
        last_error = Some(error);
        thread::sleep(Duration::from_millis(2));
    }
    Err(last_error
        .unwrap_or_else(|| std::io::Error::other("Windows file replacement timed out"))
        .into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn keep_fresh_advances_held_files_without_recreating_removed_ones() {
        let temp = tempfile::tempdir().unwrap();
        let paths = Paths::discover(Some(temp.path().join("state"))).unwrap();
        let lock_path = paths.runtime.join("svc-api.lock");
        let _lock = Lock::try_acquire(&lock_path).unwrap().unwrap();
        let old = SystemTime::now() - Duration::from_secs(7 * 24 * 60 * 60);
        File::open(&lock_path).unwrap().set_modified(old).unwrap();

        assert!(runtime_files(&paths).contains(&lock_path));
        assert!(runtime_files(&paths).contains(&paths.daemon_lock()));
        keep_fresh(&lock_path).unwrap();
        let modified = fs::metadata(&lock_path).unwrap().modified().unwrap();
        assert!(modified > SystemTime::now() - Duration::from_secs(60));

        let removed = paths.runtime.join("svc-gone.lock");
        assert!(keep_fresh(&removed).is_err());
        assert!(!removed.exists());
        let _ = fs::remove_dir_all(&paths.runtime);
    }
}
