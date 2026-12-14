# mood

Suggests a Slack status from your mood and your past picks, then sets it.

```
mood crevé, journée de réus
mood                      # no mood: guesses from history, day and time
mood --for 2h | --until 19:00 | --never   # default: 24h
```

In the picker: `↑↓`/`1-9` choose, `enter` publish, `e` edit, `r` regenerate, `q` quit.
Quitting records nothing; each publish appends one line to `~/.local/share/mood/history.jsonl`.
The LLM learns from that history: what you picked, how you edited it, and what you passed on.

## Setup

`~/.config/mood/config.toml`:

```toml
base_url = "https://openrouter.ai/api/v1"  # any OpenAI-compatible endpoint
model = "anthropic/claude-haiku-5.5"
# default_expiration = "24h"
# suggestions = 5
# history_selected = 50
# history_unselected = 30

# Optional, merged into the LLM request body:
# [extra_body]
# reasoning = { effort = "low" }   # OpenRouter: ask for reasoning
```

Env (e.g. via fnox):

- `MOOD_LLM_API_KEY`
- `MOOD_SLACK_TOKEN`: a user token (`xoxp-`) with `users.profile:write` and `emoji:read`.

Custom emojis are cached a day in `~/.cache/mood/emojis.json`.

## Logs

- `RUST_LOG` filters stderr, default `mood=warn`. `RUST_LOG=mood=info` shows the steps and LLM latency/tokens, `mood=debug` adds full prompts, raw responses, reasoning (when the provider returns it) and the Slack request.
- OTel traces + logs go over OTLP/HTTP when `OTEL_EXPORTER_OTLP_ENDPOINT` is set (e.g. `http://localhost:5080/api/default` for OpenObserve, with `OTEL_EXPORTER_OTLP_HEADERS="Authorization=Basic <base64(email:password)>"`). `MOOD_OTEL_LOG` filters what's exported, default `mood=info`. Service name: `mood`, or `OTEL_SERVICE_NAME`.
