# Try a single-file edit

Use macOS with Seatbelt, the [installed CLI](../README.md) and
`DEEPSEEK_API_KEY` set in the current shell. This walkthrough makes paid
DeepSeek requests. Only the two sample files need to be in the workspace.

## Make a disposable copy

From the repository root, run the following in a terminal. Keep this shell
open so the paths stay available after the REPL exits.

```sh
sample="$PWD/examples/workspace"
demo=$(mktemp -d) &&
  cp -R "$sample" "$demo/workspace" &&
  cd "$demo/workspace" &&
  MINI_HARNESS_SESSION_DIR="$demo/sessions" harness --tool-mode on-demand \
    --allow-tool exec_command --allow-tool apply_patch
```

## Ask three questions

Enter each line in the REPL separately. Wait for the reply before continuing.
Save the session ID printed after the first question.

```text
Use exec_command to locate and read REPORT_TIMEOUT_SECS. Report its original value and file path. Do not edit anything yet.
Use tool_search to find the file editing tool. Once available, change only REPORT_TIMEOUT_SECS to 23. Read the file back with exec_command and report the value.
Use exec_command to read both source files. Which constant changed and which stayed the same?
/compact
/quit
```

Look for a search result before the patch, a diff changing one line, and a
read-back showing `23`. Wait for the compaction reply. If there was no usable
summary, the original history is still available.

Back in the shell, compare the whole directory against the original sample:

```sh
diff -ru "$sample" "$demo/workspace"
```

The only change should be `REPORT_TIMEOUT_SECS` in `src/report.rs`, from
`17` to `23`. The unrelated constant should still be `17`. A diff exit code
of 1 indicates a difference.

## Reopen the session

Start with tools disabled for new sessions in the same shell.

```sh
MINI_HARNESS_SESSION_DIR="$demo/sessions" harness --no-tools
```

In the REPL, use the saved session ID in place of the placeholder. With just
one saved session, bare `/resume` works too.

```text
/resume <session_id>
From our first exchange, what was the original report timeout? Use exec_command to check its value now.
/quit
```

All three completed exchanges should be visible. The saved session still has
its original tool permissions. Compare the recalled value with the original
file and check that the new read returns `23`.

To try direct mode, return to the repository root and make a fresh disposable
copy. Replace `on-demand` with `direct` and begin the second question with
“Use apply_patch” instead of asking for discovery. The edit tool is available
immediately. Each run keeps its database beside the copy in the temporary
directory printed by `echo "$demo"`.
