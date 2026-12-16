# Amazon Bedrock as a provider

Surveyed 2026-09-22 and revised 2026-09-25 against AWS, Anthropic and OpenAI
documentation, then run live on 2026-09-25; the AWS CLI version the
credential export needs was checked 2026-09-28, and the default endpoints and
region were revised on 2026-10-10 to match Claude Code and Codex
([below](#regions-and-model-access)). Facts are labelled: **documented**
cites a page, **source** cites this repository, **observed** comes from the
[live run](#the-live-run), **unverified** is a hypothesis still open.

Bedrock needs no new wire family: it serves the Anthropic Messages API and the
OpenAI Responses API over ordinary SSE, so a Bedrock binding is a base URL and
a way to authenticate. The work is authentication, and carrying over the
features that depend on the first-party APIs.

## What the vendors recommend now

- **Endpoint.** Anthropic documents Claude Opus 4.7 and later on Bedrock at
  `bedrock-mantle.{region}.api.aws/anthropic/v1/messages`, with its
  `AnthropicBedrockMantle` client. OpenAI documents Mantle,
  `bedrock-mantle.{region}.api.aws/openai/v1`, as the endpoint for new
  deployments. AWS serves both families on `bedrock-runtime` too, through
  geographic (`us.`, `eu.`, `au.`) or global (`global.`) inference profiles.
- **Authentication.** All three name SigV4 through the standard AWS credential
  chain as the production path. Bedrock API keys, sent as a bearer token or
  `x-api-key`, are for exploration; short-term ones last at most twelve hours.
- **Quotas.** **Documented**: Mantle has separate input and output
  tokens-per-minute quotas per model and region, and no requests-per-minute
  quota. A call's admission checks its input plus its `max_tokens` against
  the input quota, the model's own maximum when the call names none, and the
  unused part comes back once the response completes. Runtime counts input
  plus output against one tokens-per-minute quota, deducts
  `input + max_tokens` when a call starts, and burns output down at 10x
  for current Claude and GPT-5.6 models (15x for Claude 4.8). The two
  endpoints' quotas are independent even for the same model.
- **Price.** **Documented** by Anthropic: regional endpoints carry a 10%
  premium over global routing. Mantle serves Claude in-region, so the
  premium is inferred to apply there; runtime's `global.` profiles avoid it.

## What was chosen

`--provider bedrock` binds Claude on runtime and `--provider bedrock-openai`
binds OpenAI and other models on Mantle, in the region the AWS tools would
use, else us-east-1 for SigV4 ([regions and model access](#regions-and-model-access)).
Claude was first bound on Mantle too, because both model vendors document it
and because its quota shape suits a fleet: separate input and output
allowances with no output burndown and no request cap, and a body taken
unsigned, so a call reads its history once. But Mantle serves only the Claude
models hosted in its own region, so which models a binding reached depended
on the region. Claude on Mantle is one explicit URL away; see
[providers and models](RUST_PROTOTYPE.md#providers-and-models).

`--provider bedrock-openai-runtime` (added 2026-11-07) binds runtime's
OpenAI-compatible route, `bedrock-runtime.{region}.amazonaws.com/openai/v1`,
with Responses, as Codex's opt-in `amazon-bedrock-runtime` does, for models
served only there, by `us.` and `global.` inference profiles, which neither
other binding reaches (**unverified** in this repository's live runs).
**Documented** (AWS Chat Completions guide, read
2026-11-07): runtime does not implement the OpenAI-compatible `GET /models`,
so discovery lists the control plane's inference profiles, as for `bedrock`,
offering every one that is not Anthropic's; which vendors' models the
Responses route serves is left to the model cards, not guessed from ids.

Each binding can name several AWS accounts, one profile each
(`--provider bedrock@team-a --provider bedrock@team-b`, added 2026-12-09):
a fleet past one account's per-minute token quota gets a second bucket,
and each bot stays on one account so its prompt cache stays warm, moving
to the next only while its own is refused. A profile signs with its own
keys alone, never `AWS_*` keys or a Bedrock API key in the environment.
See [several accounts per provider](RUST_PROTOTYPE.md#several-accounts-per-provider).

## Regions and model access

**Observed** 2026-09-28 on the owner's account: Mantle in us-west-2 listed one
Claude model (Haiku 4.5), and Mantle in us-east-1 listed seven (Opus 5.5,
Fable 5, Sonnet 5 and older). The owner's AWS profile is in us-west-2, so
`bedrock` there reached Haiku alone, while Claude Code and Codex on the same
account reached every model without a region being picked.

**Source and documented**, read 2026-10-10:

- Claude Code calls runtime's Invoke API by default, with cross-region
  inference profile ids (`us.`, `eu.`, `apac.`, `global.`) that route to any
  region holding the model; it finds them with `ListInferenceProfiles`, which
  names only the profiles callable from the region asked (each profile lists
  its source regions in AWS's support matrix). It
  takes the region from `AWS_REGION`, `AWS_DEFAULT_REGION`, the active
  profile's `region` in the shared credentials file and then the config file,
  else us-east-1. Mantle is opt-in (`CLAUDE_CODE_USE_MANTLE`), and with both
  on, Mantle-format ids go to Mantle and the rest to runtime
  ([Claude Code on Amazon Bedrock](https://code.claude.com/docs/en/amazon-bedrock)).
- Codex (openai/codex at 322bbf4) serves OpenAI models on Mantle by default
  (`amazon-bedrock`), in the region its AWS profile or `AWS_REGION` names,
  refusing regions without Mantle; `amazon-bedrock-runtime` is the opt-in
  runtime binding, with `global.` and `us.` GPT ids. OpenAI's models are on
  Mantle in every region it serves, which is why Codex never asks for one.

So `bedrock` now defaults to runtime with cross-region profile ids, and
`bedrock-openai` stays on Mantle; both resolve the region in Claude Code's
order and use `AWS_BEARER_TOKEN_BEDROCK` when it is set, as both tools do.
A key gets no us-east-1 fallback: AWS documents that a short-term key works
only in the region that made it, and Codex refuses a key with no region.
Discovery lists runtime's models as the active system-defined inference
profiles of the control plane (`bedrock.{region}.amazonaws.com`, which signs
under runtime's name, `bedrock`), so the list shows `global.` and the
region's geography ids. What the move costs, against Claude on Mantle:

- Each call reads its history from the store twice, to digest the body
  for the signature and again to send it, plus a SHA-256 pass; no more
  memory, and under the same admission bound.
- Runtime's quota deducts `input + max_tokens` at the start of a call and
  burns output down at 10x, so every Bedrock call sends at most 32,000 as
  its bound when the bot sets none, and a fleet with a tight quota sets
  `--max-output-tokens` nearer real output.
- In exchange, `global.` routing carries no regional premium.

Mantle holds a call's `max_tokens` against its input quota until the
response completes, too, and holds the model's full maximum for a call that
names none. AWS asks for a bound no higher than the application needs: one
far above real output throttles while measured use still looks low
(Bedrock user guide, "Scaling throughput", read 2026-12-16). So a Bedrock
call on either API, Messages or Responses, sends 32,000 (Claude Code's
default) when the bot sets no `--max-output-tokens`, or the model's own
limit when that is lower.

In a lab restart of 150 bots with 42.2M tokens of cold context over two
accounts of 10M tokens a minute each, with Runtime's rule (input plus
`max_tokens` held from the start, the unused part refunded at the end),
128,000 held 3.1M of the 20M on average (39% of one account at its peak),
while a warm call used 3.7k of the 128.6k it held. Cold writes finished in
164 seconds at 128,000, 130 at 32,000 and 117 at 8,000, against about 92
for the quota alone. 32,000 still cuts off a reply that runs longer, as a
32,768 cap once cut off a Sonnet 5 benchmark task mid-answer; a bot that
writes that much in one call sets a higher bound.

**Unverified**: a Bedrock API key reaches runtime's Anthropic route as a
bearer token, as AWS documents for runtime calls, and Mantle's as
`x-api-key`; neither keyed route has been run live.

Any Bedrock URL without a key field signs with SigV4 (**source**:
`client/src/aws.rs`, shared with Sonny's MCP servers behind AWS IAM, and
`src/provider/aws.rs` for Bedrock's hosts). The signer is in-tree on
`aws-lc-rs`, which rustls already builds, so Bedrock adds no crate to the
lock file. It matches the AWS
SigV4 test suite's published signatures and botocore 1.43's output for the
same requests. The AWS SDK's signer and credential chain (`aws-sigv4`,
`aws-config`) measured 39 more crates, before the HTTP client its SSO and
instance-role providers need; instead,
credentials resolve in the chain's own order: static environment keys first,
then the AWS CLI's `configure export-credentials` (**documented**: added in
AWS CLI 2.9.0 and absent from version 1's changelog; an older CLI answers
with its usage text, so the reason names its version and what to install
instead), which is the chain itself
(profiles, SSO, assumed roles, container and instance roles) in the standard
`credential_process` format. Temporary keys are re-resolved five minutes before
expiry by one background run while they keep signing, so no call waits on the
CLI until the keys have actually expired; a 401 or 403 re-resolves once and
retries the call. Keys the CLI cannot resolve at startup leave that binding
waiting for a login rather than stopping the daemon; its next call resolves
again. The CLI runs at most every ten seconds, so neither a CLI
outage nor a refused fleet spawns it per request. Any of the three
`AWS_*` key variables the daemon inherited is kept out of shells and tool
output, even an incomplete set that leaves the CLI to sign. Bedrock endpoints must be
https: a Bedrock provider given an `http://` URL, signed or keyed, is refused
when it is configured.

Request bodies stream from the store and are never held. **Observed**: Mantle
accepts the payload signed as `UNSIGNED-PAYLOAD` over TLS, so a Mantle call
reads its history once. Runtime does not: it puts the SHA-256 of the body it
received into the canonical request whatever `x-amz-content-sha256` says, and
answers 401 "The request signature we calculated does not match". A runtime
call therefore reads its history from the store twice, once to digest it and
once as it streams (**source**: `Items`, `aws::payload`). That costs a second
store read and a SHA-256 pass per call, and no memory: the body is still never
assembled. Buffering the body instead would read once but hold every in-flight
request whole, up to the context window per call, which is the wrong trade
for many active bots. The digest runs under admission, which already covers
sending the body, so `--max-connecting` bounds the extra reads and hashing as
it bounds the sends, and a fleet cannot start every pre-read at once.

## GPT-6.3 Astra

[AWS announced availability on 2026-12-11](https://aws.amazon.com/about-aws/whats-new/2026/12/openai-gpt-6-3-astra-on-amazon-bedrock/).
As checked 2026-12-12, the linked [AWS model cards](https://docs.aws.amazon.com/bedrock/latest/userguide/model-cards-openai.html)
had no 6.3 entry. The following are **client route examples**, not live
observations or a region matrix. They follow OpenAI's Codex
[model id](https://github.com/openai/codex/blob/90404dfbbcb0f7e4f277a34cf47c63aa71b6f60b/codex-rs/model-provider-info/src/lib.rs#L102)
and [Bedrock catalogs](https://github.com/openai/codex/tree/90404dfbbcb0f7e4f277a34cf47c63aa71b6f60b/codex-rs/model-provider/src/amazon_bedrock).
Use the **exact** id listed for the binding, account and source region:

- Mantle: `bedrock-openai/openai.gpt-6.3-astra` from its model listing.
- Runtime: `bedrock-openai-runtime/us.openai.gpt-6.3-astra` or
  `bedrock-openai-runtime/global.openai.gpt-6.3-astra` from its active
  system-defined inference profiles. The AWS credential profile in
  `bedrock-openai-runtime@NAME` identifies an account, not a destination.
  Agent does not switch a US profile to global or change regions on error.

These take the existing Responses SSE path, not the Claude `bedrock`
binding. Both routes forward `max` as `reasoning.effort` when requested; a
choice in the picker is not an AWS guarantee. No built-in Fast or
Ultrafast, configuration updates, native audio or video. The `persistent`
effort is refused on both routes with `invalid_effort` until AWS lists it,
as Codex removes it on Bedrock.
Do not infer those from a model's availability or from [persisted reasoning](https://developers.openai.com/api/docs/guides/amazon-bedrock).
A provider can still refuse a model, an effort or a tool it does not serve.

## Features, carried over or not

| Feature | First-party | Bedrock | Status |
| --- | --- | --- | --- |
| Messages and Responses over SSE | yes | **observed** on both endpoints, Claude and GPT-5.6 | carried |
| Prompt caching, explicit and automatic | yes | **documented** explicit and implicit on both; **observed** on both, top-level `cache_control` included | carried |
| Responses `prompt_cache_key` | yes | **documented** supported; **observed** cached input on both | carried |
| Responses `store: false` with `reasoning.encrypted_content` | yes | **observed** on both: returned and accepted on replay | carried |
| Responses reasoning summaries (`summary: "auto"`) | yes | **observed** empty on both for GPT-5.6 Luna at high | requested; none arrived to stream |
| Adaptive thinking with `output_config.effort` | yes | **observed** on both | carried |
| Legacy thinking budget (Haiku 4.5) | yes | **observed** on Mantle | carried |
| Thinking-binding check (`anthropic-beta: thinking-binding-controls-2026-08-01`, `block_binding`) | yes (PR #12) | **observed** on both: signed blocks replayed with no drops; on Mantle `block_binding` without the beta is a 400 | carried |
| Server-side fallbacks (`fallbacks`, PR #13) | yes | **documented** unsupported; **observed** on Mantle: the field and the beta are each a 400 | not carried: Bedrock requests send neither |
| Fallback credit (`fallback_credit_token`, `fallback-credit-2026-07-01`) | yes | **documented** supported; not tried on Bedrock | not carried: a refused request's retry on the bot's `--fallback` sends no credit, since an unknown beta is a 400 on Mantle |
| Per-message effort (`mid-conversation-output-config-2026-07-01`, a `system` message with `output_config.effort`) | yes | **documented** supported on Fable 5.2 and 5.1, Mythos 5.2 and Opus 5.5; not tried on Bedrock | not carried: a turn at another effort sets it on the request, since an unknown beta is a 400 on Mantle |
| Responses over WebSocket | yes | **documented** unsupported on either endpoint | refused for Bedrock URLs |
| Rate-limit headers for pacing | yes | **documented** absent | escalating refusal backoff instead |
| Legacy thinking budgets by model name | yes | ids are vendor- and profile-prefixed | carried: `us.anthropic.claude-haiku-4-5…` reads as `claude-haiku-4-5` |
| Output cap | the model's full limit for Anthropic | quota deducted up front on both endpoints | 32,000, or the model's limit read inside Bedrock ids when lower, on both APIs; a bot's `max_output_tokens` (`--max-output-tokens`) overrides it |

## The gaps from the first survey, on current main

1. **The pacer learned nothing without headers.** A 429 naming no delay used
   to close the pool for a flat second, forever. It now closes it for a
   second, doubling to 32 each time the pool reopens only to be refused, and
   resets when a call's stream completes; a 200 whose stream ends in a rate
   limit is still a refusal (**source**: `Pace::limited`). Refusals of
   calls already in flight during a block are one overload, not several. The
   turn's own jittered backoff still spreads retries. Proactive pacing would
   need the account's quota numbers, which Bedrock does not return per call.
2. **Model ids broke the name rules.** `legacy_thinking` now reads the Claude
   model inside a Bedrock id, so a Haiku 4.5 id on Bedrock gets a budget and
   current models get adaptive thinking. Pool keys are left as given: geo and
   global profiles are separate quotas.
3. **The fixed 32k `max_tokens`.** Main now asks for each model's full output
   limit (PR #15), read inside Bedrock ids, so Haiku 4.5 on Bedrock gets 64,000
   rather than the 128,000 default. A bot's `--max-output-tokens` overrides it, with a
   legacy thinking budget clamped to leave 1,024 tokens for the answer. On
   Bedrock runtime `input + max_tokens` is deducted from quota when a call
   starts (**documented**), so the full limit reserved up to 128,000 tokens
   per call until usage settled. Bedrock calls now send 32,000 at most (see
   above). Anthropic's own API counts only generated tokens.
4. **Twelve-hour tokens read once.** SigV4 through the chain replaces them:
   keys refresh themselves. A Bedrock API key in a key field still works and
   is still read once.

## The live run

Observed 2026-09-25 in us-east-1, with an SSO profile resolved through the
AWS CLI, on release builds with an isolated store, in two runs: about twenty
calls on 84e10c6, then eighteen on 4cef67a after the fixes below and the rebase
onto server-side fallbacks. Prompts were synthetic (list three files and count
them, check a number for primality). Token counts are per call.

**Two transport faults**, both now pinned by tests:

- At 84e10c6 every daemon call to Mantle failed as `provider_connection_failed`
  ("stream closed because of a broken pipe"). An HTTP/2 trace showed Mantle
  answering with GOAWAY `FRAME_SIZE_ERROR` right after the request's DATA
  frames, and a standalone reqwest probe reproduced it with a single empty
  chunk in a streamed body: Mantle refuses a zero-length DATA frame that does
  not end the stream. The daemon sent one whenever a request's context prefix
  was empty. Bodies now drop empty chunks (**source**: `framed`).
- The same probe showed that an explicit `host` header on HTTP/2 breaks the
  signature (401), since the client sends `:authority` as well. The signer
  already signs `host` without sending it; a test keeps it that way.

**Mantle, Claude**, with the empty-chunk fix:

| Model, effort | Turns | Result |
| --- | --- | --- |
| `anthropic.claude-sonnet-5`, low | shell tool turn, then a turn without tools | accepted; second call of the first turn read 2,346 cached tokens; no thinking blocks at low |
| `anthropic.claude-sonnet-5`, high | tool turn, then without tools | two signed thinking blocks stored and replayed, accepted with no binding drops; cache reads 2,362 and 2,503 |
| `anthropic.claude-haiku-4-5`, low | one turn | budget form accepted, thinking streamed; no cache read, as the prompt is under Haiku's cache minimum |
| `global.anthropic.claude-sonnet-5` | one call | 404 "does not exist": Mantle takes bare in-region ids only |

The daemon's full captured body replayed with curl gave 200 with the beta
header and 400 `thinking.adaptive.block_binding: Extra inputs are not
permitted` without it, so Mantle validates fields strictly and honors the
beta. Curl also showed Mantle accepting both a hashed and an unsigned payload,
and a body streamed without a length over HTTP/2 and HTTP/1.1 chunked.

**Mantle, OpenAI**: `openai.gpt-5.6-luna` at low ran a tool turn and a turn
without tools (second turn read 1,040 cached tokens). At high it returned three
reasoning items with `encrypted_content`, and replaying them was accepted
(1,067 cached). `openai.gpt-oss-20b` is refused on this route: "does not
support the '/openai/v1/responses' API". The model list is `GET /v1/models` on
the Mantle host, not `/openai/v1/models` (404); it named the GPT-5.4 to
GPT-6 and gpt-oss families and Claude Haiku 4.5 to Opus 5.5.

**Runtime** on 84e10c6: `global.anthropic.claude-sonnet-5` through the daemon
was refused with a signature mismatch, and curl showed why: runtime signs the
real body digest. With the payload hashed it answered 200.

**Second run, on 4cef67a**, every turn at high effort, a tool turn and then a
turn without tools on one bot:

| Endpoint, model | Result |
| --- | --- |
| Mantle, `anthropic.claude-sonnet-5` | accepted; three signed thinking blocks stored in turn 1 and replayed in turn 2 with none dropped; cache reads from the second call on (3,170 of 3,588 in turn 2) |
| Mantle, `openai.gpt-5.6-luna` | accepted; two encrypted reasoning items replayed; turn 2 read 1,360 of 1,647 cached; the first prompt (1,001 tokens) is under the 1,024-token cache minimum |
| Runtime, `global.anthropic.claude-sonnet-5` | accepted on every call with the hashed payload, no signature mismatch or credential refresh; two thinking blocks replayed with none dropped; turn 2 read 2,963 of 3,336 cached |
| Runtime, `global.openai.gpt-5.6-luna` | accepted; runtime serves it on `/openai/v1/responses`, as `global.` and `us.` inference profiles; three encrypted reasoning items replayed; turn 2 read 1,472 of 1,727 cached |

A trivial prompt at high effort produced no thinking at all: adaptive thinking
skipped it. Both GPT-5.6 Luna bindings returned reasoning items whose summary
was empty, so no reasoning text streamed. Curl to Mantle with `"fallbacks":
"default"` gave 400 `fallbacks: Extra inputs are not permitted`, with or
without the `server-side-fallback-2026-07-01` beta, and the beta alone gave
400 for an unexpected `anthropic-beta` value, so both stay out of Bedrock
requests.

## Sources

Observed 2026-09-22 to 2026-09-25.

- [Endpoints supported by Amazon Bedrock](https://docs.aws.amazon.com/bedrock/latest/userguide/endpoints.html)
- [Inference using Anthropic Messages API](https://docs.aws.amazon.com/bedrock/latest/userguide/inference-messages-api.html)
- [Quotas for the bedrock-mantle endpoint](https://docs.aws.amazon.com/bedrock/latest/userguide/quotas-mantle.html)
- [Quotas for the bedrock-runtime endpoint](https://docs.aws.amazon.com/bedrock/latest/userguide/quotas-runtime.html)
- [How tokens are counted in Amazon Bedrock](https://docs.aws.amazon.com/bedrock/latest/userguide/quotas-token-burndown.html)
- [Claude Opus 5 model card](https://docs.aws.amazon.com/bedrock/latest/userguide/model-card-anthropic-claude-opus-5.html)
- [Claude Sonnet 5 model card](https://docs.aws.amazon.com/bedrock/latest/userguide/model-card-anthropic-claude-sonnet-5.html)
- [Claude in Amazon Bedrock](https://platform.claude.com/docs/en/build-with-claude/claude-in-amazon-bedrock)
- [OpenAI models in Amazon Bedrock](https://developers.openai.com/api/docs/guides/amazon-bedrock)
- botocore 1.43.102 `auth.py` and the bedrock-runtime service model, read for
  how it signs payloads.
- AWS CLI changelogs, read 2026-09-28: [version 2 at 488c6ee](https://github.com/aws/aws-cli/blob/488c6eeeb0e307bf3ec52c68f28ecc34b97b7cfa/CHANGELOG.rst)
  lists "Add `aws configure export-credentials` command" under 2.9.0;
  [version 1 at 4a54791](https://github.com/aws/aws-cli/blob/4a54791df2da35778bca1325f71b1cb0b4ba770a/CHANGELOG.rst)
  never mentions it.
