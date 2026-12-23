use std::path::PathBuf;

pub(crate) struct SandboxPermissions {
    pub filesystem: FileSystemPolicy,
    pub network: NetworkPolicy,
    pub programs: ProgramPolicy,
}

pub(crate) struct FileSystemPolicy {
    pub readable_roots: Vec<PathBuf>,
    pub writable_roots: Vec<PathBuf>,
    pub denied_roots: Vec<PathBuf>,
}

pub(crate) enum NetworkPolicy {
    Denied,
}

pub(crate) enum ProgramPolicy {
    Inspection,
    Build,
}
