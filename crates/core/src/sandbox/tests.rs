use super::{SandboxManager, permissions::*};
use std::path::Path;

fn policy(root: &Path, writable: &Path) -> SandboxPermissions {
    SandboxPermissions {
        programs: ProgramPolicy::Build,
        network: NetworkPolicy::Denied,
        filesystem: FileSystemPolicy {
            readable_roots: vec![root.to_owned()],
            writable_roots: vec![writable.to_owned()],
            denied_roots: vec![root.join(".mini-harness")],
        },
    }
}

#[test]
fn unsafe_grants_fail_before_sandbox_launch() {
    let root = Path::new("/private/tmp/repo");
    for invalid in [
        root,
        Path::new("/"),
        root.parent().unwrap(),
        &root.join("target"),
        Path::new("relative"),
    ] {
        assert!(SandboxManager::new(policy(root, invalid)).is_err());
    }
    let mut inspection = policy(root, Path::new("/private/tmp/scratch"));
    inspection.programs = ProgramPolicy::Inspection;
    assert!(SandboxManager::new(inspection).is_err());
}

#[test]
fn workspace_and_shell_input_are_data_not_policy_source() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp
        .path()
        .canonicalize()
        .unwrap()
        .join("repo\" (allow default)");
    let manager = SandboxManager::new(policy(&root, &temp.path().join("scratch"))).unwrap();
    let cmd = "printf hello && git status";
    let (command, tag) = manager.transform(cmd, &root).unwrap();
    let actual = command.as_std();
    let args: Vec<_> = actual.get_args().collect();
    assert_eq!(actual.get_program(), "/usr/bin/sandbox-exec");
    assert_eq!(actual.get_current_dir(), Some(root.as_path()));
    assert_eq!(args[0], "-p");
    assert!(!args[1].to_string_lossy().contains("(allow default)"));
    assert!(args[1].to_string_lossy().contains("(deny network*)"));
    assert_eq!(args.last().unwrap().to_str(), Some(cmd));
    assert!(tag.is_some());
}
