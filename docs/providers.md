# Providers

## Built-in kinds

A provider's `kind` selects its wire protocol, default base URL and default capabilities:

| Kind | Protocol | Default base URL |
|---|---|---|
| `openai` | OpenAI Chat Completions, and the Responses API where needed | `https://api.openai.com/v1` |
| `anthropic` | Anthropic Messages | `https://api.anthropic.com/v1` |
| `gemini` | Gemini GenerateContent (Google AI Studio, or Vertex AI) | `https://generativelanguage.googleapis.com/v1beta` |
| `amazon-bedrock` | Bedrock ConverseStream | `https://bedrock-runtime.us-east-1.amazonaws.com` |
| `groq` | OpenAI-compatible | `https://api.groq.com/openai/v1` |
| `mistral` | OpenAI-compatible | `https://api.mistral.ai/v1` |
| `xai` | OpenAI-compatible | `https://api.x.ai/v1` |
| `deepseek` | OpenAI-compatible | `https://api.deepseek.com` |
| `together` | OpenAI-compatible | `https://api.together.ai/v1` |
| `fireworks` | OpenAI-compatible | `https://api.fireworks.ai/inference/v1` |
| `zai` | OpenAI-compatible | `https://api.z.ai/api/paas/v4` |
| `openai-compatible` | OpenAI-compatible | none: `base_url` is required |

OpenAI-compatible kinds share one transport and SSE implementation, but each keeps its own capabilities, so
an endpoint's claim of OpenAI compatibility is never read as support for every OpenAI field. Compatible
endpoints receive `Authorization: Bearer <key>` unless `auth_header` names another header (for example
`x-api-key`, sent with the raw key, or with an `auth_scheme` prefix). `X-Upstream-API-Key` is always consumed
by the router and never forwarded under that name.

### xAI

`xai` lists models from xAI's `/language-models`, which names only its chat models and the input each takes;
the image and video generators in `/models` stay out, and so do the multi-agent models, which xAI serves only
on its Responses API. Each listed model says whether it reads images, whether it reasons and at which
`reasoning_effort` levels. A model that reasons at a fixed depth (an id ending in `-reasoning`) lists no levels.

### Mistral

`mistral` lists only the models Mistral marks as chat models; its embedding, OCR, moderation, speech and
transcription models stay out. Each listed model says whether it calls tools, reads images and reasons, and its
context length. Mistral's thinking models answer with typed content (`thinking` and `text` chunks): the thinking
arrives as reasoning and the text as the answer. Mistral refuses reasoning fields on an assistant message, so a
replayed `reasoning`, `reasoning_content` or `reasoning_details` is left out of what it is sent. Large 4 takes
`reasoning_effort` `low`, `medium` and `high`, and Small 4 and Medium take `none` and `high`; another level
moves to the nearest one the model takes, so `none` on Large 4 is sent as `low`.

### Groq

`groq` lists its chat models; the speech (`orpheus`), transcription (`whisper`) and prompt-classifier
(`prompt-guard`) models stay out. Each listed model says whether it calls tools, reads images and reasons. Groq
takes `reasoning` on a replayed assistant message but refuses `reasoning_content` and `reasoning_details`, so
those are sent as `reasoning` or left out. GPT-OSS takes `reasoning_effort` `low`, `medium` and `high` (`none`
is sent as `low`), and Qwen also takes `none`.

### Z.ai

`zai` calls Z.ai's GLM models. Its catalog names models only, so each listed model says what the router knows:
every GLM model calls tools and thinks, and only GLM-5.4 and the Flash models (`glm-5.3-flash`, `glm-5.3-flashx`,
`glm-5.3-flashx-legal`) read images; another model sent an image is refused in plain words. GLM answers with `reasoning_content`, and
continues its thinking across tool calls from the same field, so a replayed `reasoning` is sent as
`reasoning_content`. GLM-5.3 and later (GLM-5.4, the 5.3 Flash models) always think and take `reasoning_effort`
`low`, `high` and `max` (`none` is sent as `low`, `medium` as `high`); GLM-5.2 takes every level. Earlier GLM models ignore
`reasoning_effort` and are switched with `thinking.type`: `none` turns thinking off and any other level on.

### Vertex AI

Use `kind = "gemini"` with a Vertex AI publisher URL. With a Vertex AI API key (`AIza…`, or `AQ.…` for a key
bound to a service account), no project is needed: the key already belongs to one, and the global publisher
endpoint serves it.

