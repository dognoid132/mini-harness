use std::{
    env,
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::protocol::SessionId;

const SUFFIX: &str = ".session";

fn directory() -> PathBuf {
    env::var_os("MINI_HARNESS_SESSION_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".mini-harness/sessions"))
}

fn record_path(directory: &Path, id: SessionId) -> PathBuf {
    directory.join(format!("{}{SUFFIX}", id.0))
}

pub(crate) fn create() -> io::Result<SessionId> {
    let dir = directory();
    fs::create_dir_all(&dir)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let mut id = u64::try_from(now.as_millis()).map_err(io::Error::other)?;

    loop {
        let path = record_path(&dir, SessionId(id));
        match OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(_) => return Ok(SessionId(id)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                id = id
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("session IDs exhausted"))?;
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn ensure_exists(id: SessionId) -> io::Result<()> {
    let path = record_path(&directory(), id);
    if fs::metadata(&path)?.is_file() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session record is not a file",
        ))
    }
}

pub(crate) fn latest_id() -> io::Result<Option<SessionId>> {
    let entries = match fs::read_dir(directory()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };

    let mut latest = None;
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(SUFFIX))
                .and_then(|value| value.parse::<u64>().ok())
        {
            latest = latest.max(Some(id));
        }
    }
    Ok(latest.map(SessionId))
}

pub(crate) fn delete(id: SessionId) -> io::Result<()> {
    fs::remove_file(record_path(&directory(), id))
}
