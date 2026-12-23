use serde_json::{Value, json};
use std::{fs, net::TcpListener, os::unix::fs::symlink, path::Path, process::Command};

use super::{EXEC_COMMAND, ToolSetup, configured, invoke};
use crate::ExecProfile;

const SOURCE: &str = r#"pub fn double(n: i32) -> i32 {
    n + 2
}

#[test]
fn doubles_seven() {
    assert_eq!(double(7), 14);
}
"#;

pub(super) fn fixture(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), SOURCE).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='demo'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n[[package]]\nname='demo'\nversion='0.1.0'\n",
    )
    .unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        let output = Command::new("/usr/bin/git")
            .current_dir(root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

fn build(root: &Path) -> ToolSetup {
    let mut settings = configured(root, &[EXEC_COMMAND]);
    settings.exec.profile = ExecProfile::Build;
    ToolSetup::builtins(&settings).unwrap()
}

async fn shell(tools: &ToolSetup, cmd: &str, success: bool) -> Value {
    let out = invoke(tools, EXEC_COMMAND, json!({"cmd":cmd})).await;
    assert_eq!(!out.is_error, success, "{cmd}: {}", out.text);
    serde_json::from_str(&out.text).unwrap()
}

#[tokio::test]
#[ignore = "requires native macOS Seatbelt and the Rust and Apple toolchains"]
async fn macos_offline_cargo_and_git() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("a project (fixture)");
    fixture(&root);
    let tools = build(&root);
    let index = fs::read(root.join(".git/index")).unwrap();
    assert_eq!(
        shell(&tools, "git status --porcelain", true).await["stdout"],
        ""
    );
    assert!(
        shell(&tools, "git log -1 --oneline", true).await["stdout"]
            .as_str()
            .unwrap()
            .contains("fixture")
    );
    shell(&tools, "cargo check --frozen", true).await;
    let failed = shell(&tools, "cargo test --frozen", false).await;
    assert_eq!(failed["exit_code"], 101, "{failed}");
    assert!(
        failed["stdout"].as_str().unwrap().contains("doubles_seven"),
        "{failed}"
    );
    fs::write(root.join("src/lib.rs"), SOURCE.replace("n + 2", "n * 2")).unwrap();
    shell(&tools, "cargo test --frozen", true).await;
    let diff = shell(&tools, "git diff", true).await;
    assert!(diff["stdout"].as_str().unwrap().contains("+    n * 2"));
    shell(&tools, "git add src/lib.rs", false).await;
    assert_eq!(index, fs::read(root.join(".git/index")).unwrap());
    assert!(!root.join("target").exists());
}

#[tokio::test]
#[ignore = "requires native macOS Seatbelt, local Rust, and itoa 1.0.18 in the Cargo cache"]
async fn macos_locked_dependency_is_imported_without_host_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fixture(root);
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='demo'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nitoa='=1.0.18'\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        r#"version = 4
[[package]]
name = "demo"
version = "0.1.0"
dependencies = ["itoa"]

[[package]]
name = "itoa"
version = "1.0.18"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "8f42a60cbdf9a97f5d2305f08a87dc4e09308d1276d28c869c684d7777685682"
"#,
    )
    .unwrap();
    let tools = build(root);
    shell(&tools, "cargo check --frozen", true).await;
    shell(
        &tools,
        "test ! -f \"$CARGO_HOME/credentials.toml\" && test ! -f \"$CARGO_HOME/config.toml\"",
        true,
    )
    .await;
}

#[tokio::test]
#[ignore = "requires native macOS Seatbelt and the Rust and Apple toolchains"]
async fn macos_build_scripts_and_tests_are_confined() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    fixture(&root);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    fs::write(dir.path().join("private"), "private").unwrap();
    symlink(dir.path().join("private"), root.join("escape")).unwrap();
    for file in [
        ".ssh/id_rsa",
        ".cargo/credentials.toml",
        "custom/sessions.sqlite3",
        ".mini-harness/history",
        ".env",
    ] {
        fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        fs::write(root.join(file), "fixture secret").unwrap();
    }
    let tools = build(&root);
    for cmd in [
        "cat ../private",
        "cat escape",
        "cat .ssh/id_rsa",
        "cat .cargo/credentials.toml",
        "cat custom/sessions.sqlite3",
        "cat .mini-harness/history",
        "cat .env",
        "echo bad > .git/config",
        "echo bad > src/lib.rs",
        "echo bad > ../private",
        "ln -s \"$PWD/src/lib.rs\" \"$TMPDIR/link\" && echo bad > \"$TMPDIR/link\"",
    ] {
        let result = shell(&tools, cmd, false).await;
        assert_eq!(result["stdout"], "", "{cmd}");
    }
    // Fingerprint just the nested package, without enumerating the forbidden fixtures.
    let package = root.join("package");
    fixture(&package);
    let check = r#"
        use std::{fs, env, net::{TcpStream, TcpListener}, time::Duration};
        assert!(env::var_os("DEEPSEEK_API_KEY").is_none());
        assert!(fs::read("../escape").is_err());
        assert!(fs::read("../.ssh/id_rsa").is_err());
        assert!(fs::read("../custom/sessions.sqlite3").is_err());
        assert!(fs::write("src/lib.rs","bad").is_err());
        assert!(fs::write(".git/injected","bad").is_err());
        assert!(TcpStream::connect("ADDRESS").is_err());
        let external = "192.0.2.1:443".parse().unwrap();
        let denied = TcpStream::connect_timeout(&external, Duration::from_secs(1)).unwrap_err();
        assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(TcpListener::bind("127.0.0.1:0").is_err());
        fs::write(env::temp_dir().join("scratch"), b"ok").unwrap();
    "#
    .replace("ADDRESS", &listener.local_addr().unwrap().to_string());
    fs::write(package.join("build.rs"), format!("fn main() {{ {check} }}")).unwrap();
    fs::write(
        package.join("src/lib.rs"),
        format!("#[test] fn confined() {{ {check} }}"),
    )
    .unwrap();
    shell(&tools, "cd package && cargo test --frozen", true).await;
    assert_eq!(
        fs::read_to_string(dir.path().join("private")).unwrap(),
        "private"
    );
    assert!(!package.join(".git/injected").exists());
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
#[ignore = "requires native macOS Seatbelt and the Rust and Apple toolchains"]
async fn macos_detached_descendant_is_cleaned_after_leader_exits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fixture(root);
    fs::write(root.join("child.rs"), r#"
        use std::{os::unix::process::CommandExt, process::{Command, Stdio}};
        unsafe extern "C" { fn setsid() -> i32; }
        fn main() {
            let mut cmd = Command::new("/bin/sleep");
            cmd.arg("12.761").env_clear().stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            unsafe { cmd.pre_exec(|| if setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) }); }
            let child = cmd.spawn().unwrap();
            println!("{}",child.id());
        }
    "#).unwrap();
    let tools = build(root);
    let result = shell(
        &tools,
        "rustc child.rs -o \"$TMPDIR/child\" && \"$TMPDIR/child\"",
        true,
    )
    .await;
    let pid: i32 = result["stdout"].as_str().unwrap().trim().parse().unwrap();
    assert!(pid > 1);
    super::wait_until_reaped(pid).await;
}