```toml
[providers.vertex]
kind = "gemini"
base_url = "https://aiplatform.googleapis.com/v1/publishers/google"
api_key_env = "GOOGLE_VERTEX_API_KEY"
```

The key goes in `x-goog-api-key`. Google does not let an API key read the Model Garden catalog, so discovery
checks a built-in list of current Gemini models with Vertex's free `countTokens` call and lists the ones the
key's project can use. Any other model can still be requested by its ID.

Google serves a key at this endpoint from one of its project's regional locations, and the newest Gemini models
may exist only in the project's global location (on 2026-11-19 Gemini 4 Neon, Hydrogen and Carbon were missing
from `asia-southeast1`). When Vertex answers 404 naming the project and a regional location, the request is
sent once more to `…/v1/projects/<project>/locations/global/publishers/google`; when that answers, later
requests for that model with that key go there directly. The `countTokens` check in discovery does the same.
Models the endpoint already serves stay where they are.

With an OAuth access token instead, name the project and location and set `auth_header = "authorization"`,
which sends the token as a Bearer token:

```toml
[providers.vertex]
kind = "gemini"
base_url = "https://aiplatform.googleapis.com/v1/projects/<project>/locations/<location>/publishers/google"
auth_header = "authorization"
api_key_env = "VERTEX_ACCESS_TOKEN"
```

Model discovery then lists Google's Model Garden chat models. The router reads the token once at startup,
so a short-lived access token needs a restart before it expires; an API key does not expire. A Google API
key is always sent in `x-goog-api-key`, even under `auth_header = "authorization"`, because Google refuses
one as a Bearer token.

### Amazon Bedrock

`amazon-bedrock` calls ConverseStream with a Bedrock API key sent as a Bearer token. It never reads the
process's AWS credentials or signs requests with SigV4. Set `base_url` for a region other than `us-east-1`:

```toml
[providers.bedrock]
kind = "amazon-bedrock"
base_url = "https://bedrock-runtime.us-west-2.amazonaws.com"
api_key_env = "AWS_BEARER_TOKEN_BEDROCK"
```

Models are addressed by their Bedrock model or inference-profile ID, for example
`bedrock/<model-id>`. Discovery reads the region's text foundation models and inference profiles from the
Bedrock control plane with the same key. Bedrock starts with the conservative capability set below;
declare richer capabilities per model when you know them.

## Models and capabilities

A model ID splits at the first `/`: the provider name is the prefix and the rest is the opaque upstream ID.
`together/meta-llama/Llama-3` sends `meta-llama/Llama-3` upstream.

The router derives what each request needs and never sends it to a target that cannot preserve it.
Capability fields are:

`text`, `streaming`, `images`, `input_audio`, `pdf`, `pdf_text_extraction`, `video`, `function_tools`,
`custom_tools`, `parallel_tools`, `structured_outputs`, `reasoning`, `opaque_reasoning`, `logprobs`,
`seed`, `multiple_choices` and `audio_output`.

| Default set | Kinds | Capabilities |
| --- | --- | --- |
| OpenAI | `openai` | text, streaming, images, input audio, PDF text extraction, function, custom and parallel tools, structured outputs, reasoning, opaque reasoning, logprobs, seed, multiple choices, audio output |
| Anthropic | `anthropic` | text, streaming, images, PDF, PDF text extraction, function and parallel tools, structured outputs, reasoning, opaque reasoning |
| Gemini | `gemini` | text, streaming, images, input audio, PDF, PDF text extraction, video, function and parallel tools, structured outputs, reasoning, opaque reasoning, seed |
| Mistral | `mistral` | text, streaming, images, PDF text extraction, function and parallel tools, structured outputs, reasoning |
| Groq, Z.ai | `groq`, `zai` | text, streaming, images, PDF text extraction, function and parallel tools, reasoning |
| Conservative | every other kind | text, streaming, function tools, PDF text extraction |

A `capabilities` object on a provider or a model **replaces** the defaults rather than adding to them, so
list every capability the target supports:

```toml
[models."groq/llama-3.3-70b-versatile"]
capabilities = { text = true, streaming = true, function_tools = true, parallel_tools = true, structured_outputs = true }
```

