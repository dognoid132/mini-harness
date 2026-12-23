mod descendants;
pub(crate) use descendants::CommandTag;
pub(crate) mod permissions;
mod seatbelt;
#[cfg(test)]
mod tests;

use permissions::SandboxPermissions;
use seatbelt::SeatbeltPolicy;
use std::{io, path::Path};
use tokio::process::Command;

const SANDBOX: &str = "/usr/bin/sandbox-exec";

pub(crate) struct SandboxManager {
    policy: SeatbeltPolicy,
}

impl SandboxManager {
    pub(crate) fn new(permissions: SandboxPermissions) -> io::Result<Self> {
        if !Path::new(SANDBOX).is_file() {
            return Err(io::Error::other("macOS sandbox-exec is unavailable"));
        }
        Ok(Self {
            policy: SeatbeltPolicy::compile(permissions)?,
        })
    }

    pub(crate) fn transform(
        &self,
        cmd: &str,
        workdir: &Path,
    ) -> io::Result<(Command, Option<CommandTag>)> {
        let mut command = Command::new(SANDBOX);
        let tag = self.policy.apply(&mut command)?;
        command
            .args(["--", "/bin/zsh", "-dfc", cmd])
            .current_dir(workdir);
        Ok((command, tag))
    }
}
