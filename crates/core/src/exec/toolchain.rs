use std::{
    env, io,
    path::{Path, PathBuf},
};

/// Resolve local installations directly. Never run PATH shims or project overrides
/// outside Seatbelt to discover a compiler.
pub(super) struct Toolchain {
    pub rust: PathBuf,
    pub developer: PathBuf,
    pub sdk: PathBuf,
    pub bin_path: std::ffi::OsString,
}

impl Toolchain {
    pub fn discover(workspace: &Path, home: &Path) -> io::Result<Self> {
        let rustup = env::var_os("RUSTUP_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".rustup"))
            .join("toolchains");
        let stable = format!("stable-{}-apple-darwin", env::consts::ARCH);
        let rust = [
            rustup.join(stable),
            PathBuf::from("/opt/homebrew/opt/rust"),
            PathBuf::from("/usr/local/opt/rust"),
        ]
        .into_iter()
        .filter_map(|path| path.canonicalize().ok())
        .find(|path| {
            !path.starts_with(workspace)
                && ["cargo", "rustc", "rustdoc"]
                    .iter()
                    .all(|name| installed(path, "bin", name))
        })
        .ok_or_else(|| {
            io::Error::other("Build requires a local stable Rust toolchain (rustup or Homebrew)")
        })?;

        let developer = [
            "/Library/Developer/CommandLineTools",
            "/Applications/Xcode.app/Contents/Developer",
        ]
        .into_iter()
        .filter_map(|path| Path::new(path).canonicalize().ok())
        .find(|path| !path.starts_with(workspace) && installed(path, "usr/bin", "git"))
        .ok_or_else(|| {
            io::Error::other("Build requires Apple Command Line Tools or Xcode with Git")
        })?;
        let tools = if developer
            .join("Toolchains/XcodeDefault.xctoolchain")
            .is_dir()
        {
            developer.join("Toolchains/XcodeDefault.xctoolchain")
        } else {
            developer.clone()
        };
        let sdk = [
            "SDKs/MacOSX.sdk",
            "Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk",
        ]
        .into_iter()
        .filter_map(|path| developer.join(path).canonicalize().ok())
        .find(|sdk| sdk.starts_with(&developer))
        .ok_or_else(|| io::Error::other("macOS SDK unavailable"))?;
        if !installed(&tools, "usr/bin", "clang") || !installed(&tools, "usr/bin", "ld") {
            return Err(io::Error::other("Apple compiler or linker unavailable"));
        }
        let bin_path = env::join_paths([
            rust.join("bin"),
            tools.join("usr/bin"),
            developer.join("usr/bin"),
            "/usr/bin".into(),
            "/bin".into(),
        ])
        .map_err(io::Error::other)?;
        Ok(Self {
            rust,
            developer,
            sdk,
            bin_path,
        })
    }
}

fn installed(root: &Path, bin: &str, name: &str) -> bool {
    root.join(bin)
        .join(name)
        .canonicalize()
        .is_ok_and(|file| file.starts_with(root) && file.is_file())
}