Discovered models carry provider metadata — `supports_reasoning`, `reasoning_efforts`, tool and image
support and token limits — and explicit live metadata wins over family defaults. Anthropic's per-level
capability flags decide its effort choices. OpenAI's catalog has no effort metadata, so documented
model-family defaults live in `crates/router-providers/src/models.rs`; a newer GPT or `o` generation than
the table names gets the newest family's levels, images and tools. A provider that publishes its own effort
list needs no client changes.

## Reasoning

### OpenAI

For native OpenAI, GPT-6, GPT-5.6 and later numbered families, Codex and Pro models are called through the
Responses API, as are GPT-5 requests that combine tools with a reasoning effort other than `none` (Chat
Completions refuses that pair). The public API stays Chat Completions: text, images, function and custom
tools, structured output, usage, reasoning summaries and encrypted reasoning continuation are translated.
Requests use `store: false`, and continuation state travels in opaque `reasoning_details` that clients must
send back. A Chat-only field the Responses API cannot take returns a named 400; Responses-only features such
as hosted tools are not exposed. System and developer messages stay in `input` where the client put them, never
in top-level `instructions`, which GPT-6.2 reads after `input` and does not cache. GPT-6 and later take
`temperature` and `top_p` only with reasoning off (`none`), so otherwise they are left out for them.

### Anthropic

The adapter distinguishes manual extended-thinking models from adaptive ones. Claude Haiku and Sonnet 4.5
and earlier use `thinking.type = "enabled"` with a token budget; Claude 4.6 and later default to adaptive
thinking with native effort; Claude Opus 4.5 keeps manual thinking and can also carry native effort. Unknown
future Claude models default to adaptive. Fable, and Opus and Sonnet from 5.5, cannot turn thinking off:
`none` (or `reasoning.enabled` false) sends them the lowest effort, `low`; the others get `thinking.type`
`disabled`.

