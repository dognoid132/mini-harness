# Configuration and sessions

Start `harness` in the directory you want to work on. Run `harness --help`
for startup options. The [quick start](../README.md) lists the commands you
can use once the REPL is running.

## Credentials and local data

| Environment variable | Use |
| --- | --- |
| `DEEPSEEK_API_KEY` | The CLI reads this key when opening a session. The first model request needs a nonempty key. Session settings do not store it. |
| `MINI_HARNESS_SESSION_DIR` | Directory for `sessions.sqlite3` and session locks. Defaults to `.mini-harness/sessions` relative to the launch directory. |

If you use macOS Keychain, substitute the service and account names of your
existing generic password entry. This sets the key for one process.

```sh
key=$(security find-generic-password -s mini-harness-deepseek -a "$USER" -w) &&
  DEEPSEEK_API_KEY="$key" harness
unset key
```

Session history can contain prompts, file contents, command output and diffs.
The model receives the context required for each request, including tool
results. Use a workspace without secrets. To keep history outside the workspace
and find it again from another directory, use a private, absolute path.

```sh
export MINI_HARNESS_SESSION_DIR="$HOME/.local/share/mini-harness/sessions"
```

Choose the directory before starting. Changing it selects a different store
and leaves existing records in place.

## Choose tools for a new session

| Startup options | Effect |
| --- | --- |
| None | Only `echo` is enabled. It returns the supplied text. |
| `--no-tools` | Disable all tools. Conflicts with `--allow-tool`. |
| `--allow-tool NAME` | Specify the entire allowlist. Repeat the flag for each tool, including `echo` if wanted. |
| `--tool-mode direct` | Declare all enabled tools immediately. This is the default. |
| `--tool-mode on-demand` | Declare direct tools immediately. If `apply_patch` is enabled, expose `tool_search` to discover it. |

On macOS, the following command grants read access only.

```sh
harness --allow-tool exec_command
```

In on-demand mode, a discovered tool becomes callable on the next model step.
Calls in the same response as the search cannot use it yet. Each round starts
with no discoveries. Use `/settings tool-mode on-demand` or
`/settings tool-mode direct` on an idle session to save a new mode. The
allowlist stays the same. A model without tool support sees no tools.

### Workspace boundaries

- **`exec_command`** runs one non-interactive zsh command on macOS. It requires
  `/usr/bin/sandbox-exec` and permission to launch Seatbelt. If isolation fails,
  the command fails. The workspace is read-only and network access is denied.
  Use a relative working directory and approved utilities such as `find`,
  `grep` and `cat`. The [profile](../crates/core/src/tools/exec_command.sb)
  lists the executable paths. Commands are limited to 8 KiB. Captured stdout
  and stderr are each limited to 8 KiB.
- **`apply_patch`** on Unix replaces one unique, nonempty text match in an
  existing UTF-8 file. It rejects absolute paths, parent traversal, symlinks,
  multiply linked files and paths through `.git` or `.mini-harness`. The file
  must fit within 128 KiB before and after editing. Each replacement string
  and the unified diff are limited to 16 KiB. The file is replaced atomically.
  **Enabling this tool authorizes edits without a separate confirmation.**
  Review the displayed diff and check the file before retrying a failed edit.

## Work with sessions

- **Start.** Blank lines do nothing. The first question or `/compact` opens a
  session. Save the ID printed after `New session`. Each accepted request has
  its own round ID. Requests run one at a time in submission order.
- **Cancel.** Use `/cancel <round_id>` with the ID from `started`. A queued,
  completed or already finishing round cannot be cancelled this way. The next
  queued round can start once cleanup and the terminal write finish.
- **Exit.** `/quit` and EOF drain accepted work and remaining events. An
  outstanding request can delay exit. Cancel it first if needed.
- **Resume.** Use `/resume <session_id>` for a specific session. Bare
  `/resume` selects the highest saved session UUID (UUIDv7), excluding the
  current session. Wait for the queue to empty before switching. A successful
  resume restores the saved workspace, model, limits and tool policy.
  **Even `--no-tools` only affects new sessions.** A missing workspace, locked
  session, unreadable record or incompatible configuration leaves the original
  session active.
- **Delete.** `/delete <session_id>` removes a saved session and its history.
  Switch away first and close other processes using it. Deletion is permanent
  and leaves workspace edits in place.

The terminal replays all completed question/answer pairs, including those
covered by a summary. The next model request uses the latest summary and
subsequent eligible history. Cancelled and interrupted turns stay out of
terminal replay. The model can see committed context and an interruption
marker. Only paired tool calls and results are included.

If the process exits during an edit, inspect the file before retrying. An
edit may have reached disk even when its result never reached the database.
Restoring a session never reruns pending calls. If storage or tool cleanup
fails, the session stops and queued work will not run. The REPL remains
available for `/resume <session_id>` or a new question.

## Model and execution limits

These are [Core defaults](../crates/core/src/config.rs). The CLI has no model
selector, budget flags or configuration file. The [DeepSeek adapter](../crates/core/src/model/deepseek/config.rs)
recognizes the saved names `deepseek-flash` and `deepseek-v4-pro`.

| Setting | Default |
| --- | ---: |
| Model | `deepseek-flash` |
| Request timeout, including summarization | 60 s per request |
| Model steps per ordinary round | 8 |
| Tool calls per response | 8 |
| Tool execution timeout | 30 s per call |
| Cancellation grace period | 250 ms |
| Cleanup timeout | 5 s |
| Context window | 32,768 tokens |
| Reply reserve | 2,048 tokens |
| Summary reserve | 1,024 tokens |
| Safety margin | 256 tokens |
| Recent completed rounds protected from compaction | 2 |

The smaller of the session and model windows applies. With the defaults, the
estimated input limit is **30,464** for chat and **31,488** for summarization.
These are local estimates. Instructions, summary, history, the current question
and tool declarations all consume space in a chat request.

If a question exceeds the limit before sampling, shorten it and retry. The
rejected input is excluded from future prompts. Use `/compact` to summarize
older dialogue. It preserves the original transcript and may need several
passes. A failed, cancelled or timed-out compaction keeps the previous summary.
If the oldest eligible turn cannot fit or only protected turns remain, start a
new session by exiting and launching `harness` again.

See the [architecture](../ARCHITECTURE.md) for the execution and recovery paths.
