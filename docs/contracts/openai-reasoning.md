# OpenAI-compatible reasoning controls

The gateway accepts explicit reasoning settings on both streaming and
non-streaming requests. Omitting the controls leaves the upstream defaults
in effect. Select the model and provider through the usual configuration.
The gateway never infers reasoning settings from the model name.

| HTTP endpoint | Request field | Example |
| --- | --- | --- |
| `POST /v1/chat/completions` | `reasoning_effort` | `{"reasoning_effort":"low"}` |
| `POST /v1/chat/completions` | `thinking` | `{"thinking":{"type":"disabled"}}` |
| `POST /v1/responses` | `reasoning.effort` | `{"reasoning":{"effort":"high"}}` |

Effort names are nonempty strings without whitespace or control characters.
The resolved OpenAI-compatible Chat adapter sends `reasoning_effort`.
The OpenAI Responses adapter sends `reasoning.effort`. Each preserves the
requested level. Check the upstream's supported values before choosing a
level. Non-OpenAI routes reject these effort controls.

The explicit `thinking` object is available only when both sides use Chat
Completions. It accepts exactly one field, `type`, set to `enabled` or
`disabled`. Omit effort when disabling thinking. Enabling thinking conflicts
with effort `none`. The same validation applies to `provider_metadata.thinking`
on a gRPC Chat request. The gateway rejects malformed controls and invalid
route combinations with HTTP 400 before starting a stream.

## DeepSeek and Ollama

For [Ollama's OpenAI-compatible API](https://docs.ollama.com/api/openai-compatibility),
inspect the selected model with `/api/show` and use a supported effort.
An unsupported level can resolve to the model default. A cloud model served
through a local Ollama endpoint still uses remote inference.

For example, configure the adapter base URL as
`http://127.0.0.1:11434/v1` when Ollama runs on the same host as the
gateway. Send the following body to MemStation with a data-plane API key
and a model tag available on that Ollama instance. The optional provider
prefix selects the Chat adapter. The complete tag after the prefix reaches
Ollama, including any colon in the tag.

```json
{
  "model": "openai_compatible:deepseek-v4.1-flash:1214-cloud",
  "reasoning_effort": "low",
  "messages": [{"role": "user", "content": "When is the next meeting?"}]
}
```

For [DeepSeek Chat](https://api-docs.deepseek.com/guides/thinking_mode/),
use the explicit thinking toggle when the upstream supports it. The
gateway discards `reasoning_content` from assistant history, responses and
stream deltas. It cannot replay private reasoning across tool rounds.
Use `{"thinking":{"type":"disabled"}}` for native DeepSeek Chat workflows
that require tool continuation. The gateway never changes this setting
automatically. Choose an upstream context limit that leaves room for
history, injected memory, tool results and completion tokens.

For a native Chat endpoint, configure its base URL and provider credential
in the upstream settings. For a tool workflow that disables thinking,
send `"thinking": {"type": "disabled"}` and omit `reasoning_effort`.
This setting applies to the entire request, including managed tool rounds.

## Cache accounting

The gateway and evaluation reader use the same Chat usage decoder.
The decoder prefers `usage.prompt_tokens_details.cached_tokens`, including
an explicit zero. When missing, it accepts the
[DeepSeek cache hit count](https://api-docs.deepseek.com/api/create-chat-completion/)
in `usage.prompt_cache_hit_tokens`. Hits are already included in prompt
tokens. Neither hits nor misses increase the total. The gateway reports
positive cache hits in the destination protocol's cache usage field.
Missing usage data produces no measured token count. The evaluation
reader's sampling and effort configuration remains separate from
[internal memory calls](../architecture/llm-memory.md).
