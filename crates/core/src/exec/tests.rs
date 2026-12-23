use std::{fs, os::unix::fs::symlink};

use super::{ExecRequest, policy::ExecPolicy};
use crate::ExecProfile;

#[test]
fn both_profiles_preserve_command_and_workspace_boundaries() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("repo");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("file"), "").unwrap();
    symlink(temp.path(), root.join("outside")).unwrap();

    for profile in [ExecProfile::ReadOnly, ExecProfile::Build] {
        let policy = ExecPolicy::new(&root, profile);
        let prepare = |cmd: &str, workdir: Option<&str>| {
            policy.authorize(ExecRequest {
                cmd: cmd.to_owned(),
                workdir: workdir.map(str::to_owned),
            })
        };
        let cmd = "cat file | grep '例子'";
        let prepared = prepare(cmd, Some("src")).unwrap();
        assert_eq!(prepared.cmd, cmd);
        assert_eq!(prepared.workdir, root.join("src"));
        assert_eq!(prepare(&"a".repeat(8192), None).unwrap().workdir, root);
        assert!(prepare(&"例".repeat(2731), None).is_err());
        assert!(prepare(" \t", None).is_err());
        for dir in ["/", "..", "src/..", "file", "missing", "outside"] {
            assert!(prepare("pwd", Some(dir)).is_err(), "{profile:?} {dir}");
        }
    }
}

#[test]
fn tool_arguments_cannot_override_execution_settings() {
    for key in ["profile", "env", "command_timeout", "sandbox"] {
        let args = serde_json::json!({"cmd": "pwd", (key): "build"});
        assert!(
            serde_json::from_value::<ExecRequest>(args).is_err(),
            "{key}"
        );
    }
}

#[test]
fn legacy_build_cannot_gain_command_execution_from_deserialization() {
    let settings: crate::ExecSettings = serde_json::from_str(r#"{"profile":"build"}"#).unwrap();
    assert_eq!(settings.effective_profile(), ExecProfile::ReadOnly);
    assert!(
        serde_json::from_str::<crate::ExecSettings>(
            r#"{"profile":"build","policy_version":"future"}"#
        )
        .is_err()
    );
    let dir = tempfile::tempdir().unwrap();
    let runtime = super::ExecRuntime::new(dir.path(), &settings).unwrap();
    assert!(!runtime.is_build());
    let mut settings = crate::ExecSettings::default();
    assert!(settings.upgrade_legacy_build().is_err());
}

#[test]
fn isolated_cache_excludes_credentials_config_symlinks_and_unlocked_packages() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let src = root.join("host");
    let dest = root.join("fresh");
    let archives = "registry/cache/index.crates.io-1949cf8c6b5b557f";
    fs::create_dir_all(src.join(archives)).unwrap();
    fs::write(src.join("credentials.toml"), "secret").unwrap();
    fs::write(src.join("config.toml"), "host setting").unwrap();
    fs::write(src.join(archives).join("a-1.crate"), "locked").unwrap();
    fs::write(src.join(archives).join("other-1.crate"), "unrelated").unwrap();
    symlink(
        src.join("credentials.toml"),
        src.join(archives).join("b-1.crate"),
    )
    .unwrap();
    let lock = ["a","b","../secret"].map(|name| format!("[[package]]\nname='{name}'\nversion='1'\nsource='registry+https://github.com/rust-lang/crates.io-index'\n")).join("");
    fs::write(root.join("Cargo.lock"), lock).unwrap();
    super::cache::seed(&root, &src, &dest).unwrap();
    assert_eq!(
        fs::read_to_string(dest.join(archives).join("a-1.crate")).unwrap(),
        "locked"
    );
    assert_eq!(fs::read_dir(dest.join(archives)).unwrap().count(), 1);
    assert!(!dest.join("credentials.toml").exists());
    assert!(!dest.join("config.toml").exists());
}
