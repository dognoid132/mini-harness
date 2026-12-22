# mini-harness
Under development！

mini-harness is a Rust terminal assistant for coding with DeepSeek. It can
inspect a workspace, edit a file and resume a saved conversation.

## Install

Use a recent stable Rust toolchain and a C compiler. Run this from the repository root.

```sh
cargo install --path crates/cli --locked
```

## Start a conversation

Set `DEEPSEEK_API_KEY` in your shell. In zsh, enter it at the hidden prompt.

```zsh
read -rs 'DEEPSEEK_API_KEY?DeepSeek API key: '
echo
export DEEPSEEK_API_KEY
```

Run `harness` in your project directory. To run from source, use
`cargo run --locked --bin harness` at the repository root.

```sh
harness
```

Type a question and press Enter. Each question queues a new round. Model
requests use your DeepSeek account.

## Use workspace tools

On macOS, start a new session with read-only shell commands and single-file
edits enabled. Edits apply without an additional confirmation.

```sh
harness --allow-tool exec_command --allow-tool apply_patch
```

Add `--tool-mode on-demand` to let the model discover the patch tool when needed.
Workspace tools are off by default. Use `harness --no-tools` for a new chat
without tools. Resuming a session restores its saved permissions.

## REPL commands

| Command | Action |
| --- | --- |
| `/compact` | Summarize older turns while keeping the full transcript. |
| `/cancel <round_id>` | Cancel the running round using its `started` ID. |
| `/resume [session_id]` | Reopen a saved session, defaulting to the newest other session. |
| `/settings tool-mode <direct\|on-demand>` | Change tool visibility when idle. |
| `/delete <session_id>` | Delete a saved session other than the current one. |
| `/quit` | Finish accepted work and exit. Ctrl-D on an empty line also works. |

See [configuration](docs/configuration.md) for storage and permissions or
[try the sample workspace](examples/README.md).
