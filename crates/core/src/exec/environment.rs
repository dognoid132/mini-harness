use std::{
    env, fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use super::{cache, toolchain::Toolchain};
use tempfile::TempDir;
use tokio::process::Command;

pub(super) struct BuildEnvironment {
    pub tools: Toolchain,
    pub scratch: TempDir,
    cargo_source: PathBuf,
    workspace: PathBuf,
    seeded: OnceLock<Result<(), String>>,
}

impl BuildEnvironment {
    pub fn new(workspace: &Path) -> io::Result<Self> {
        let home = std::env::home_dir()
            .ok_or_else(|| io::Error::other("missing home directory"))?
            .canonicalize()?;
        let cargo_source = env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".cargo"));
        let cargo_source = cargo_source.canonicalize().unwrap_or(cargo_source);
        if home.starts_with(workspace)
            || workspace.starts_with(home.join(".ssh"))
            || workspace.starts_with(home.join(".gnupg"))
            || workspace.starts_with(home.join(".aws"))
            || workspace.starts_with(home.join("Library/Keychains"))
            || cargo_source.starts_with(workspace)
            || workspace.starts_with(&cargo_source)
        {
            return Err(io::Error::other(
                "choose a project directory separate from HOME, credentials and CARGO_HOME",
            ));
        }
        let tools = Toolchain::discover(workspace, &home)?;
        let scratch = tempfile::Builder::new()
            .prefix("harness-build-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/private/tmp")?;
        if scratch.path().starts_with(workspace) {
            return Err(io::Error::other(
                "build directory must be outside the workspace",
            ));
        }
        for dir in ["home", "cargo", "target", "tmp"] {
            fs::create_dir(scratch.path().join(dir))?;
        }
        Ok(Self {
            tools,
            scratch,
            cargo_source,
            workspace: workspace.to_owned(),
            seeded: OnceLock::new(),
        })
    }

    pub fn ready(&self) -> bool {
        matches!(self.seeded.get(), Some(Ok(())))
    }

    // Once a command has run, no host code may write into the now untrusted tree.
    // OnceLock also serializes retries if a cancelled task left spawn_blocking running.
    pub fn seed_cache(&self) -> Result<(), String> {
        self.seeded
            .get_or_init(|| {
                cache::seed(
                    &self.workspace,
                    &self.cargo_source,
                    &self.scratch.path().join("cargo"),
                )
                .map_err(|e| e.to_string())
            })
            .clone()
    }
}

pub(super) fn apply(command: &mut Command, build: Option<&BuildEnvironment>) {
    command.env_clear().env("LC_ALL", "C");
    let Some(build) = build else {
        command
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/var/empty");
        return;
    };
    let root = build.scratch.path();
    command
        .env("PATH", &build.tools.bin_path)
        .env("HOME", root.join("home"))
        .env("CARGO_HOME", root.join("cargo"))
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("CARGO_NET_OFFLINE", "true")
        .env("TMPDIR", root.join("tmp"))
        .env("SDKROOT", &build.tools.sdk)
        .env("DEVELOPER_DIR", &build.tools.developer)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_PAGER", "cat");
}
