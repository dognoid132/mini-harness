# mini-harness

## Run with DeepSeek

Set `DEEPSEEK_API_KEY` in your environment, then run:

```sh
cargo run --bin harness
```

The CLI uses `deepseek-flash` through the DeepSeek Chat Completions API.
Each request has a 60-second timeout. Use `/cancel <round_id>` to stop the
local request for an active round.

### Workspace tools

On macOS, opt in when creating a session:

```sh
cargo run --bin harness -- --allow-tool exec_command --allow-tool apply_patch
```

`exec_command` runs one non-interactive zsh command with a read-only workspace,
a limited set of system inspection programs, no network, and bounded output.
It requires a working Seatbelt launcher. `apply_patch` replaces one unique
`old_text` match in an existing UTF-8 file and displays the committed result's
diff. Resuming a session reuses its saved tool policy.

On macOS, run the native process tests from a terminal that can launch
Seatbelt, outside any outer command sandbox:

```sh
cargo test -p core tools::workspace_tests::macos_ -- --ignored
```

With `DEEPSEEK_API_KEY` already set in that terminal, run the paid end-to-end
check against a synthetic fixture:

```sh
cargo test -p core b9_live_deepseek_workspace -- --ignored
```
