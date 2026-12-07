# mini-harness

## Run with DeepSeek

Set `DEEPSEEK_API_KEY` in your environment, then run:

```sh
cargo run --bin harness
```

The CLI uses `deepseek-flash` through the DeepSeek Chat Completions API.
Each request has a 60-second timeout. Use `/cancel <round_id>` to stop the
local request for an active round.
