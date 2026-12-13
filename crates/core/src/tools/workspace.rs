use std::{
    ffi::OsStr,
    fs::File,
    io,
    path::{Component, Path, PathBuf},
};

use rustix::fs::OFlags;

pub(super) const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub(super) struct Workspace {
    pub(super) root: PathBuf,
    pub(super) directory: File,
}

impl Workspace {
    pub(super) fn open(root: &Path) -> io::Result<Self> {
        let root = root.canonicalize()?;
        let directory = rustix::fs::open(&root, DIRECTORY, rustix::fs::Mode::empty())?;
        Ok(Self {
            root,
            directory: File::from(directory),
        })
    }
}

pub(super) fn relative_components(path: &Path) -> io::Result<Vec<&OsStr>> {
    path.components()
        .filter_map(|part| match part {
            Component::CurDir => None,
            Component::Normal(name) => Some(Ok(name)),
            _ => Some(Err(io::Error::other(
                "expected a workspace-relative path without '..'",
            ))),
        })
        .collect()
}
