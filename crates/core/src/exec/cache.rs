use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use serde::Deserialize;

#[derive(Deserialize)]
struct Lockfile {
    package: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    source: Option<String>,
}

// Only import the public sparse index entries and archives selected by Cargo.lock.
// Never expose host Cargo configuration, credentials, unpacked sources or git checkouts.
pub(super) fn seed(workspace: &Path, cargo: &Path, isolated: &Path) -> io::Result<()> {
    const INDEX: &str = "index.crates.io-1949cf8c6b5b557f";
    let Ok(lock) = open_file(&workspace.join("Cargo.lock")) else {
        return Ok(());
    };
    let mut input = String::new();
    if lock
        .take(4 * 1024 * 1024)
        .read_to_string(&mut input)
        .is_err()
    {
        return Ok(());
    }
    let Ok(lock) = toml::from_str::<Lockfile>(&input) else {
        return Ok(());
    };
    let registry = cargo.join("registry");
    let target = isolated.join("registry");
    let index = Path::new("index").join(INDEX);
    let archive = Path::new("cache").join(INDEX);
    copy(&registry, &target, &index.join("config.json"))?;
    for package in lock.package {
        if package.source.as_deref()
            != Some("registry+https://github.com/rust-lang/crates.io-index")
        {
            continue;
        }
        let name = package.name;
        let version = package.version;
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            || !version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        let prefix = match lower.len() {
            1 | 2 => lower.len().to_string(),
            3 => format!("3/{}", &lower[..1]),
            _ => format!("{}/{}", &lower[..2], &lower[2..4]),
        };
        copy(
            &registry,
            &target,
            &index.join(".cache").join(prefix).join(lower),
        )?;
        copy(
            &registry,
            &target,
            &archive.join(format!("{name}-{version}.crate")),
        )?;
    }
    Ok(())
}

fn open_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

fn copy(root: &Path, dest: &Path, relative: &Path) -> io::Result<()> {
    let source = root.join(relative);
    if source.canonicalize().ok().as_deref() != Some(source.as_path()) {
        return Ok(());
    }
    let Ok(mut input) = open_file(&source) else {
        return Ok(());
    };
    let output = dest.join(relative);
    fs::create_dir_all(output.parent().unwrap())?;
    io::copy(&mut input, &mut File::create(output)?)?;
    Ok(())
}
