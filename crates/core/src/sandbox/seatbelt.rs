use std::{ffi::OsString, fmt::Write, io, path::Path};
use tokio::process::Command;

use super::{
    CommandTag,
    permissions::{NetworkPolicy, ProgramPolicy, SandboxPermissions},
};

enum Access {
    Read,
    Write,
    Deny,
}

pub(super) struct SeatbeltPolicy {
    source: String,
    parameters: Vec<OsString>,
    tag_build: bool,
}

impl SeatbeltPolicy {
    pub(super) fn compile(permissions: SandboxPermissions) -> io::Result<Self> {
        let fs = permissions.filesystem;
        let mut policy = Self {
            source: String::new(),
            parameters: Vec::new(),
            tag_build: matches!(permissions.programs, ProgramPolicy::Build),
        };
        match permissions.programs {
            ProgramPolicy::Inspection => {
                let [root] = fs.readable_roots.as_slice() else {
                    return Err(io::Error::other("inspection requires one workspace"));
                };
                if !fs.writable_roots.is_empty() {
                    return Err(io::Error::other("inspection does not allow write grants"));
                }
                policy.source.push_str(include_str!("seatbelt.sbpl"));
                policy.parameter("WORKSPACE", root)?;
            }
            ProgramPolicy::Build => {
                policy.source.push_str(include_str!("base.sbpl"));
                policy
                    .source
                    .push_str("\n(allow file-read-data (literal (param \"COMMAND_TAG\")))\n");
                for path in &fs.readable_roots {
                    policy.root(Access::Read, path)?;
                }
                for path in &fs.writable_roots {
                    if fs
                        .readable_roots
                        .iter()
                        .any(|read| read.starts_with(path) || path.starts_with(read))
                    {
                        return Err(io::Error::other(
                            "build writes must be separate from read-only roots",
                        ));
                    }
                    policy.root(Access::Write, path)?;
                }
            }
        }
        match permissions.network {
            NetworkPolicy::Denied => policy.source.push_str("\n(deny network*)\n"),
        }
        // Also cover a custom session store inside the workspace, including WAL/SHM.
        policy.source.push_str(
            r#"
(deny file-read* file-map-executable
  (regex #"/(\.mini-harness|\.ssh|\.aws|\.gnupg)(/|$)")
  (regex #"/sessions\.sqlite3(-[^/]*)?$")
  (regex #"/\.cargo/credentials(\.toml)?$")
  (regex #"/\.env(\.[^/]*)?$"))
"#,
        );
        for path in &fs.denied_roots {
            policy.root(Access::Deny, path)?;
        }
        Ok(policy)
    }

    fn parameter(&mut self, name: &str, path: &Path) -> io::Result<()> {
        if !path.is_absolute() || path == Path::new("/") {
            return Err(io::Error::other("invalid sandbox root"));
        }
        let mut param = OsString::from(format!("-D{name}="));
        param.push(path);
        self.parameters.push(param);
        Ok(())
    }

    fn root(&mut self, access: Access, path: &Path) -> io::Result<()> {
        let key = format!("ROOT_{}", self.parameters.len());
        self.parameter(&key, path)?;
        let operation = match access {
            Access::Read => "allow file-read* file-map-executable",
            Access::Write => "allow file-read* file-write* file-map-executable",
            Access::Deny => "deny file-read* file-write* file-map-executable",
        };
        if !matches!(access, Access::Deny) {
            writeln!(
                self.source,
                "(allow file-read-metadata (path-ancestors (param \"{key}\")))"
            )
            .unwrap();
        }
        writeln!(self.source, "({operation} (subpath (param \"{key}\")))").unwrap();
        if matches!(access, Access::Write) {
            writeln!(
                self.source,
                "(deny file-write-unlink (literal (param \"{key}\")))"
            )
            .unwrap();
        }
        Ok(())
    }

    pub(super) fn apply(&self, command: &mut Command) -> io::Result<Option<CommandTag>> {
        command.arg("-p").arg(&self.source).args(&self.parameters);
        if !self.tag_build {
            return Ok(None);
        }
        let tag = CommandTag::new()?;
        command.arg(format!(
            "-DCOMMAND_TAG={}",
            tag.allowed.to_str().map_err(io::Error::other)?
        ));
        Ok(Some(tag))
    }
}
