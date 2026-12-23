# mini-harness
Under development！

mini-harness is a Rust terminal assistant powered by DeepSeek. It can inspect
code, edit an existing file, run offline Rust builds and tests on macOS, and
resume saved conversations.

## Install and start

With stable Rust and a C compiler installed, run this from the repository root.

```sh
cargo install --path crates/cli --locked
```

Set your DeepSeek API key in zsh, then run `harness` in the project you want
to work on. The key prompt hides your input.

```zsh
read -rs 'DEEPSEEK_API_KEY?DeepSeek API key: '
echo
export DEEPSEEK_API_KEY
harness
```

Type a question and press Enter. Each question queues a new round. Model
requests use your DeepSeek account and may include tool output. To run from
source, use `cargo run --locked --bin harness` at the repository root.

## Enable workspace tools on macOS

Only `echo` is enabled by default. Use `--no-tools` to disable all tools or
repeat `--allow-tool` to choose the exact set.

**Read-only inspection** with `find`, `grep` and `cat`

```sh
harness --allow-tool exec_command
```

**Offline Cargo tests, Git inspection and single-file edits**

```sh
harness --allow-tool exec_command --exec-profile build \
  --allow-tool apply_patch --tool-mode on-demand
```

- `build` runs project code in a macOS sandbox. Shell commands cannot write
  to the repository or use the network. Install Apple's Command Line Tools
  or Xcode. In a trusted checkout with a root `Cargo.lock`, run
  `cargo fetch --locked` before starting to cache crates.io dependencies.
- **`apply_patch` edits one existing file per call without asking again.**
  Remove `--allow-tool apply_patch` for builds without edits. On-demand mode lets the model discover
  the patch tool when needed. The default mode declares it immediately.

## REPL commands

| Command | Action |
| --- | --- |
| `/compact` | Summarize older turns while keeping the full transcript. |
| `/cancel <round_id>` | Cancel the running round using the ID printed after `started`. |
| `/resume [session_id]` | Reopen a session and replay completed conversations. Omit the ID for the newest other session. |
| `/settings tool-mode <direct\|on-demand>` | Change tool visibility while idle. |
| `/delete <session_id>` | Permanently delete a saved session other than the current one. |
| `/quit` | Finish queued work and exit. Ctrl-D also works. |

Sessions are stored in `.mini-harness/sessions` under the launch directory by
default. Start there again and enter `/resume` before your first question to
continue. Startup flags apply to new sessions. **Resuming restores saved tool
permissions even if you started with `--no-tools`.**

See [configuration](docs/configuration.md) for storage, offline builds and
legacy build permissions, or [try the sample workspace](examples/README.md).
