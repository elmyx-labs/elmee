# Models and configuration

Provider transports and credential sources are machine-owned in
`~/.elmee/models.json`. Project `.elmee/models.json` files may select a default
and add model IDs/context-window metadata for an already-known provider, but
cannot redirect credentials or declare a new transport.

Three providers are built in: `ollama` and `lmstudio` on their usual local
ports, and `codex` for a ChatGPT subscription (`elmee login`). A built-in is a
set of defaults. An entry with its name in the machine file changes only the
fields it names and keeps the rest, so moving LM Studio to another port is
`{"providers": {"lmstudio": {"baseUrl": "http://127.0.0.1:5678"}}}`, and `null`
removes a built-in: `{"providers": {"ollama": null}}`. A provider elmee does not
know has to give at least `baseUrl` and `api`. A `baseUrl` with no path means
its `/v1`, where OpenAI-compatible servers listen.

Listing models is a decision about which ones you want, so a provider that
lists any offers exactly those. A provider that lists none is asked what it
serves — which is the only way a local runtime whose models change weekly stays
usable, and what would otherwise bury three useful models under a router's
four hundred. `"discover": true` merges an endpoint's own catalogue into a
declared list; `"discover": false` refuses to ask even when nothing is
declared. Declaring a model is also how it gets a `contextWindow`, which is
what turns the compaction threshold from a guess into the model's capacity.

`"discoverOnStart": true` asks a provider's catalogue when elmee starts in a
terminal, and merges it into the declared list as `"discover": true` would;
`lmstudio` does this by default, since what it serves is whatever is loaded in
it today. With no model chosen and something found, elmee opens a picker
before the agent is built. A model given with `-m`, a default or the one
remembered from last time is used at once, and the catalogue arrives in the
background for `/model`. An endpoint that does not answer within three
seconds is skipped.

`discoverPrefixes` keeps discovered IDs that start with one of its
case-sensitive prefixes, and `discoverExclude` hides exact IDs as the endpoint
names them. They apply wherever discovered models are listed — the startup
picker, `/model`, `--list-models` — and never to declared models, since writing
one down is the choice a filter would undo. For example:

```json
{
  "providers": {
    "openrouter": {
      "baseUrl": "https://openrouter.ai/api/v1",
      "api": "openai-completions",
      "apiKeyEnv": "OPENROUTER_API_KEY",
      "discoverPrefixes": ["qwen/", "deepseek/"]
    }
  }
}
```

```json
{
  "defaultModel": "vllm/qwen3-coder-32b",
  "providers": {
    "vllm": {
      "baseUrl": "http://gpu-box:8000/v1",
      "api": "openai-completions",
      "apiKeyEnv": "VLLM_KEY",
      "models": [
        { "id": "qwen3-coder-32b", "contextWindow": 262144 }
      ]
    }
  },
  "fallbacks": [
    "openrouter/anthropic/claude-sonnet-4",
    "ollama/qwen3-coder"
  ],
  "modelAliases": {
    "research": {
      "model": "ollama/qwen3-coder",
      "notes": "fast local reader; cheap for exploration"
    },
    "review": {
      "models": [
        "codex/gpt-5.6-terra",
        "ollama/qwen3-coder"
      ],
      "notes": "cross-model adversarial reviewer"
    }
  }
}
```

Supported provider protocol values are `openai-completions` and
`openai-responses`; Codex uses the Responses adapter with `"subscription": "codex"`
(and optional `"clientVersion"` to override the version sent to the catalogue
endpoint). Built-in `ollama` also honours `ELMEE_BASE_URL` when set, uses
Ollama's native `/api/chat` endpoint with `"truncate": false` (falling back to
`/v1/chat/completions` on 404) so long contexts fail loudly instead of losing
their system prompt silently, and reads the actually loaded `context_length`
from `/api/ps` (or explicit `num_ctx` from `/api/show` parameters). Endpoints
are declared, never guessed by probing.

