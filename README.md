# mini-harness
Under development！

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
diff. Resuming a session reuses its saved tool policy and mode. Direct declaration
is the default. To enable discovery for a new session:

```sh
cargo run --bin harness -- --tool-mode on-demand --allow-tool exec_command --allow-tool apply_patch
```

In on-demand mode, `exec_command` is visible from the first step. The model can
discover `apply_patch` with `tool_search` and call it starting on the next step
of the same round.

Once all rounds have finished, switch the current session's mode in the REPL:

```text
/settings tool-mode on-demand
/settings tool-mode direct
```

The change is saved before confirmation and applies from the next round.
It does not enable additional tools. `/resume` restores the saved mode even
if the new process starts with a different `--tool-mode`. A busy session
rejects the change; retry after all queued rounds finish.

If saving a session or cleaning up a tool fails, the REPL reports that the
session stopped. Queued work does not run. Use `/resume <session_id>` to
open another session, or ask a question to start a new one. Check the file
before retrying an edit whose result could not be saved.

On macOS, run the native process tests from a terminal that can launch
Seatbelt, outside any outer command sandbox:

```sh
cargo test -p core tools::workspace_tests::macos_ -- --ignored
```

With `DEEPSEEK_API_KEY` already set in that terminal, run the paid end-to-end
checks for direct and on-demand mode against synthetic fixtures:

```sh
cargo test -p core live_deepseek_workspace -- --ignored --test-threads=1
```
