use std::{
    io,
    path::{Path, PathBuf},
};

use super::{ExecRequest, environment::BuildEnvironment};
use crate::{
    ExecProfile,
    sandbox::permissions::{FileSystemPolicy, NetworkPolicy, ProgramPolicy, SandboxPermissions},
    tools::workspace::relative_components,
};

const MAX_COMMAND_BYTES: usize = 8 * 1024;

pub(super) struct ExecPolicy {
    root: PathBuf,
    profile: ExecProfile,
}

pub(super) struct PreparedCommand {
    pub(super) cmd: String,
    pub(super) workdir: PathBuf,
}

impl ExecPolicy {
    pub(super) fn new(root: &Path, profile: ExecProfile) -> Self {
        Self {
            root: root.to_owned(),
            profile,
        }
    }

    pub(super) fn permissions(
        &self,
        build: Option<&BuildEnvironment>,
    ) -> io::Result<SandboxPermissions> {
        let mut filesystem = FileSystemPolicy {
            readable_roots: vec![self.root.clone()],
            writable_roots: Vec::new(),
            denied_roots: vec![self.root.join(".mini-harness")],
        };
        let programs = match (self.profile, build) {
            (ExecProfile::ReadOnly, None) => ProgramPolicy::Inspection,
            (ExecProfile::Build, Some(env)) => {
                if let Some(home) = std::env::home_dir() {
                    filesystem.denied_roots.push(home.join("Library/Keychains"));
                }
                filesystem
                    .readable_roots
                    .extend([env.tools.rust.clone(), env.tools.developer.clone()]);
                filesystem
                    .writable_roots
                    .push(env.scratch.path().to_owned());
                ProgramPolicy::Build
            }
            _ => {
                return Err(io::Error::other(
                    "execution environment does not match profile",
                ));
            }
        };
        Ok(SandboxPermissions {
            filesystem,
            network: NetworkPolicy::Denied,
            programs,
        })
    }

    pub(super) fn authorize(&self, request: ExecRequest) -> io::Result<PreparedCommand> {
        if request.cmd.trim().is_empty() || request.cmd.len() > MAX_COMMAND_BYTES {
            return Err(io::Error::other("cmd must be between 1 and 8192 bytes"));
        }
        let workdir = Path::new(request.workdir.as_deref().unwrap_or("."));
        relative_components(workdir)?;
        let workdir = self.root.join(workdir).canonicalize()?;
        if !workdir.starts_with(&self.root) || !workdir.is_dir() {
            return Err(io::Error::other(
                "workdir must resolve to a directory inside the workspace",
            ));
        }
        Ok(PreparedCommand {
            cmd: request.cmd,
            workdir,
        })
    }
}