Top-level `"fallbacks"` in `~/.elmee/models.json` lists backup model specs to
try automatically (with a 120-second cooldown per failing target and reasoning
history sanitized across providers) when the primary endpoint hits quota, rate
limits (429), 5xx errors or transport failures. Each entry in `"modelAliases"`
may be a string, a list of strings, or an object `{ "model" | "models", "notes" }`;
the optional `"notes"` travel with the alias roster shown to `spawn_agent`. If a
`"compact"` alias is declared, automatic compaction summarization routes to it
first and falls back seamlessly to the active model if it fails.

On OpenAI-compatible endpoints, elmee sends `prompt_cache_key` for remote hosts
(and OpenRouter `anthropic/*` ephemeral cache breakpoints), captures and echoes
`reasoning_content` for thinking models, learns endpoint parameter quirks only
after a successful response, warns if a gateway silently substitutes a different
model, and records passive `x-ratelimit-remaining-*` headers when present.

Model resolution order is:

1. `-m` / `--model`;
2. `ELMEE_MODEL`;
3. project then machine `defaultModel`;
4. the model remembered from the previous run;
5. in a terminal, the startup model picker populated by `discoverOnStart` providers (such as LM Studio).

A provider without `apiKey` or `apiKeyEnv` falls back to `ELMEE_API_KEY` (for
`openai-completions`) and `OPENAI_API_KEY` — except that `OPENAI_API_KEY`, a
cloud credential, is never sent to an address on this machine, where whatever
listens on the port would receive it. If `apiKeyEnv` is explicitly named and
unset, elmee does not fall back to another provider's ambient key.
`elmee --list-models` prints resolvable specs: models declared in
`models.json` plus matching models from providers with discovery enabled.
Those endpoints are asked at once and each has three seconds to answer. No model
names are compiled into the binary — a subscription's catalogue is the list,
so a model that appeared this week needs no release here.

The terminal's `/reasoning` choice is remembered per model for this machine in
`~/.elmee/reasoning-efforts.json`. It follows the model when switching models
or starting another project; `auto` leaves that model's own default in force.

Endpoints that state a model's context window are believed, and what they said
is kept in `~/.elmee/model-catalogue.json` so the next start knows it without a
request. That number decides the compaction threshold, so it is taken from
the most authoritative source that has one — `models.json` if this machine
wrote one down, then what the endpoint said during this run, then what it said
last time. When the number changes mid-session, the threshold follows before
the next request, as it does on `/model`.

## Local models

LM Studio needs nothing in `models.json`: start its local server and elmee
finds what is loaded in it. A server on another port or machine is one field,
`baseUrl`; one that requires a token takes `apiKeyEnv`.

Its context window is the one set in LM Studio, not the model's maximum, and
elmee reads it from LM Studio's own listing (`/api/v1/models`) rather than the
OpenAI-compatible one, which does not carry it. That listing is
`"listing": "lmstudio"`, the built-in's default and available to any provider
entry that is an LM Studio server under another name; if `/api/v1/models`
returns 404, elmee falls back to `{baseUrl}/models` so another OpenAI-compatible
server on the same port still works. A model LM Studio has
not loaded yet has no window until a request loads it, so elmee asks at start
and again after every answer: the first answer of a session corrects a guess,
and reloading the model with another context in LM Studio is picked up without
restarting elmee. Embedding models are left out of the list.

Everything a request carries by default is sized to the model's window rather
than fixed: the listing of skills, the most one tool result may add, and when
old output starts being shortened. A window of 8k tokens and one of 200k run
the same agent. Three things make that work without configuration:

- An endpoint that reports its window (`context_window`, `context_length`,
  `max_context_length` or `max_model_len` in `/models`, or the context of a
  loaded model in LM Studio's listing) is believed.
- A local endpoint that reports none is assumed to have 32,000 tokens, and
  says so at start. Declare `contextWindow` to use more — a runtime that
  truncates silently instead of refusing would otherwise cut the system prompt
  off the front.
- A request refused as too large for the context is answered by making room
  and asking again, so a window smaller than assumed corrects itself.

A project narrows what every agent in it starts with by keeping a role called
`default` in `.elmee/roles/default.md`: its `skills:` and `tools:` lists are
what is offered when no `--role` is named, which is how skills installed for
other work stay out of this project's prompt.
