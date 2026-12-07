use std::{
    env,
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use super::{SessionId, SessionState};

const SUFFIX: &str = ".session";

fn directory() -> PathBuf {
    env::var_os("MINI_HARNESS_SESSION_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".mini-harness/sessions"))
}

fn record_path(directory: &Path, id: SessionId) -> PathBuf {
    directory.join(format!("{id}{SUFFIX}"))
}

pub(crate) fn create() -> io::Result<SessionId> {
    let dir = directory();
    fs::create_dir_all(&dir)?;
    loop {
        let id = SessionId::new();
        let path = record_path(&dir, id);
        match OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(_) => return Ok(id),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn load_state(id: SessionId) -> io::Result<SessionState> {
    let path = record_path(&directory(), id);
    if fs::metadata(&path)?.is_file() {
        // The session record currently stores only the identity in its filename.
        Ok(SessionState::default())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session record is not a file",
        ))
    }
}

pub(crate) fn latest_id(exclude: Option<SessionId>) -> io::Result<Option<SessionId>> {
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
                .and_then(|value| value.parse::<SessionId>().ok())
            && Some(id) != exclude
        {
            let millis = if let Some(timestamp) = id.0.get_timestamp() {
                let (seconds, nanos) = timestamp.to_unix();
                u128::from(seconds) * 1000 + u128::from(nanos / 1_000_000)
            } else {
                entry
                    .metadata()?
                    .modified()?
                    .duration_since(UNIX_EPOCH)
                    .map_err(io::Error::other)?
                    .as_millis()
            };
            latest = latest.max(Some((millis, id.0)));
        }
    }
    Ok(latest.map(|(_, uuid)| SessionId(uuid)))
}

pub(crate) fn delete(id: SessionId) -> io::Result<()> {
    fs::remove_file(record_path(&directory(), id))
}