For manual models, an effort maps to a budget: `minimal` and `low` 1,024, `medium` 4,096, `high` 8,192,
`xhigh` 16,384 and `max` 32,768 tokens. An explicit `reasoning.max_tokens` wins. A budget below Anthropic's
1,024-token minimum, or one that leaves no room under the request's output limit, is refused locally with a
named 400. This follows Anthropic's
[extended-thinking documentation](https://platform.claude.com/docs/en/build-with-claude/extended-thinking).

Claude Fable and Mythos from 5.1, and Opus and Sonnet from 5.5, accept only `auto` and `none` tool choice;
a forced tool choice returns a named 400 because those models do not support it. Haiku accepts it. These
rules follow the family and version in the id, so a newer Claude takes the rules of the newest generation.
When another model still answers 400 to a forced choice (as Claude does when thinking is on), the request
is sent once more with `auto`.

Claude Fable and Mythos from 5.1, and every Claude from 5.5, bind each thinking block to everything before it:
a block replayed after an earlier message, tool result, system prompt or tool list changed is refused. These
models think even when a request asks for no reasoning, so the adapter asks for summarized adaptive thinking and
`thinking.block_binding.prefix_mismatch_behavior = "drop_block"` (with the `thinking-binding-controls-2026-08-01`
beta) whether or not reasoning was requested: Anthropic then leaves a stale block out instead of refusing the
conversation. Claude's thinking travels in `reasoning_details`, each with the `index` of its block in Claude's
response. Consecutive assistant messages are sent as the one turn Anthropic makes of them, with each thinking
block at its index, so a client that keeps the words before a call as their own message, ahead of the call that
carries the thinking, gets the turn back in the order Claude wrote it; without usable indexes the thinking leads
the turn. When Anthropic still refuses a block as bound to a different conversation (thinking turned off, where
the binding cannot be sent), the request is sent once more without any thinking blocks; each turn's words and
tool calls stay.

Claude refuses a text block that is empty or only whitespace, so blank text parts are left out: a photo sent
with an empty text part beside it reaches Claude as the photo alone. A data URL may carry parameters before
`;base64` (`data:image/jpeg;name=photo.jpg;base64,…`); the media type is what comes before the first one.

### Gemini

Gemini 3 and later use `thinkingLevel`, with the levels each model accepts: Gemini 4 Neon and Hydrogen offer
`low`, `medium`, `high` and `xhigh`; Gemini 4 Argon and Carbon, 3.8 and 3.7 Flash and 3.1 Pro offer `low`,
`medium` and `high`; Gemini 3 Pro `low` and `high`; other Gemini 3 models also `minimal`. Gemini 2.5 uses
`thinkingBudget` (`low` 2,048, `medium` 8,192, `high` 24,576; `none` maps to zero only where thinking can be
turned off). Thinking counts against the output limit, so with `max_tokens` or
`max_completion_tokens` set an effort's budget is at most half of it and a short answer keeps room; it stays on
unless half the limit is less than the model thinks at all, when 2.5 Pro thinks its minimum of 128 tokens and
Flash and Flash-Lite (512 at least) stop thinking. A `reasoning.max_tokens` budget is sent as given. A
level the model does not offer becomes its nearest offered level (the stronger of two equally near), so `max`
goes to Neon as `xhigh` and to Argon as `high`, and `none` to any Gemini 4 model as `low`; the
levels come from the catalog when it was read, else from the table above, and a thinking model of a newer
generation gets the newest levels. A model neither knows gets the level as asked. See
Google's [thinking guide](https://ai.google.dev/gemini-api/docs/generate-content/thinking).

Gemini 3 and later refuse a tool call replayed without the thought signature it came with. A call from another
model, or from a client that dropped the signature, is sent with Google's own stand-in for one, so a conversation
can move to Gemini. `seed` is sent as the 32-bit integer Gemini takes: a larger one keeps its lowest 32 bits.

Gemini usage counts candidate and thought tokens as completion tokens, with reasoning as a subset and cached
input kept separately. Tool schemas are sent as `parametersJsonSchema`, so nullable fields and constraints
survive, and streamed calls keep distinct IDs, ordered arguments and thought signatures across chunks and
tool-result continuations.

## Adding a provider

First decide whether it is a new **profile** or a new **protocol**. Inside `router-core`, a provider kind
(OpenAI, Groq, Anthropic, …) is separate from its wire protocol; there are four protocols today: OpenAI Chat
Completions, Anthropic Messages, Gemini GenerateContent and Bedrock Converse. Each kind's descriptor in
`crates/router-core/src/config.rs` is the single source of its protocol, default URL and default
capabilities, and the adapter factory in `crates/router-providers/src/lib.rs` matches protocols exhaustively,
with no wildcard that could send a new native provider through the OpenAI adapter.

- An OpenAI-compatible provider needs no adapter: add its kind and descriptor (or use
  `kind = "openai-compatible"` with a `base_url`), then declare conservative capabilities.
- A genuinely new wire contract gets a new `ProviderProtocol` variant and adapter module. The exhaustive
  match fails to compile until that protocol has a constructor.

Native adapters use the shared per-provider transport in `transport.rs`: one pooled HTTP client per
configured provider, with connection timeouts, bounded upstream error inspection and the SSE idle policy in
one place. The routing layer bounds response headers and the first stream event with one deadline and
handles cancellation in both phases without retrying an ambiguous generation. Reuse `sse.rs` for bounded
framing and `attachment.rs` for attachment fetching and the PDF fallback. Request and stream-event
conversion stay inside the adapter module; they must not leak into `router-server` or the fallback loop.

Implement `ProviderAdapter` and emit only canonical `ProviderEvent` values:

1. Check the HTTP status before exposing a stream, and mark only explicit 408/429/5xx or safe connection
   failures retryable.
2. Parse arbitrarily fragmented SSE with the shared bounded parser.
3. Preserve choice indexes, incremental tool arguments, finish reasons, usage and opaque reasoning
   signatures. When a provider reports the prompt before the final usage (Anthropic `message_start`), emit
   `ProviderEvent::PromptUsage` so a cut stream can still be billed from the provider's own counts; clients
   only ever see the final `Usage`.
4. Refuse every accepted public field that cannot be represented upstream. Never ignore one.
5. Keep provider response bodies, prompts, tool arguments and credentials out of errors and traces.
6. Add request-conversion, stream-fixture, continuation-signature, malformed-input and black-box tests.

The dependency direction:

| Crate | Depends on |
| --- | --- |
| `router-core` | `router-protocol` |
| `router-providers` | `router-core`, `router-protocol` |
| `router-server` | `router-core`, `router-protocol` (`router-providers` only in its tests) |
| `haarness-router` | all four |

`router-core` owns routing policy and the adapter interface but never imports a concrete provider.
`router-providers` owns upstream wire knowledge but never authenticates the incoming request, orders
fallback, keeps circuit state or assembles public HTTP responses. Keeping those boundaries means a new
provider cannot change unrelated routing or server behaviour.
