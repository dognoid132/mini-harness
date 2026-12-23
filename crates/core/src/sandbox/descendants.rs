//! A detached child may change its session, environment, cwd and descriptors.
//! Tag the inherited Seatbelt policy instead. Never signal on a PID alone.
use std::{
    ffi::CString,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    time::{Duration, Instant},
};

use tempfile::TempDir;

const FILTER_PATH: i32 = 1;
const PROC_UID_ONLY: u32 = 4;

unsafe extern "C" {
    static SANDBOX_CHECK_NO_REPORT: i32;
    fn sandbox_check(pid: libc::pid_t, operation: *const libc::c_char, filter: i32, ...) -> i32;
}

pub(crate) struct CommandTag {
    _directory: TempDir,
    pub(super) allowed: CString,
    control: CString,
    created: u64,
}

impl CommandTag {
    pub(super) fn new() -> io::Result<Self> {
        // Two empty, existing files in a fresh private directory outside the grants.
        // Ordinary unsandboxed processes can read both. Other builds can read neither.
        let directory = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/private/tmp")?;
        let marker = |name: &str| -> io::Result<CString> {
            let file = directory.path().join(name);
            fs::File::create_new(&file)?;
            CString::new(file.as_os_str().as_bytes()).map_err(io::Error::other)
        };
        Ok(Self {
            allowed: marker("a")?,
            control: marker("b")?,
            created: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_secs(),
            _directory: directory,
        })
    }

    fn matches(&self, pid: i32) -> bool {
        // SAFETY: both paths are NUL-terminated and live throughout each query.
        let check = |file: &CString| unsafe {
            sandbox_check(
                pid,
                c"file-read-data".as_ptr(),
                FILTER_PATH | SANDBOX_CHECK_NO_REPORT,
                file.as_ptr(),
            )
        };
        check(&self.allowed) == 0 && check(&self.control) == 1
    }

    pub(crate) fn reap_detached(&self, leader: i32) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let mut found = false;
            for pid in user_processes()? {
                if pid <= 1 || pid == leader {
                    continue;
                }
                let Some(birth) = started(pid) else { continue };
                if birth.0 < self.created || !self.matches(pid) || started(pid) != Some(birth) {
                    continue;
                }
                found = true;
                // SAFETY: a positive PID of this user's process with this specific
                // command's policy, rechecked for PID reuse immediately before kill.
                if unsafe { libc::kill(pid, libc::SIGKILL) } < 0 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::ESRCH) {
                        return Err(error);
                    }
                }
            }
            if !found {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(
                    "detached command descendants did not exit",
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn started(pid: i32) -> Option<(u64, u64)> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: PROC_PIDTBSDINFO writes one proc_bsdinfo; only read a full response.
    unsafe {
        if libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        ) != size
        {
            return None;
        }
        let info = info.assume_init();
        (info.pbi_uid == libc::geteuid()).then_some((info.pbi_start_tvsec, info.pbi_start_tvusec))
    }
}

fn user_processes() -> io::Result<Vec<i32>> {
    let mut pids = vec![0i32; 1024];
    loop {
        let bytes = size_of_val(pids.as_slice()) as i32;
        // SAFETY: caller-owned, writable PID buffer. proc_listpids returns bytes.
        let n = unsafe {
            libc::proc_listpids(
                PROC_UID_ONLY,
                libc::geteuid(),
                pids.as_mut_ptr().cast(),
                bytes,
            )
        };
        if n <= 0 {
            return Err(io::Error::last_os_error());
        }
        if n < bytes {
            pids.truncate(n as usize / size_of::<i32>());
            return Ok(pids);
        }
        pids.resize(pids.len() * 2, 0);
    }
}