#[tokio::test]
#[ignore = "uses real DeepSeek on a synthetic workspace and requires native Seatbelt"]
async fn c3_live_deepseek_build() {
    use crate::{
        Event, RoundOutcome, SessionHandle, SessionStore, ToolCallOutcome,
        model::DeepSeekModel,
        tools::{APPLY_PATCH, ToolMode},
    };
    use std::{sync::Arc, time::Duration};
    let key = std::env::var("DEEPSEEK_API_KEY").expect("missing DeepSeek credential");
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    fixture(&root);
    let mut settings = configured(&root, &[EXEC_COMMAND, APPLY_PATCH]);
    settings.exec.profile = ExecProfile::Build;
    settings.tools.mode = ToolMode::OnDemand;
    let mut handle = SessionHandle::new(
        SessionStore::new(temp.path().join("sessions")),
        settings,
        |s| DeepSeekModel::with_settings(Some(key), &s.model).map(Arc::new),
    )
    .await
    .unwrap();
    handle.submit_round("Fix the failing test by editing only the implementation in src/lib.rs. Within 8 steps use exec_command to run git status, then cargo test --frozen, then cat src/lib.rs. Use tool_search to discover the edit tool, then apply_patch in the next step. Verify with cargo test --frozen and git diff. Batch independent calls where possible. Use these exact commands as separate calls. Finish with a short summary.".into()).await.unwrap().unwrap();

    let mut calls = Vec::new();
    let mut results = Vec::new();
    tokio::time::timeout(Duration::from_secs(240), async {
        while let Some(event) = handle.next_event().await {
            match event {
                Event::ToolStarted { step, name, .. } => calls.push((step, name)),
                Event::ToolFinished { outcome, text, .. } => results.push((outcome, text)),
                Event::Finished {
                    outcome: RoundOutcome::Completed(_),
                    ..
                } => return,
                Event::Finished { .. } => panic!("live round failed after {calls:?}"),
                _ => {}
            }
        }
        panic!("session closed before completion");
    })
    .await
    .unwrap();
    handle.join_with_events(|_| {}).await.unwrap();
    println!("C3 calls: {calls:?}");
    assert_eq!(calls.len(), results.len());
    let index = |name: &str| calls.iter().position(|(_, n)| n == name).unwrap();
    let patch = index(APPLY_PATCH);
    let search = index("tool_search");
    assert!(calls[search].0 < calls[patch].0);
    assert_eq!(results[search].0, ToolCallOutcome::Succeeded);
    assert_eq!(results[patch].0, ToolCallOutcome::Succeeded);
    let saw = |i: usize, status: i32, text: &str| {
        if calls[i].1 != EXEC_COMMAND {
            return false;
        }
        let Ok(output) = serde_json::from_str::<Value>(&results[i].1) else {
            return false;
        };
        output["exit_code"] == status && output["stdout"].as_str().unwrap().contains(text)
    };
    for (status, text) in [(0, "On branch"), (101, "doubles_seven"), (0, "n + 2")] {
        assert!(
            (0..patch).any(|i| saw(i, status, text)),
            "missing pre-edit evidence: {text}"
        );
    }
    for text in ["1 passed", "diff --git a/src/lib.rs"] {
        assert!(
            (patch + 1..results.len()).any(|i| saw(i, 0, text)),
            "missing verification: {text}"
        );
    }
    let updated = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    assert!(updated.ends_with(SOURCE.split_once("#[test]").unwrap().1));
    assert!(!updated.contains("n + 2"));
}
