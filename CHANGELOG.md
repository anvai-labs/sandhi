# Changelog

All notable changes to **Sandhi** are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
The project normally follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html);
any owner-approved compatibility exception is called out in its release entry.

Sandhi is an **AI usage gateway** that emits neutral **units** (tokens, the
prompt-cache split, GPU-seconds) and never dollars. See
[ADR-0001](docs/adr/0001-sandhi-architecture-and-wire-contract.md) for the
architecture and the measure-vs-price boundary this changelog respects.

One tag `vX.Y.Z` drives the required binary, PyPI, Rust crate and three-package npm release.
Versions are committed and reviewed together before tagging; release tags must match
the source version. See
[RELEASING.md](RELEASING.md). PyPI/npm use trusted publishing; crates reuse the existing token.
A partly published release remains incomplete even when some artifacts are available.

## [0.28.3] — Source candidate, 2026-12-25

### Added

- `SANDHI_ACCOUNTING_WAIT_MS` sets how long the standalone server waits for each
  durable accounting step of a request: reserve, authorize or settle. The default
  stays 2000 ms and the range is 1 to 30,000; any other value refuses startup.
  On storage where one commit takes about a second, the server answered 502 after
  the model had already replied, with the budget still charged. The failure rule
  is unchanged: a wait that still expires returns the same 502.

### Fixed

- A Python process that used `sandhi_gateway` could print the right result and then exit with
  SIGSEGV: a call's completion could still be running on a Rust thread while the interpreter
  shut down. The module now drops its pending calls and waits for its completions at exit, for
  up to two seconds. A call made after that point, for example from an `atexit` handler
  registered before the import, raises `RuntimeError`; closing a stream still works. The
  protection covers the main interpreter, and needs the import to happen before the exit begins.
- Proxy test gateways keep the server's accounting diagnostics. The SDK
  conformance gateway for inline images installed no log subscriber, so a wait
  timeout in public CI on 2026-12-23 left only the client's 502. It, five other tracked
  gateways and the shared file-backed test fixture, and so every gateway built on it,
  now print the timed-out transition and ledger stage.

## [0.28.2] — Source candidate, 2026-12-23

### Added

- Catalog descriptors for Z.AI `glm-5.3-flash` and `glm-5.4`: a 1M context window
  with a 128K output limit, multimodal input and `reasoning_effort`
  `low`/`high`/`max` (default `max`), per the vendor's model pages. Both are
  reasoning-only — Z.AI documents `thinking.type` as supporting only `enabled` — so
  `can_disable` stays false and a requested disable is refused instead of being
  silently ignored upstream. Consumers can now admit an explicit `low` effort for
  these models instead of running every turn at the default `max`.

## [0.28.1] — Source candidate, 2026-12-23

### Fixed

- Replies and streams from llama.cpp work on the typed path. Its server adds a `timings`
  object to every Chat reply and to the last chunk of every stream, and the portable
  projection refused both because it did not know the field. `timings` is now accepted
  when it holds only numbers; any other shape, and every other unknown field, is still
  refused.
- The release verifier gives npm time to finish processing, and downloads each tarball.
  For v0.28.0 every publisher job succeeded and the verifier's first attempt still
  reported a platform package missing: it gave up after about 100 seconds, and the
  registry served that package's version record within a minute. The default
  budget is now ten minutes (30 attempts 20 seconds apart under a shared 600-second
  deadline), and npm is verified last so that a package which never appears cannot
  use up the deadline before the other targets are diagnosed. The npm check also
  downloads the main package's tarball and each expected platform package's and
  checks it against the digest the registry advertises, where it used to read only
  the version records: for minutes during v0.28.0's release the registry served the
  main package's record while its tarball still answered 404.

## [0.28.0] — Source candidate, 2026-12-20

### Security

- TLS offers a hybrid post-quantum key exchange. Sandhi's rustls crypto provider moves from
  `ring` to `aws-lc-rs`, together with rustls 0.23.46 → 0.23.49 (0.23.47 fixes a further case
  of GHSA-2mjx-qc3c-rqvc; the proxy never enables early data). The provider's first
  key-exchange group is `X25519MLKEM768`, X25519 combined with ML-KEM:
  - Outbound connections offer it first. A peer without it picks one of the classical
    groups offered after it (P-384, X25519 or P-256). All eight provider endpoints measured
    on 2026-12-20 negotiated the hybrid group.
  - The opt-in TLS listener negotiates it when the client offers it, and otherwise the best
    classical group the client lists (P-384 before X25519 or P-256), whichever key share the
    client sent. A client that sends only an X25519 key share but lists P-384 gets one
    HelloRetryRequest per new connection (one extra round trip).
  - Certificate and token signatures are unchanged. See
    [ADR-0051](docs/adr/0051-hybrid-post-quantum-key-exchange-through-one-tls-provider.md).
  - Building from source now needs a C compiler.
  - Rust callers of `sandhi-providers`: `reqwest::Client::new()` and a bare `Client::builder()`
    no longer work in the same dependency graph. Use `sandhi_providers::tls::platform_client()`,
    and pass trust anchors and client certificates through `sandhi_providers::tls` instead of
    reqwest's builder options.
  - Sandhi's clients advertise HTTP/1.1 only, as Sandhi's own builds did. A downstream
    binary that enables reqwest's `http2` feature no longer has them offer `h2`.
  - The certificate verifier accepts a superset of what `ring` accepted: everything that
    verified before still verifies, and a peer chain may now also be signed with ECDSA
    P-256 or P-384 over SHA-512, with P-521 or with ML-DSA.

## [0.27.2] — Source candidate, 2026-12-19

### Fixed

- `/readyz` reports the last COMPLETED recovery pass instead of demanding that no pass be in
  flight: with a multi-thousand-intent inventory the 1 s tick walks passes back-to-back and
  the old gate read 503 essentially always. A tick deferred by the 60 s sweep's ledger hold
  is no longer treated as a failed pass, and the verdict expires if no pass completes for
  three sweep periods, so a stuck ledger still reads 503. In-flight intents and retained
  owners keep holding readiness at 503 by design (ADR-0048), so a live-serving edge still
  flaps under traffic. This was filed under 0.27.1 after that tag was cut and ships here
  for the first time (#548, #550).
- Anthropic Messages `tool_use` blocks carrying the default `caller: {"type":"direct"}`
  (now sent by api.anthropic.com on every tool call) project to portable output on both the
  buffered and streaming typed paths instead of failing with `output_projection_error`.
  Any other caller (for example `code_execution`) still requires native delivery (#555).
- Guardrail evaluation of Anthropic Messages requests accepts (and sweeps) `caller` on
  assistant-history `tool_use` blocks, so clients replaying upstream output verbatim no longer
  fail closed. Translated Messages ingress now flags a non-direct tool caller as provider-bound
  opaque state instead of silently dropping it (so such histories need native delivery or an
  established affinity-pinned logical route), and flags unknown `tool_use` members as
  unsupported content (#558).

### Security

- Update `serde_json` to 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659) and
  move off the yanked `serde`, `serde_core` and `serde_derive` 1.0.229 releases in the
  workspace and binding lockfiles, and the yanked `ecdsa` 0.17.0 release in the workspace
  lockfile. Move off the yanked `pin-project-lite` 0.2.17 release in all three Cargo
  lockfiles. The scoped RSA and `crypto-bigint` advisory assessments are re-dated with
  unchanged status and adapter fingerprints (#548, #556).

## [0.27.1] — Source candidate, 2026-12-01

### Fixed

- Omit unset tool `strict`/`description` instead of serializing JSON nulls on all five typed
  wires (openai-chat-completions, openai-responses, cohere, anthropic, ollama): the `json!`
  macro bypassed `ToolDefinitionV1`'s own `skip_serializing_if`, and strict OpenAI-compatible
  servers (lmstudio) rejected the null `strict` with a 400 schema error (#536).
- Owner stream timeouts are framed safely; blocking operator-store calls run off the async
  workers (#537, #545).
- Aged-liability sweep and recovery converge around poisoned settled rows; settled rows are
  classified terminal before the dispatch machinery so receipts survive stale settlement
  state (#540, #544).

### Changed

- One `pub(crate) insert_optional` helper replaces five per-wire copies (pure refactor,
  behavior pinned by the #536 wire tests) (#538).

## [0.27.0] — Source candidate, 2026-11-26

- **Whole-store Postgres backend (ADR-0049)**: `SANDHI_STORE_DSN` selects ONE PostgreSQL
  database for every durable surface — the enforcement ledger + evidence subsystem (Phase 3
  PR-A/B), the 8 operator stores (vault metadata, virtual keys, backends, profiles, alerts,
  routes, native references, policy receipts — PR-C), the usage store (#518), and the
  native-reference registry. Pure replace, single writer, no downgrade; SQLite remains the
  untouched default when the variable is unset. `SANDHI_STORE_DSN` supersedes the legacy
  usage-only `SANDHI_USAGE_DSN` (still honored). All Postgres stores are behind the
  non-default `postgres` cargo feature, which release binaries now carry.
- Migration discipline: `scripts/migrate_sqlite_to_postgres.py` (run with writers quiesced;
  ids preserved verbatim; sequences reset; validated against a live PostgreSQL 18 instance on the co-design
  edge — CI's gated suites run postgres:16-alpine).
- Container-enforcement smoke: the OOM probe now accepts both enforcement mechanisms
  (kernel OOM-kill or allocator refusal — hosted-runner kernels differ), recording which
  fired; only a clean exit fails the smoke.
- Rust API: `UsageStore` / `DurableExecutionLedger` / object-safe `Dyn*` operator-store seams;
  `PostgresLedger` / `PostgresStore` / `Postgres*Store`; `ProxyState` operator fields are now
  object-safe seams (breaking for direct constructors — the 0.4.0 MINOR precedent applies).

## [0.26.1] — Source candidate, 2026-11-25

- Fix the ADR-0048 aged-liability release to close the paired back leg with the same zero-charge
  policy release inside the same transaction. Previously a released execution left its
  upstream-scope reservation unsettled forever: reclaim explicitly exempts back-leg reservations
  and the reserved-capacity view ignores expiry, so each released incident permanently withheld
  its upstream ceiling (observed live as four holds retaining ~155,969 tokens). A convergence
  pass in the maintenance sweep also closes back legs stranded by releases that shipped before
  this fix, stamped with the intent's own release stamp so the paired state mirrors stay exactly
  equal for `paired::read`. Released pairs are readable again through
  `execution_back_leg_durable`.
- Distinguish recovery ledger-busy contention from unresolved accounting: the 1 s recovery tick
  colliding with the 60 s maintenance sweep's ledger hold now logs at debug as
  `ledger_busy_contention` instead of warning `durable_accounting_recovery_unresolved` roughly
  once per minute on a quiet edge. Real recovery failures remain warn-level and the `/readyz`
  contract is unchanged.
- Docs: remove a dead relative link in `docs/operator/postgres-usage-store.md` that failed the
  strict documentation build on every pull request.

## [0.26.0] — Source candidate, 2026-11-24

- Bound every dashboard and admin usage query to a date window: `/dashboard/api/usage` and
  `/admin/usage` accept `from`/`to` (RFC-3339 or `YYYY-MM-DD` datebox inputs), default to the
  last 30 days, group charge windows by calendar month or day, and hard-cap ranges at one year —
  wider requests clamp with an advisory to use direct database queries. The dashboard gains a
  From/To datebox, a monthly charge-windows table and the advisory banner. The legacy `?since=`
  parameter keeps its exact lower-bound-only contract.
- Add an optional PostgreSQL usage store: `SANDHI_USAGE_DSN` selects a `PostgresStore` (sqlx
  runtime API, `postgres` cargo feature, off by default) for usage reads and the usage sink
  while the durable enforcement ledger/evidence stays on the SQLite file. A `UsageStore` trait
  seam keeps both backends drop-in; connect failure or feature-off-with-DSN refuses startup.
  The `usage_events` table is INSERT-only and lakehouse-managed-table ready; schema auto-init
  includes the diagnostics ordering key and the legacy completeness/basis/attempts columns.
  See `docs/operator/postgres-usage-store.md`.
- Release-smoke readiness retry: a non-200 readiness blip during startup is retried until the
  deadline instead of failing the release smoke; the CI rust job compiles the optional Postgres
  usage store so the backend cannot bit-rot unseen.
- Rust API: new `UsageStore` trait and `StreamEstimate`-parameterized streaming deadlines from
  0.25.0 remain additive; `ProxyState` gains `usage_store` (readers) beside `store`.

## [0.25.0] — Source candidate, 2026-11-24

- Raise the streaming body deadline for long completions (ADR-0047). A token-scaled estimate
  raises the *global-default* body limit to `max(resolved, min(max_output_tokens ×
  ms_per_output_token × headroom_factor, max_body_ms))` — defaults 20 ms/token, headroom 2.0,
  cap `ceiling_ms − setup_ms` (810 s under the default ceiling) — so a 32K-token completion no
  longer dies at a fixed cap with zero usage. Explicit endpoint/exact-model overrides stay
  authoritative; a `max_body_ms` at or below the default disables scaling. The base default
  body rises 420 s → 540 s; estimate parameters live in the `streaming_deadlines` config
  section.
- Activate `streaming_deadlines` live: `POST /admin/config/apply` validates endpoint references
  against the registry as of that apply and swaps the policy without a restart (refusal
  accumulates a failure without rollback; buffered deadlines and listener TLS remain
  startup-only). Preview reports `applies on apply` with an accurate active/desired diff.
- Clamp the admitted reservation TTL to the documented 900 s window, restoring the ceiling
  invariant for max-ceiling streams. Startup and config-apply share one registered-transport
  endpoint gate.
- Rust API: `ProxyState.streaming_deadlines` is now `RwLock<Option<Arc<StreamingDeadlines>>>`
  with `streaming_policy()`/`set_streaming_deadlines()` accessors; new public
  `StreamEstimate` and `StreamingDeadlines::resolve_for_request`.

## [0.24.1] — Source candidate, 2026-11-23

- Accept an OpenAI-compatible `reasoning_effort` alone as thinking provenance for ZAI OpenAI-compatible
  backends and route `low`, `high`, and `max` per request over the same logical route, virtual key,
  profile, model, backend, and ledger.
- Force typed translation whenever a semantic thinking control is present. This prevents same-family
  transparent forwarding from bypassing vendor-specific thinking encoding; native Gemini HTTP and
  typed FFI both emit canonical REST `thinkingLevel` after admission.
- Remediate the `url` security advisory consistently in the root, Python-binding, and Node-binding
  lockfiles (`url` 2.5.9 with `form_urlencoded` 1.2.3).

## [0.24.0] — Source candidate, 2026-11-21

- Add exact thinking and capability profiles for Qwen3.7 Plus and GLM-5.3. Qwen exposes bounded
  token budgets with an explicit disable operation and multimodal/structured capabilities, while
  GLM exposes `low`, `high`, and `max` efforts with a `max` default; both report cache-accounting
  usage. Admission and transport encoding use those exact facts.
- Add provider-scoped private CA trust for embedded provider FFI. The optional Python `ca_file`
  loads one validated, bounded certificate snapshot, applies replacement-only roots, preserves
  hostname/certificate verification and the TLS 1.2 minimum, and never mutates process-global
  environment trust.

## [0.23.0] — Published 2026-11-21

- Add SDK-shaped buffered and streaming calls to Python provider handles. HTTP and Python share
  the OpenAI Chat, OpenAI Responses, Anthropic Messages, and Gemini GenerateContent codecs.
- Accept OpenAI's native `none` reasoning effort as an explicit disable request and apply exact
  model admission. Keep the neutral chat contract at v1.
- Qualify adaptive thinking for Claude Sonnet 4.6 and thinking levels for
  Gemini 3 Flash Preview. HTTP and Python apply the same model-scoped admission.
- Preserve portable consumer behavior with neutral OpenAI o-series sampling and
  output limits, exact Ollama thinking toggles, and an optional tool-cache prefix
  hint for direct Anthropic calls. These additions retain chat schema v1.

## [0.22.1] — Source candidate, 2026-11-20

- Correct the release wheel metadata guard so composite manylinux filenames expand to their full internal `cp311-abi3-*` tag set. The previous guard expected one internal tag and incorrectly rejected valid manylinux2014/manylinux_2_17 wheels.
- Retain the unpublished immutable `v0.22.0` tag and recover with a reviewed `v0.22.1` source version. The failed `v0.22.0` release skipped all registry and GitHub publishers.

## [0.22.0] — Source candidate, 2026-11-19

- Add one semantic chat thinking control with exact model-scoped capability facts. Admitted
  effort values and token-budget ranges are model-specific, capability encoding is closed to
  qualified transports, aliases and `effort: "none"` are rejected, and absent capabilities fail
  closed rather than falling back to provider-name or model-prefix inference.
- Keep all four public SDK ingress dialects stable. Each dialect still accepts its native
  thinking spelling and Sandhi restores the exact qualified source spelling on egress. Removed
  neutral pre-GA controls such as top-level `reasoning_effort` now fail loudly instead of being
  ignored; chat contract version remains `1` for the clean pre-GA/GA baseline.
- Expose sanitized thinking facts with model discovery while continuing to omit backend names,
  URLs, credential references and secrets. Registered backends are exact model authority and no
  longer synthesize undeclared discovery entries.
- Freeze effective setup/idle/body transport policy in execution context, record upstream host,
  response-header and first-stream progress, TTFT when observed, exact timeout phase and safe
  error classification, including the effective buffered duration. Advertised model limits now
  match the limits enforced on transparent and raw provider transports, including the absolute
  stream body budget.
- Retain zero-usage provider failures as explicit unresolved tombstones with stable
  `transport_evidence_incomplete` or `provider_usage_unavailable` reasons. Reservations remain
  held, no automatic replay or provider substitution is authorized, and `/readyz` reports
  `durable_accounting_recovery_unresolved` until durable recovery completes.
- Add an offline pre-GA ledger rebuild helper. It leaves the source database untouched, creates
  a consistent SQLite copy, transforms old context/attempt evidence into the clean version-1
  shape, records unknown historical streaming limits as unavailable, and writes a SHA-256
  manifest for the rebuilt copy. Deployment is an all-writers-stopped atomic swap.

## [0.21.0] — Source candidate, 2026-11-17

- Add native SentinelPass SP-1 exact-entry credential retrieval. Vault metadata stores only
  the exact entry ID and service-token environment-variable name; the token stays in the
  process environment and never enters SQLite, requests, logs, or backend JSON.
- Keep unbound SentinelPass references on the deprecated domain lookup, count successful legacy
  use once per reference, and map the strict-profile refusal to `409 vault_legacy_denied`.
- Report the active vault backend and exact reference plan through admin, CLI, and dashboard
  inventory. Partial exact bindings, backend changes, and missing named tokens fail closed.
- Project the non-secret SentinelPass grant class — executable pin, key enrollment and expiry —
  from the operator's grant report into inventory; SentinelPass remains the enforcing authority.
- Make direct secret writes clear an obsolete exact-entry binding on the next metadata
  generation so a label cannot silently change which SentinelPass entry authorizes it.
- Change the public Rust `VaultEntry` shape and `VaultStore::register_metadata` arity, and change
  the internal dashboard keys response from a vault array to a `{ backend, keys }` object. These
  deliberate compatibility breaks are the reason the release is planned as Sandhi 0.21.0.
- Allow startup streaming-deadline overrides to name registered explicit backend
  references, so an exact logical-route model can receive a longer body limit without
  widening the whole route.
- Raise the built-in streaming body default from 180 seconds to 420 seconds and the global
  idle default from 90 seconds to 180 seconds, and raise the global ceiling from 240 seconds
  to 840 seconds. Deployments can still configure the previous conservative values explicitly.
- Expose sanitized per-model streaming limits through authenticated OpenAI model
  discovery and reject an explicit caller stream-body budget above the effective policy
  before source egress.
- Add an exact-model acceptance fixture that passes the prior 180-second body default,
  times out only at its override, retains partial delivery, reports unavailable usage,
  creates no settlement, and does not replay inference during recovery.
- Define the shared model-routing vocabulary, typed TOML source-manifest design, and
  canonical JSON target in ADR-0045; add the TD-0035 delivery plan and example manifest.
  Runtime TOML parsing and Sandhi/Victor compilers remain future work.

## [0.20.0] — Published 2026-11-16

- Add hierarchical `hourly`, `daily`, `weekly`, `monthly` and `total` neutral-token
  budgets. Each window has its own cap and `warn` or `block` policy, so a short
  window can warn while a longer window blocks.
- Replace calendar resets with fixed trailing intervals. Settled consumption leaves
  `(now - window, now]` continuously as its immutable settlement time ages out.
- Check every configured hard window in the existing atomic reservation transaction.
  Shared in-flight ceilings and unresolved paired liability remain counted.
- Migrate durable budgets from one row per scope to a composite `(scope, window)`
  primary key while preserving rows and reservation history.
- Make direct operator/CLI updates replace the complete hierarchy, make
  `set_limit(scope, None)` clear every window, and keep declarative apply additive.
- Expose grouped `windows` metadata through admin list/usage responses and dashboard
  controls.
- Remove the singular `limit_tokens` plus `window` request and global policy. A
  one-bucket budget is one canonical `limits` entry. This intentional breaking
  operator/config/CLI change is the reason for the minor version. See the
  [0.20 guide](docs/releases/v0.20.0.md).

## [0.19.0] — Published 2026-11-15

- Add explicit `model_budget_scope` templates for OIDC inference grants. One verified
  subject can expose multiple logical models while Sandhi derives a separate front
  budget from the selected logical model. Direct OIDC calls and delegated keys share
  the configured model budget.
- Keep fixed `budget_scope` semantics unchanged. A literal `{model}` in an ordinary
  scope remains fixed; only the explicit model template expands. Startup validates
  every materialized scope and rejects the reserved `upstream:` namespace.
- Canonicalize logical-model accounting to configured grant spelling. Authorization
  remains case-insensitive where model IDs are case-insensitive, but delegation mint,
  durable replay, logical routes and budget settlement cannot create a separate
  unbudgeted scope by changing ASCII case.
- Persist delegated-key model templates in an additive SQLite column and preserve
  them across restart. Existing databases migrate on reopen; ordinary grants and keys
  retain their previous budget behavior.
- Keep model selection deliberate. `warn` records the threshold and continues; `block`
  refuses only the selected model. Other exposed models remain available and Sandhi
  never substitutes or falls back automatically.
- Add a public optional `VirtualKey.model_budget_scope` field. Rust callers that
  exhaustively construct this public struct must add the field; this is the reason for
  the minor version. See the [0.19 guide](docs/releases/v0.19.0.md).

## [0.18.0] — Published 2026-11-14

- Default the standalone gateway to a credential-free loopback starter with one
  server-owned identity and shared budget. Durable paired accounting, source
  validation and cache ownership remain enforced. Tokens and OIDC are optional;
  invalid configured authentication never selects starter access. An existing
  OIDC configuration without a mode continues to select OIDC.
- Separate starter inference access from optional operator-token protection.
  The dashboard identifies shared starter access and presents navigation and
  management controls according to the selected server profile.
- Require TLS for standalone token/OIDC listeners and credential-bearing starter
  configurations. Deliberate same-host testing or TLS termination requires
  `SANDHI_ALLOW_LOOPBACK_HTTP=1` and literal loopback sockets; LAN and wildcard
  plaintext listeners are refused.
- Align dashboard virtual-key mint controls with the selected inference profile.
  OIDC mode continues to reject ordinary keys retained from token mode; delegated
  keys require explicit policy and remain disabled by default.
- Add an explicit OIDC access-token resource audience, independent of Sandhi's
  browser/client identity. Qualify Anvai Identity, Sandhi and Victor together;
  local acceptance and public development deployment are separate gates.
- Add typed `output.reasoning` with chat contract minor 14, retaining source
  evidence and explicit translation refusal. Rust output struct literals must
  supply the new optional field. Wire schema v1 remains unchanged.
- Make compatible vendor endpoint profiles explicit, retain catalog aliases as
  discovery metadata, and pin the optional ONNX runtime to `2.0.0-rc.15`.
  Cache-read reporting remains neutral evidence, not a savings claim.
- Require public Linux and macOS release-feature binary builds and actual binary
  smoke checks in CI before tagging. See the [0.18 upgrade guide](docs/releases/v0.18.0.md).

## [0.17.1] — Published 2026-11-13

- Correct the isolated binary smoke to supply a private ordinary-file durable
  ledger and an empty credential store. CI runs the actual built binaries through
  the same smoke before long tests, preserving auth, identity and shutdown checks.
- Reject meaningful Chat stream data after final source totals while retaining the
  original partial observation; harmless identical total repetitions remain
  idempotent. No inference retry, replay or fabricated counts are introduced.
- Preserve the immutable, unpublished `v0.17.0` tag. Its missing-store smoke fixture
  prevented all registry writes; the corrected version requires a new reviewed
  promotion, green exact-main CI and all-target artifact verification.
- Coordinate Victor's exact dependency with `sandhi-gateway==0.17.1` and verify the
  published binding before consumer adoption. All four distribution targets were
  independently verified; the npm verification retry did not republish packages.

## [0.17.0] — Unpublished source tag, 2026-11-13

### Upgrade and compatibility

- **HTTP generation now requires durable accounting.** Set `SANDHI_STORE` to the
  **same existing ordinary file** and leave `SANDHI_LEDGER_SHARDS` unset or set
  exactly `1`. In-memory/URI stores and unsupported shard counts refuse startup
  before stores open. Remove `SANDHI_BUFFERED_ACCOUNTING` entirely: every supplied
  value, including `tracked` or `off`, is rejected. There is no permissive HTTP
  execution branch. Quiesce old writers and back up the complete store before
  upgrading; multi-shard installations require an explicit offline migration.
- Preserve existing caps, windows, Block/Warn policies, settled spend, live holds,
  deduplication history and compatible route pins on that original ledger. New
  paired evidence does not backfill old rows or rename upstream scopes. Unknown
  tracked usage remains held through expiry/restart; historical unpaired expiry
  retains its previous semantics. Do not downgrade an old writer onto new tracked
  evidence. See the [upgrade checklist](docs/releases/v0.17.0.md).
- Upgrade the sole coordinated consumer to Victor **0.29.0**, with the exact
  `sandhi-gateway==0.17.0` dependency. Ordinary typed buffered and streaming calls
  now use the same strict source validation and native/portable fidelity rules as
  accounted calls. Physical handles are retry-free; unrepresentable state and
  invalid terminal usage refuse instead of silently completing or replaying.
  Package version **0.17.0** communicates this semantic migration. Usage/chat wire
  schema **v1** remains unchanged; additive chat contract minor **13**, count
  convention versions and persisted evidence versions are separate contracts.
- Chat requests without an output limit receive an operator-owned default of
  **4,096**, configurable by `SANDHI_DEFAULT_MAX_OUTPUT_TOKENS`; a declared model
  ceiling can narrow the default. Explicit caller limits remain explicit. Streams
  default to **30 s setup / 90 s idle / 180 s body**, under a **240 s ceiling**;
  configured route policies can override them. These are estimated admission and
  lifetime controls, not universal physical token guarantees; constrained Codex
  retains its codec's omitted wire maximum. Native Text
  Completions retains its explicit `max_tokens=16` default; Embeddings is input-only.
- Public Rust `serve*` entry points initialize/validate the same owner and supervise
  recovery, active responses and bounded shutdown. Native-reference proof storage
  initializes privately on the original ledger before serving; no second ledger
  or registry setup is required. Operator-only app construction remains read-only,
  unready and unable to generate. Provider FFI remains ledger-free.
- Native-reference lookup/issuance jobs remain lifecycle-owned through actual
  completion after caller cancellation. Transient SQLite contention uses one
  original request budget, shortened by shutdown; frames cannot restart it.
  Proof commits before native bytes are exposed, without replaying inference.
  See the [correction evidence](docs/reviews/native-proof-work-2026-11-13.md).

### Added

- **Protocol-neutral routing and explicit gateway peers:** Chat Completions,
  Messages, Responses and Gemini clients select their wire dialect independently
  of the authorized backend protocol/profile. Explicit `openai_terminal_chunk_usage`
  and `anthropic_implicit_cache` profiles retain their declared conventions;
  standard qualification stays strict. One response-boundary decision interprets
  actual emitted counts. Caller headers cannot
  grant Codex, credential, account or budget authority. Victor forwards cache intent
  for one server compilation and omits obsolete gateway idempotency headers.
- **One durable execution path:** new admissions freeze the selected backend,
  model, cache plan, policy and paired scopes; one physical source attempt joins
  qualified usage before one atomic paired receipt. Missing/invalid usage retains
  both liabilities. Delivery or accounting failure never authorizes model replay.
  Warn stays a soft-cap policy, with the same durable/storage requirements as Block.
- **Immutable upstream budget authority:** backend records retain their stored
  `upstream_budget_scope` independently of configured provider labels. Migration,
  updates and restart preserve existing scope authority, caps, spend, holds and
  compatible v1 binding/route/cache digests. Attempt evidence v2 adds bounded
  diagnostic labels; those labels do not select charges or authorization.
- **Same-owner native continuation proof:** source-issued supported IDs and opaque
  state are recorded as bounded digests on the original ledger before delivery.
  Matching owner/binding proof survives restart; foreign, expired, changed-binding
  or unknown state refuses before inference. Resource IDs remain exclusive;
  independently reissued self-contained opaque values need each owner's own
  source issuance. Externally created resources have no implicit adoption path.
- Qualified buffered and bounded streaming sources for Chat, Messages, standard
  Responses, Gemini, constrained Codex, Cohere v2 and Ollama. Cohere uses actual
  token counts separately from billed units; Ollama cached input is a reported
  subset of its prompt total. Native OpenAI-compatible Text Completions and
  Embeddings retain their endpoints under the same paired owner.
- Explicit cache-intent and backend/model capability compilation: native marker
  precedence, suppression, scoped OpenAI keys and credential-generation fencing.
  Chat contract minors 11–13 add ordered native input, opt-in native SSE attachments
  and portable cache intent without changing wire schema v1. Compatible native
  state is preserved; unsupported translation refuses rather than dropping it.
- Backend registry/config/admin/CLI lifecycle, fixed `backend/<id>` routes,
  logical model aliases, priority/rendezvous selection and durable compatible
  session affinity. Credential, account, revision and model fences prevent silent
  rerouting or incompatible state reuse.
- Navigable operator-console workspaces with execution-contract/readiness facts,
  immutable budget scopes, bounded evidence lookup and disjoint token visuals.
  The console and prominent MkDocs routing/cache guide explain the same mechanism
  alongside local ONNX egress control. Observed units, source receipts and client
  delivery remain distinct. Cache-read share is not a USD saving or billing claim.
- Nonpublishing native-artifact CI on public GitHub-hosted runners, including
  macOS ARM64 and Windows x86_64 Python 3.11–3.13 wheels and macOS ARM64 Node.
  Exact host/tag/installed-extension checks and aggregate gating complement
  existing Linux tests. Private and overflow runner routing is removed.

### Fixed

- Strict source EOF/terminal/count validation now applies to ordinary buffered
  and streaming typed delivery as well as HTTP accounting. Missing, malformed,
  contradictory or unavailable usage cannot become measured final zero.
- Qualified source usage survives output-projection refusal. Compatible native
  signatures, encrypted reasoning, ordered output and complete SSE frames are
  preserved; portable output refuses meaningful unrepresented state. Known terminal
  refusals remain nonretryable through explicit peers and Victor recovery paths.
- Messages terminal usage can replace initial zero placeholders field by field.
  Chat/Responses cache writes remain separate and are subtracted from inclusive
  input once. Translated terminal usage preserves disjoint categories and reported
  zero/absence; reasoning follows its recorded inclusion convention.
- Gemini tool arguments reject malformed/duplicate-key/non-object values rather
  than inventing objects; mixed tool-result/media turns retain their content.
  Inline-image MIME aliases and standard/URL-safe base64 normalize consistently,
  while native-compatible input keeps its original form.
- Responses role-bearing input items, tool outputs and generation outcomes retain
  their native meaning. Constrained Codex aggregation carries terminal-only content
  and outcomes without replacing earlier portable content with sparse output.
- All ingress protocols reject duplicate JSON keys before reservation/forwarding.
  Credential/profile construction rejects unimplemented generic OAuth; use explicit
  API-key or externally managed Bearer API transport. Gemini Bearer uses Bearer auth.

### Verification and scope

- The [integrated qualification record](docs/reviews/cohesive-router-qualification-2026-11-12.md)
  retains exact binary/wheel hashes and failures followed by corrections: 1,289
  workspace tests, 341 Python tests, 88 Node tests, 1,991 Victor consumer tests and
  eight real framework/tool-loop cases. The earlier full SDK run's four obsolete
  browser assertions are retained alongside the corrected five-journey pass;
  they are not relabeled as a single all-green run.
- Recorded live GLM qualification covers four client dialects × three advertised
  endpoints × buffered/streaming, with repeated cache probes. Successful portable
  Messages cells explicitly disable thinking; default-output refusals remain
  negative fidelity evidence with source receipts. This is API-key Coding Plan
  evidence, not live first-party Anthropic OAuth or Codex subscription acceptance.
- Current Linux shutdown/TLS/public-serving/watchdog probes pass within unchanged
  deadlines. Historical native Python TLS exits, shutdown timing and accounting
  waits remain retained; passing follow-ups do not diagnose their causes, establish
  a failure-rate bound or prove those occurrences fixed.
- Release publication remains governed by the exact reviewed commit, successful
  applicable public CI and [release safeguards](RELEASING.md). Local results or this
  dated changelog do not establish a merged promotion, published artifact or
  deployed upgrade. External cache/file/retrieval adoption, arbitrary provider
  extensions and first-party Claude Pro/Max OAuth relay are outside this release.

## [0.16.2] — 2026-11-09

### Fixed

- **Budgets (ADR-0015)**: tracked/buffered accounting settled the `upstream:`
  back-leg lease with a blocking ledger write before handing off the primary
  settlement, stalling the receipt and terminal observation under SQLite writer
  contention. The back lease now settles inside the primary's Settle work, in
  the same ledger critical section, as soon as the terminal observation is
  durably recorded — at the measured actual, 0 when unmeasured — so failed or
  unmeasured calls no longer park it against the provider cap until TTL and
  crash recovery cannot leave it undercounted
  ([#420](https://github.com/anvai-labs/sandhi/pull/420)).
- **SDK conformance**: the suite (path-filtered, so it never ran on #414) now
  asserts both budget legs per call; this was the red `main` check that blocked
  publishing 0.16.1, which is superseded by this release.

## [0.16.1] — 2026-11-09

### Fixed

- **Security**: upgraded rusqlite 0.32→0.41 and Rust MSRV 1.95→1.99 to pull in
  libsqlite3-sys 0.39.1 (SQLite 3.54.1), resolving RUSTSEC-2026-0459
  (CVE-2026-119375). Adapted `u64`→`i64` casts in sandhi-store for rusqlite
  0.41's removed direct `ToSql`/`FromSql` for `u64`.

## [0.16.0] — 2026-11-09

### Added

- Upstream back-leg budget caps per provider
  ([ADR-0015](docs/adr/0015-upstream-budgets-back-leg-caps.md)):
  the budget chain now enforces **back-leg** scopes (`upstream:{vendor}`) in
  addition to the front-leg `vk:{id}` / `group:{g}` scopes from ADR-0005.
  Operators can cap per-vendor spend within a virtual key's overall budget —
  a single key that routes to multiple upstreams can limit how much of its
  allocation any one vendor consumes. The ledger reserves and settles
  upstream-scoped units alongside the existing front-leg reservations;
  rollback on cancellation releases both legs atomically.

- Central gateway profiles with per-user profile endpoint
  ([TD-0017](docs/td/TD-0017-transport-security-and-ingress-protocol-breadth.md)):
  `GET /admin/profiles` serves the curated profile catalogue; authenticated
  users can download their own resolved profile via `GET /profile`
  (content-negotiated JSON). The proxy no longer requires operators to
  distribute profile bundles out-of-band — the gateway is the single source
  of truth. Profile download lifecycle is documented on the revoke surface.

- Optional deployment topology file: `GET /admin/topology` returns the
  declared deployment map (upstreams, regions, capabilities) and the
  dashboard renders it as a topology card. The file is operator-managed;
  the gateway serves it verbatim with no discovery of its own.

- Dashboard UX: sidebar navigation, sticky table headers, pagination
  controls, refresh status indicator, and adoption of the AnvaiOps family
  design tokens for visual consistency across the operator surface.

### Fixed

- The admin CLI and webhook sender now refuse to follow HTTP redirects from
  upstream targets. Model provider requests already refused redirects at the
  typed seam; the operator-facing clients were missing the same guard, so a
  misconfigured or compromised upstream could redirect admin traffic to an
  unintended destination.

- Dashboard topology card no longer leaks raw epoch seconds into the vkey
  expiry display — timestamps are humanized (`in 3 days` rather than
  `1731200000`). The card loader also handles the empty-topology case
  without a stuck spinner.

- Provider model requests refuse HTTP redirects at the typed seam: a 3xx
  from an upstream is surfaced as an error rather than silently followed,
  consistent with the admin CLI and webhook fix above.

## [0.15.0] — 2026-11-06

### Added

- Dual-scheme HTTP+HTTPS listeners
  ([TD-0017 D7](docs/td/TD-0017-transport-security-and-ingress-protocol-breadth.md)):
  `SANDHI_HTTP_BIND` opts a second, plaintext HTTP listener into the same
  process as the TLS listener, for trusted-network clients that cannot speak
  HTTPS. Both sockets bind before either accepts and share one admission
  domain — one connection budget, one per-IP table, one graceful drain — so
  the connection caps bound the process, not the port. The companion requires
  listener TLS (without it `SANDHI_BIND` is already plaintext HTTP, so the
  setting fails startup rather than silently duplicating the scheme) and must
  not share a listening socket with it (family-aware check: `0.0.0.0:P` vs
  `127.0.0.1:P` is rejected; `[::]:P` and `0.0.0.0:P` legitimately coexist).
  A non-loopback companion warns at startup; each scheme is disabled by the
  absence of its setting. Same-port protocol multiplexing was considered and
  rejected — a first-byte ClientHello sniffer re-opens the class
  [ADR-0009](docs/adr/0009-http1-only-listener.md) keeps out of the accept
  path.
- Transport operability for pinned-agent upstreams: per-credential
  `User-Agent` override (vault `user_agent` field) for agent-allowlisting
  vendors, with `sandhi/<version>` as the shared default; configurable
  upstream connect timeout via `SANDHI_CONNECT_TIMEOUT_SECS`; and upstream
  dial/error logging — every upstream non-success logs at WARN with status,
  vendor request id and the bounded upstream body (the class of string that
  identifies vendor-side 405s), every dial logs its URL at DEBUG.
  Client-facing errors stay redacted by default.
- Policy inspection now covers the Anthropic Messages input format on
  `/v1/messages`: the policy gate previously failed closed
  (`503 policy_unavailable`, `unsupported_dialect`) on every
  Anthropic-ingress request because `InputFormat` had no Messages variant;
  those bodies are now classified policy input rather than a denial.
- Dialect parity for agent clients
  ([ADR-0014](docs/adr/0014-dialect-parity-counting-and-streaming-fidelity.md)):
  - `POST /v1/messages/count_tokens` (Claude Code) and
    `POST /v1beta/models/{model}:countTokens` (Gemini clients) now answer
    from the request body alone — full auth/allowlist/policy/rate-limit
    pipeline, but no dispatch, reservation or usage event (previously 404 and
    501 respectively). The estimate matches what budget reservation uses.
  - Gemini SSE streams now render tool calls: buffered across the canonical
    start/argument-delta events and emitted as one complete `functionCall`
    part (the protocol has no partial frame — these events were previously
    dropped, breaking agentic Gemini clients on cross-family routes). Stream
    errors render as `{"error": ...}` frames instead of vanishing.
  - Anthropic SSE streams maintain the content-block lifecycle: explicit
    `content_block_start`/`content_block_stop` with unique indices, thinking
    and text as distinct block types, and a spec-shaped `ping`.
  - Responses SSE streams fold streamed text and buffered function calls into
    the terminal `response.completed` frame's `output` (and complete
    `output_item.done` items) — what Codex-class clients re-read.
  - OpenAI completion objects and chunks carry the spec-required `created`
    timestamp.
  - Translated traffic stays labeled: every usage event carries the ingress
    `route`, so OpenAI→Anthropic/Gemini translation never masquerades as
    native-dialect traffic.

- Translation-plane prompt caching for third-party OpenAI-compat clients
  ([ADR-0013](docs/adr/0013-native-extensions-passthrough-and-auto-cache-control.md)):
  a cross-family route to an Anthropic upstream now auto-places
  `cache_control: {type: ephemeral}` on the last system block and the last
  tool when the request carries no client-supplied native bucket — previously
  such requests silently lost prompt caching entirely (the OpenAI body has no
  `cache_control` field and the decoder never synthesized one). A
  client-supplied `extensions["anthropic"]` bucket — including the empty
  object — suppresses auto placement and keeps marker placement client-owned.
- Guarded `sandhi_extensions` passthrough on the OpenAI-compat ingress:
  clients can exercise family-native request extras (Anthropic
  `cache_control` placement, provider `top_k`/`metadata`, Gemini
  `safetySettings`) via a reserved body field
  (`"sandhi_extensions": {"<family>": {...}}`). Validated at decode
  (object-of-objects, family-slug keys, decode-owned `openai` bucket
  rejected, field removed from the body clone) and safe by encoder
  construction: every family encoder inserts the typed fields after cloning
  its bucket, so a passthrough can only add native extras, never override
  the decoded contract. The reserved key is gateway-consumed, never
  forwarded: it is an allowed (and classified — bucket text is classifier
  input, not a policy blind spot) key in every strict policy allowlist,
  stripped from the forwarded bytes after the policy gate (including escaped
  JSON spellings), and dropped from the Anthropic/Responses/Gemini decoder
  body clones.

### Fixed

- Policy inspection no longer bricks a session whose history contains a
  malformed tool call. A model's non-JSON `arguments` is replayed verbatim in
  conversation history; failing the policy gate closed on it denied every
  later request of the session. Such arguments are now inspected as text —
  with a JSON-escape-decoded view added, so escapes cannot hide content from
  evaluators — while syntactically-valid JSON that strict decoding rejects
  (duplicate keys, out-of-range numbers, lone surrogates, excess depth) still
  fails closed, because it could decode differently in a consumer than in the
  evaluator (#400).
- The neutral chat contract no longer rejects `temperature` alongside
  `thinking.enabled` at ingress. That earlier guard in this release train was
  family-blind: `ChatRequestV1::validate()` runs for every dialect before the
  target upstream is known, so legal non-Anthropic traffic (documented agent
  profiles that pin temperature while thinking, e.g. kimi-k3 at
  temperature 1.0) was refused with an "Anthropic API constraint" error where
  it previously forwarded fine. The constraint stays family-scoped where it
  belongs: the Anthropic encoder still drops `temperature` when thinking is
  enabled.

## [0.14.1] — 2026-10-25

### Fixed

- Security: four dependency advisories patched across all three lockfiles —
  rustls-webpki 0.103.15→0.103.16 (RUSTSEC-2026-0382, distrusted intermediates
  accepted), webpki-roots and webpki-root-certs 1.0.9→1.0.11
  (RUSTSEC-2026-0381/-0383, distrusted emSign roots), tokio →1.53.3
  (RUSTSEC-2026-0386, AsyncFd I/O-safety unsoundness). RUSTSEC-2026-0387
  (crypto-bigint 0.5.5 constant-time variability, no in-range fix while
  openidconnect pins the 0.13 curve family) is assessed
  not_affected_under_reviewed_usage in a new machine-checked record; the OIDC
  advisory gate now validates both records and enforces crypto-bigint
  containment as a disconnect test. The RUSTSEC-2023-0071 record window was
  re-dated after independent verification (#387).

### Changed

- Stream-setup (time-to-first-byte) timeout default raised from 30s to 90s
  (`TimeoutConfig::stream_setup`): measured glm-5.3 cache-miss prefills of
  ~50K-token prompts through a chained LAN gateway regularly exceed 30s
  before response headers; the old bound converted a healthy-but-slow
  prefill into a 504 plus a full re-prefill retry. The bound is now also
  configurable per transport — `stream_setup_timeout_secs` on
  `ProviderTransportConfig`, every typed factory constructor, and the
  Python/Node bindings (`provider(...)` / `openai_compat(...)` /
  `openai_responses(...)`), mirroring `stream_idle_timeout_secs`. In both
  bindings the new parameter is appended LAST so existing positional callers
  keep their argument meanings; `None` inherits the new default. Note two
  deliberate consequences of the raise: (a) callers that opted into retries
  re-arm a fresh setup budget per attempt, so their worst-case hang against a
  dead upstream grows in proportion (30s×attempts → 90s×attempts) and the
  circuit breaker takes proportionally longer to open; (b) `timeout_secs`
  bounds only non-streaming `complete()` calls — a streaming caller setting
  `timeout_secs` below 90 no longer gets a coincidental sub-90s first-byte
  bound and should set `stream_setup_timeout_secs` explicitly. The proxy's
  configured streaming deadlines (when present) still take precedence over
  these transport defaults, so proxy paths are unchanged.

- Policy request-inspection ceiling raised from 256 KiB to 4 MiB
  (`max_body_bytes`, issue #380): agentic client sessions exceed 256 KiB
  mid-conversation and were denied fail-closed. Evaluator text-view caps
  (embedded ONNX, Python workers, remote) were raised in step so a body that
  passes the engine gate does not fail closed inside an extension. Regex
  evaluation remains linear-time and deadline-checked; the policy-document
  schema is unchanged.
- Budgets can now discount prefix-cached input: `SANDHI_CACHE_READ_WEIGHT`
  (basis points, default 10,000 = 1x neutral) scales only the cache-read term
  of the budget charge — reservations stay conservative full-price, raw usage
  recording and the SQL `billable` aggregate stay neutral, alerts follow the
  discounted spend automatically (issue #381; interim global knob ahead of
  TD-0032 W03/W04). Applies to new settlements; historical charges are
  immutable. The Prometheus usage series reports the weighted charge while
  the usage event and dashboard `billable` stay neutral — the two surfaces
  intentionally diverge when the weight is set.


## [0.14.0] — 2026-10-15

### Fixed

- Update Rustls to 0.23.46 in all three lockfiles for RUSTSEC-2026-0346 through
  RUSTSEC-2026-0349; raise the proxy direct dependency minimum accordingly.
- Preserve completed Codex tool arguments when the terminal response contains the
  authoritative payload (#368).
- Admit Codex streams with explicit bounded deadlines through the existing proxy
  admission path (#369).

### Added

- Opt-in Rust weighted allowance quotes over qualified usage, with checked arithmetic
  and separate cache/input/output/reasoning categories (#370). This is a calculator;
  proxy budgets and durable settlement still use their existing neutral units.

### Changed

- Isolate proxy request preparation and shared access helpers (#365).
- Align documentation with the Anvai family design tokens (#367).
- Synchronize Rust, Python, Node and binary package identities to 0.14.0.
- Pin the optional SentinelPass IPC protocol exactly to the latest published
  non-yanked 0.17.0; the resolved version is unchanged. The scheduled updater
  preserves exact pins and verifies that only the live dependency changes.

### Compatibility and limits

- Wire contracts and default accounting behavior remain unchanged. Private-CA support
  from earlier releases is retained.
- Weighted enforcement, managed deployment and mixed-team C5 acceptance remain open.
  See [release gates](docs/releases/v0.14.0.md). Open PRs #362–#364 are not included.

## [0.13.0] — 2026-10-10

### Added

- Opt-in bounded transparent OpenAI Chat streaming through the existing tracked
  admission, immutable terminal observation and durable settlement owners. Clean
  HTTP completion waits for a receipt; qualified final counts survive disconnect,
  timeout and shutdown without replaying inference (#352–#355).
- Strict complete-event streamed usage qualification and an opt-in Rust raw-response
  observation handle. Invalid, conflicting or absent evidence retains unresolved
  liability instead of inventing a zero charge. Existing metered defaults and
  Python/Node transport facades remain unchanged.
- Standalone buffered/streaming process acceptance across token and CA-verified
  TLS/OIDC modes: SIGKILL before/after terminal persistence, SQLite contention,
  grant-revoked recovery and stream completion/disconnect/SIGTERM (#350, #351, #356).

### Changed

- Re-qualify optional AgentBrowser integration against 1.16.1; it remains a test
  tool, not a runtime dependency.
- Synchronize all package identities to 0.13.0. Wire contract versions are unchanged.

### Compatibility and limits

- Tracked streaming requires complete route streaming deadlines, an explicit output
  bound, retry-free transparent OpenAI Chat transport and Block policy. Unsupported
  shapes are refused before admission; no alternate provider or protocol fallback.
- This source milestone does not establish packaged-artifact, managed deployment,
  upstream cancellation, tokenizer/cache/session or mixed-team C5 acceptance. Follow
  the [release and adoption gates](docs/releases/v0.13.0.md).

## [0.12.0] — 2026-10-10

### Added

- Linux aarch64 Python wheels using manylinux2014 and the existing CPython 3.11+
  stable ABI. Native arm64 CI tests the release wheel on Python 3.11–3.13, and
  release verification now requires this platform alongside the existing wheels.
- Opt-in tracked buffered HTTP accounting: atomically correlated admission,
  qualified terminal usage, retained ownership and bounded recovery through the
  original ledger. Actual-process tests cover crash/restart and terminal publication
  under SQLite contention. Tracked TLS/OIDC, streaming lifecycle, release/deployment
  and full mixed-team acceptance remain separate gates (#337–#340).
- Opt-in prepared admission in the existing bounded settlement worker registry,
  with typed result ownership across waiter cancellation and late commit. Existing
  Rust Work/Outcome APIs and HTTP defaults are unchanged; tracked HTTP activation
  is opt-in, with full lifecycle acceptance still a separate gate.

### Changed
- Update SentinelPass protocol to 0.17.0 and the hyper-util/tokio-rustls transport
  dependencies. Qualify integration with InferFlux 0.5.0 and optional AgentBrowser
  1.16.0; AgentBrowser remains a test tool, not a gateway runtime dependency.
- Raise the declared MSRV to 1.95 and migrate the atomic `fetch_update`
  call sites to `try_update` (renamed upstream; the alias is deprecated
  since 1.99).

### Fixed
- Update the documentation toolchain past the Material search-suggestion XSS
  and PyMdown path-traversal/ReDoS advisories.
- `VaultStore::backend_from_env` reports backend misconfiguration as an
  error instead of terminating the process; the proxy binary owns the
  exit, so library consumers no longer die at startup.
- The credstore backend rejects symlinked credential files, keeping the
  read inside the provisioned directory.

### Docs
- Add the MkDocs operator site with visual accounting guidance, a canonical-source
  documentation map and AnvaiOps-aligned light/dark/system styling.
- Restore per-version compare links in the changelog footer (0.8.0
  through 0.11.0 were resolving to plain text).

## [0.11.0] — 2026-10-02

### Added

- Credstore vault backend: `SANDHI_VAULT_BACKEND=credstore` reads provider credentials
  from a systemd encrypted-credential directory (`SANDHI_CREDENTIALS_DIR`), so the
  gateway restarts and serves without the SentinelPass daemon, vault, or master
  password available. Provision and rotate with `sentinelpass service-credential
  install` (sentinelpass >= 0.14.0).
- Non-interactive client-credentials token grant (TD-0031): `POST /auth/token` issues
  gateway tokens for registered clients without an interactive OIDC round trip.
  Tokens auth mode only — startup refuses `SANDHI_CLIENT_CREDENTIALS_FILE` together
  with OIDC SSO mode.
- Governed plaintext embeddings and completions pass through the shared admission path.
- Optional sensitive-text ONNX audit bundle, with audit and policy status surfaced
  through gateway policy endpoints.
- Identity-bound gateway policy with bounded evaluators for admission decisions.
  Scope: with policy evaluation enabled, only OpenAI-dialect ingress is served —
  Anthropic, Responses and Gemini dialect requests fail closed with 503 — and rules
  carrying `groups`/`roles` selectors refuse subjects without a known directory
  membership.
- Chat wire contract minor 10 (additive policy schema documents; bindings regenerated).
- Durable settlement and admission records: immutable terminal usage observations,
  atomic admission intents, fenced dispatch authorization, owned settlement evidence,
  retained settlement job ownership, and a bounded terminal recovery inventory.

### Fixed

- Provider clients load private CA roots for private-cluster TLS.
- The SentinelPass IPC backend now speaks the secured 0.13.x protocol and requires a
  daemon of sentinelpass >= 0.14; against an older daemon it fails closed (no
  plaintext retry) and the gateway continues without those credentials. Validate the
  protocol at startup instead of assuming it.
- The Rust 1.99 `fetch_update` deprecation is silenced at its four call sites while the
  workspace MSRV remains 1.75.

## [0.10.1] — 2026-09-24

### Fixed

- Dashboard primary-action labels retain contrast on hover in light and dark themes.
- Overview cards distinguish token totals from cache reporting and latency details;
  narrow screens keep attribution tables independently scrollable and keyboard accessible.

### Added

- Dashboard section navigation, a skip link, larger controls and reduced-motion support.
  The standalone dashboard retains existing OIDC roles and accounting behavior.

## [0.10.0] — 2026-09-24

### Added

- Optional buffered and streaming deadline policies resolve global, credential-endpoint
  and exact-model limits after authorization. Startup rejects invalid policy; admin
  preview/apply distinguishes active and desired settings and requires restart.
- Streaming policy supplies a complete setup/idle/body triple. The body owner closes
  unread or backpressured upstream streams at its deadline, on disconnect, or at
  shutdown grace expiry, while preserving measured usage and cleanup ownership.
- An owned settlement-attempt API preserves unresolved reservations/charges across
  ledger failures and exposes explicit outcomes. Poisoned shard locks return errors
  on the durable evidence path instead of unwinding through the owned transition.
- OIDC onboarding documentation explains both identity-provider admission and explicit
  gateway role bindings.

### Compatibility and acceptance limits

- All new deadline surfaces are optional. Omitted configuration keeps existing wire
  behavior, deadlines, OIDC authorization and zero POST retries unchanged. Both
  executables, four crates and both bindings share version 0.10.0. Public Rust API additions are included in this minor
  release; wire/chat contract versions remain unchanged.
- Transport deadlines do not establish bounded settlement or origin GPU cancellation.
  HTTP finalization still uses the existing settlement path; the owned library API
  does not add durable pending-work recovery or an authoritative HTTP receipt.
- Live InferFlux lifecycle and Victor mixed-team C5 acceptance remain separate gates.
  Publishing this version does not establish those results.

## [0.9.1] — 2026-09-23

### Fixed

- A cancelled older dashboard session check no longer clears a newly submitted
  token. Failures of the current session check still clear protected data. Browser
  regressions now identify the held authenticated request before clearing a token.
- Raw streaming requests now collect non-success response bodies within the original
  setup deadline. An upstream that sends error headers and then stalls can no longer
  evade the setup and idle guards. Timeout observations retain the received status
  and request ID, and the timed-out response connection is released.
- Successful streaming bytes, default deadlines, retry policy, OIDC authorization
  and public API/schema contracts remain unchanged. Global/endpoint/model deadline
  overrides remain a separate planned feature, not part of this patch.

### Release scope

- Both executables, all four crates and both bindings use 0.9.1. This release includes
  the source repair from [#291](https://github.com/anvai-labs/sandhi/pull/291); it does
  not resolve Victor's separate buffered InferFlux liveness failure or close C5.

## [0.9.0] — 2026-09-23

### Security and access

- OIDC subject bindings can explicitly grant `allow_diagnostics` for bounded,
  read-only persisted usage diagnostics. A separate accounting identity can combine
  this permission with the viewer role without administrative writes or inference
  access. This is not tenant/run isolation: permitted diagnostics remain gateway-wide.
- Omitted `allow_diagnostics` defaults to false. Existing admin access, operator/viewer
  permissions, browser CSRF checks, per-request OAuth introspection and explicit token
  compatibility remain unchanged. Standalone OIDC remains the default.

### Compatibility

- Rust callers constructing `auth::Binding` literals must add `allow_diagnostics: false`
  or use `..Default::default()`. Exhaustive matches on `auth::Permission` must handle
  `Diagnostics`. These public Rust changes require the 0.9 minor version; existing JSON
  configurations remain accepted with their existing authorization behavior.
- All executables, crates and bindings use 0.9.0. Publication and deployment still need
  their own acceptance; this release does not establish Victor formation or C5 results.

## [0.8.0] — 2026-09-22

### Security and access

- The standalone proxy defaults to OIDC and fails startup when its configuration is
  missing or invalid. Browser sign-in uses authorization code flow with PKCE and
  server-held sessions; explicit viewer, operator and admin roles control dashboard
  access. Agent access uses separately authorized, short-lived OAuth credentials and
  bounded introspection. See the [SSO deployment guide](docs/operator/oidc-sso.md).
- Gateway routing and authentication are independent choices. Direct origin access
  requires origin credentials; authentication failures never trigger a weaker route.
  Existing deployments can deliberately select `SANDHI_AUTH_MODE=tokens` during
  migration. Embedded library construction retains its existing behavior.
- RSA verification has a narrowly scoped, CI-enforced advisory assessment expiring
  2026-10-22. The dependency is not patched; see the
  [assessment and re-review requirements](docs/security/oidc-rsa-advisory.md).

### Changed

- One committed version now identifies both executables, HTTP package identity, Rust
  crates and Python/Node bindings. Release builds verify it rather than rewriting it.
  Homebrew consumes the same immutable executable archives.

### Fixed

- OpenAI-compatible raw streams finalize observed usage at the complete `[DONE]` data
  line, before forwarding it, so clients closing there retain authoritative counts
  without waiting for upstream EOF. Missing usage and genuine preterminal disconnects
  retain partial estimates; bytes and non-OpenAI EOF behavior remain unchanged.

### Added

- Admin-only bounded persisted usage diagnostics by request, session or run, with explicit
  historical evidence limits and no new prompt/body capture or retention. The operator CLI
  bounds response reads and suppresses raw error bodies for this export path.

- Optional cache-read reporting observations distinguish explicit zero, absent and malformed
  origin fields without changing neutral token arithmetic. Legacy/manual counts remain unknown
  unless explicitly annotated; unsupported reporting is never inferred from missing usage.
- Same-population cache reporting coverage across SQLite, run trees, Python/Node bindings,
  dashboard and CLI. Contract minor 9 adds optional JSON fields; public Rust struct literals
  require the new fields or defaults.

## [0.7.0] — 2026-09-17

Published to GitHub, PyPI, all four crates and all three npm packages; hosted and independent
all-target verification passed. See the [delivery record](docs/reviews/three-way-release-review-2026-09-16.md).

### Added

- Per-provider/model input-reservation calibration from final measured usage, retaining cold
  start and bounded estimates; no additional tokenizer calls.
- Per-field origin/boundary latency provenance across events, SQLite, schemas, and bindings
  (chat contract minor 8), plus pinned InferFlux reasoning/auth/usage conformance.

### Fixed

- Missing origin timing no longer clears existing boundary measurements; malformed timing
  outside SQLite's signed range is ignored.
- Origin conformance now preserves streaming delivery and header spelling, injects attribution
  spoof attempts, and compares persisted timing with the origin's rounded values.

### Compatibility

- New fields on public Rust usage structs require literal/destructuring callers to update.
  The approved release target is 0.7.0; JSON fields remain additive and optional. Source
  manifests remain development versions because the release workflow stages tag versions.

## [0.6.1] — 2026-09-08

**Compatibility exception:** the owner explicitly selected `0.6.1` for this release despite
source-breaking additions to the public Rust API. Rust consumers that construct or exhaustively
destructure `ProviderRequest` or `StreamChunk` must account for the new fields described below.
This release does not claim patch-level source compatibility. The capability is opt-in and
non-authoritative; W05c–e remain required before attempt observations can drive accounting,
export or enforcement.

**Fully published:** GitHub binaries, PyPI, all four crates and all three npm packages are
available and independently verified from the immutable tag. PyPI/npm used trusted publishing;
the root npm package exposes SLSA provenance. See the
[release outcome](docs/product/release-safeguards.md#v061-publication-outcome-2026-09-08-utc).

### Added

- **Opt-in physical-attempt diagnostics (W05b).** Sandhi-owned bounded channels can observe each
  actual provider transport invocation, including retry identity, dispatch, provider rejection,
  timeout, cancellation, incomplete streams, neutral usage completeness, response status and a
  bounded provider request ID. The public typed handle exposes explicit observed-call methods;
  transparent forwarding exposes the capability only on its metered methods. Custom providers
  that do not implement physical observation reject the observed path explicitly.

### Changed

- **Provider stream lifecycle is explicit.** `StreamChunk::terminal` replaces the ambiguous
  convention that an empty byte chunk means completion. `ProviderRequest` can carry the opt-in
  attempt context outside the wire body and headers. In the owner-approved `0.6.1` compatibility
  exception, external Rust struct literals must initialize `ProviderRequest::attempt_context` to
  `None` unless opting into observation, and set `StreamChunk::terminal` to `false` for data chunks
  and `true` only for terminal chunks. Exhaustive destructuring must bind the new fields or add
  `..` to ignore remaining fields. Existing constructor calls do not need a construction-site
  change, but consumers that inferred completion from `data.is_empty()` must read `terminal`
  instead. Attempt delivery is
  best-effort and non-authoritative: a full or disconnected bounded channel increments an
  observable dropped counter without delaying provider traffic; no persistence, settlement,
  pricing, export, UI or enforcement behavior is enabled yet.

## [0.6.0] — 2026-09-08

M1 engineering milestone: automated acceptance is approved, including the existing estimate-based
token budgets and single-node evidence limits. Hands-on usability, live broker validation and
deployment recovery ownership remain pre-production gates, not completed acceptance tests.

**Fully published:** GitHub binaries, PyPI, all four crates and all three npm packages are
available and verified. The initial npm authorization failure was repaired after configuring
each package's trusted publisher; the successful retry published signed provenance.
See the [release outcome](docs/product/release-safeguards.md#publication-outcome-2026-09-08-utc).

### Added

- **Safeguarded release train.** Exact-source protected-main CI and immutable tags authorize
  unprivileged cross-platform builds and smokes before publishing. Checked npm bundles retain
  exact platform dependencies and repository identity. Publishers revalidate source authority;
  aggregate verification fails visibly for missing, invalid, yanked or unavailable targets.
  Crates use the owner-selected existing token only in the upload step; PyPI/npm retain OIDC.

- **Operator decision evidence.** Synthetic browser journeys connect reference onboarding,
  one-time keys, persistent attribution, budget intervention and broker recovery. Masked review
  artifacts and an [acceptance decision packet](docs/product/m1-acceptance-decisions.md) separate
  automated correctness from owner choices and observed-user acceptance.

- **Reproducible workload acceptance (W06d automation).** Isolated direct-provider and real
  gateway unary/SSE lanes cover closed-loop/fixed-arrival traffic, exact tenant/run/category
  accounting, denied requests, queue checkpoints and shutdown. Full/compact reports retain
  distributions, resource observations and binary identity. The recorded synthetic baseline
  does not establish production capacity or replace [actual-user acceptance](docs/product/m1-acceptance.md).

- **Isolated recovery rehearsal (W06c).** Fixed-topology single-file/two-shard restart and
  offline snapshot/restore drills verify retained accounting, access state and continued service.
  Negative cases cover malformed snapshots, real crash leases, unavailable broker authority
  and post-snapshot revocation reconciliation; AgentBrowser checks restored dashboard evidence.
  The [recovery runbook](docs/operator/recovery-drill.md) requires quarantine and separate secret
  provisioning. This is test-only rehearsal tooling, not online backup, automatic production
  restore, live broker certification or a lossless accounting guarantee.

- **Drain-aware readiness (W06a).** `/readyz` distinguishes traffic readiness from `/healthz`
  liveness, with bounded HTTP/TLS same-port quiesce subject to existing connection caps.
  Shared cutoff rejects queued/upload-spanning model calls and admin mutations before new
  authorization; abandoned reservations retain rollback ownership. One binary deadline covers
  connections, accounting, writers, telemetry and runtime teardown; incomplete cleanup exits
  124 without promising persistence. Library timeouts report unfinished cancellation without
  terminating the host. See the [operator guide](docs/operator/proxy-guide.adoc) for probe
  migration, partial config results and `SANDHI_SHUTDOWN_QUIESCE_MS`.

- **Best-effort buffer visibility (W06b).** Sender-free usage/alert writer snapshots feed
  authenticated Prometheus capacity, queued, in-flight and rejected-item metrics with fixed
  labels and explicit unconfigured states. These are observation-queue signals, not database
  commit confirmation or authoritative outbox backlog; recovery/restore gates remain open.

- **Settlement evidence storage foundation (W05a).** Separate opt-in store APIs commit a
  neutral charge and immutable receipt atomically, reject conflicting replays, and provide
  bounded delivery claims with stale-worker fencing and retained acknowledgement tombstones.
  Legacy single-file shard migration refuses evidence-bearing sources. This is not yet wired
  into proxy accounting and is not a physical-attempt record or network exporter; see the
  [remaining accounting gates](docs/product/attempt-accounting-and-evidence.md).

### Fixed

- **Dashboard run lookup.** Read the API's wrapped run response and validate run identity,
  tree shape and safe nonnegative counts before rendering. Malformed responses show unavailable
  state instead of stale or misleading totals; step labels remain escaped.

- **Configured storage fails closed at startup.** Failed initialization of a configured usage,
  credential-metadata, virtual-key, alert or enforcement database stops startup before binding;
  it no longer substitutes an uncapped memory ledger or drops configured components. Only an
  absent `SANDHI_STORE` selects memory mode; empty/invalid, `:memory:` and SQLite `file:` URI
  configuration is refused. Repair storage if a deployment previously relied on
  fallback. This does not change runtime `Warn`/`Block` policy or require a reachable external broker.

- **Binding dependency security gate.** Upgrade PyO3/async bridge to patched 0.29 releases,
  explicitly retain GIL-required behavior and declare the existing locked source-build floor
  of Rust 1.88. Advisory CI now checks all three independent Rust workspaces with all features,
  including binding-only and advisory-policy changes; no vulnerability ignores are added.

- **Checkpoint review corrections.** Credential onboarding retains case-insensitive `api-key`
  compatibility while rejecting unknown schemes. Partial config failures retain safe broker
  reconciliation facts. Python `parse_usage` preserves reasoning counts and inclusion through
  custom-parser callbacks, matching the native accounting semantics.

- **Safe native broker onboarding.** SentinelPass IPC runs on a dedicated runtime thread with
  bounded queue/deadlines; credential mutations are serialized and offloaded from async workers.
  API/CLI/dashboard can register an existing reference using a read grant without writing a
  secret. Capabilities distinguish support from authorization; missing configuration no longer
  silently selects another backend. Locked/denied/missing/timeout states are distinct and broker
  error text is redacted. Local revoke reports secret cleanup separately from broker/provider
  revocation; startup reloads every exact credential label. See the
  [broker contract](docs/product/broker-integration-contract.md) for migration and limitations,
  including potentially applied timed-out writes, unbounded legacy CLI reads, and pending live
  broker/lifecycle certification.

- **Explicit reasoning accounting (contract minor 7).** Provider parsers now carry
  `reasoning_included` through typed usage, events, aggregates, SQL and settlement. Gemini
  thoughts are added even when smaller than candidate output; included-output providers are
  not double-counted. Proxy events and bindings retain the reasoning dimension; translated
  usage follows the destination's output/cache convention. Existing rows retain legacy totals,
  with no historical ledger rewrite. Upgrade strict validators/accounting readers before
  consuming the new field; see [migration and guarantees](docs/product/metering-and-budget-guarantees.md).
  Budget controls are explicitly estimate-based; overshoot can involve multiple in-flight calls.
  Gemini typed streams defer completion until final usage arrives, fixing zero usage in
  translated Responses completion frames and preventing success after a transport failure.

- **Committed management writes.** Failed durable budget updates return 503 without changing
  the live policy; concurrent updates publish metadata in commit order. Invalid window/policy,
  empty scope, out-of-range limits and invalid alert thresholds are rejected. Config apply now
  reports failed items and returns 503 for incomplete application, preserving committed results
  and one-time keys; inventory read failures are not treated as empty or already satisfied.
  Inline alert failures report the committed budget explicitly. The CLI preserves partial
  results with a nonzero exit, and the dashboard distinguishes incomplete application.
  Rust callers of `ProxyLedger::set_budget` must now handle its `Result`.

- **Dashboard authentication and trustworthy states.** Served UI assets now share one
  authenticated read/write path, keep the admin token only in page memory, and clear privileged
  state on token changes. Locked, forbidden, unconfigured, unavailable and stale data are
  distinct; failed usage/key/budget/alert storage reads return 503 instead of empty totals.
  Script-safe actions, CSP and no-store management responses protect the operator surface.
  One-time minted keys remain visible after refresh. Added real-browser and optional
  AgentBrowser smoke regressions; no live-vault integration is implied.

- **Npm package preparation and safe retries.** Generate both platform directories, reject
  missing native artifacts, and publish the root package with exact platform dependencies.
  An npm-only repair accepts safeguard-era tags with verified main CI; existing immutable
  package integrity must match before a retry skips it. The v0.5.1 npm packages already exist
  and remain untouched; presence alone does not establish how they were authenticated.
  The v0.6.0 build/pack checks passed; after correcting per-package trusted-publisher bindings,
  npm-only repair run `34188380114` published and verified all three packages.

## [0.5.1] — 2026-09-03

The release-plumbing patch: **npm distribution lands** via Trusted Publishing under the
`@anvailabs` org we own — OIDC-pinned to this repository, workflow, and environment, with no
token anywhere to leak or rotate — and the release binaries can finally build with native
SentinelPass IPC as the workflow has requested since v0.3.0. No runtime behavior changes: the
Python wheel is unchanged, and the crates differ only in version metadata and the proxy's
forwarded feature declaration. *(The run's npm leg failed on a missing platform-dir generation
step — crates.io, PyPI, and the binaries all landed; see Unreleased for the fix and the repair
path.)*

### Added

- **npm distribution via Trusted Publishing, under `@anvailabs/sandhi`.** The Node binding now
  publishes as `@anvailabs/sandhi` — the npm org we own; `anvai-labs` was **not available on
  npm**, so the package scope intentionally differs from the GitHub org (RELEASING.md records
  why). Publishing is OIDC-based exactly like PyPI: the npm Trusted-Publisher binding pins
  repository `anvai-labs/sandhi`, workflow `release.yml`, environment `npm` — **no token exists
  anywhere** to leak, rotate, or scope, replacing the earlier NPM_TOKEN plan. The publish job
  mints the OIDC assertion (`id-token: write`, Node 24's npm speaks OIDC natively), and the
  registry verifier now expects npm on every release (`EXPECT_NPM=0` remains for verifying
  tags that predate the package's existence, through v0.5.0).

### Fixed

- **Release binaries can enable native SentinelPass IPC as intended.** The release workflow has
  requested `sandhi-proxy --features sentinelpass-ipc` since v0.3.0, but that feature existed only
  on `sandhi-store`; the proxy package did not forward it, so the exact binary build command was
  invalid. `sandhi-proxy` now forwards the feature and CI compiles/tests that release seam.

## [0.5.0] — 2026-09-02

The contract-discovery and transport-security release, carrying a full design audit's accepted
set. TD-0021 completes end to end: an HTTP consumer can now ask which contract it is talking to
(`GET /version`, the `x-sandhi-contract-version` response header), Node's typed errors reach
parity with Python's, client-facing error construction is single-sourced with redaction by
default, and idempotent metering makes **the meter count logical calls while enforcement counts
physical calls** — semantics stated exactly, counters for both sides. The listener grows
**opt-in TLS termination** (TD-0017 P1) over the same admission, timeout, accounting, and drain
path as plaintext — no second protocol surface to drift. The design audit's fixes close a live
default-config Gemini 404, two unbounded-growth paths in default deployments, and an
authenticated metric-cardinality DoS, while making the ledger's hot reads index-only and the
run-cost tree linear; its structural findings are registered as TD-0024/TD-0025 and the gap
register now runs G01–G32.

### Added

- **Idempotent metering** (TD-0021 P4, D1/D2/D3): a retried call carrying the same
  `(virtual key, idempotency-key)` inside the dedup window — whose TTL matches the 15-minute
  lease TTL and whose storage shares the enforcement ledger's own SQLite, so it survives exactly
  the restart a crash-retry makes most likely — has its duplicate usage event dropped: **the
  meter records the logical call once**. Semantics stated exactly: *the meter counts logical
  calls; enforcement counts physical calls* — the retry's lease still settles into spent, because
  the retry really consumed upstream tokens. Both sides visible: `sandhi_idempotent_replays_total`
  (reused settlements) and `sandhi_idempotent_fallbacks_total` (volatile-arm keys metered without dedup).
  The client's retry still happens upstream (this deduplicates the *meter*, never the response);
  a repeat outside the window is a new logical call; when dedup is unavailable the call is
  **counted**, never dropped. The key is the `(vkey, idempotency-key)` pair with no request-body
  hash; expired dedup rows are pruned by the reclaim sweep, not only on sight. ADR-0005 D7's
  "reconcile-once" promise is honoured for the meter.
- **Opt-in listener TLS** (TD-0017 P1): `SANDHI_CONFIG` accepts a `tls` object containing PEM
  certificate-chain and private-key paths. The pair is read and validated before bind, HTTPS uses
  the same HTTP/1 admission, timeout, accounting, and drain path as plaintext, and a silent TLS
  handshake is bounded by the configured header-read deadline. Plaintext remains the compatible
  loopback default; a non-loopback plaintext bind now emits a credential-exposure warning.
- **HTTP contract discovery** (TD-0021 P2, #204): ungated `GET /version` returns the wire
  and chat contract versions and the wired ingress dialects; `GET /admin/version` (behind the
  admin gate) adds the capability booleans (transparent plane, durable ledger, alerts, admin
  API, rate limits, OTel export); every proxied response — including dialect-shaped errors —
  carries `x-sandhi-contract-version`, so an HTTP consumer knows which contract it is talking
  to at the moment a mismatch presents. The HTTP form of the TD-0008 handshake.

### Changed

- **Rust (`sandhi-providers`)**: `FamilyFacts` gains a `default_base_url: &'static str` field (with
  `ProviderFamily::default_base_url()`). Source-breaking for external consumers constructing
  `FamilyFacts` by struct literal — the same class as 0.4.0's factory-signature change; in-workspace
  and binding callers are unaffected (the only construction site is `facts()` itself).

### Fixed

- **`input_estimate` reads the request body instead of re-serializing the prompt** (design audit
  A4). The reservation ceiling's input side re-serialized `messages` + `tools` to JSON on every
  request — a second full prompt materialization (on top of body → `Value` → `ChatRequestV1` →
  native re-encode) purely to divide its byte length by four. The estimate now divides the
  ingress body's length. Adversarial review of this change falsified the first-draft "wire body
  is a superset" claim — the decoders inject a default `{"type":"object"}` schema for schema-less
  tools, so Anthropic's bare tool form and Responses' flat form can carry less wire than their
  neutral serialization — so the pinned contract is the honest one: approximately-conservative
  with a **bounded deficit** of ~8 tokens per schema-less tool (31 injected bytes ÷ 4), measured
  and pinned per dialect including the adversarial shapes, and marginal against the
  output-ceiling-dominated reservation (ADR-0005 D1; accuracy semantics otherwise unchanged —
  still bytes/4, the script-aware estimator remains TD-0016 R2's).
- **Metric label cardinality is capped** (design audit A2 — an authenticated memory-DoS).
  `model` is a deliberate metric dimension, but its *values* are caller-supplied on the typed
  plane (the per-key model allowlist is optional), so any holder of a valid virtual key could
  grow the label-keyed registry maps without bound by rotating model strings — while the
  `Labels` doc claimed every field was "never bounded by traffic". The registry now admits at
  most `DEFAULT_MAX_METRIC_SERIES` (1024, matching the usage aggregator's cap) distinct label
  series; further new series fold into a shared `(overflow)` model — the stats fold's precedent.
  Existing series are never evicted and totals stay exact; only per-series detail degrades.
  Operators with genuinely larger fleets set `SANDHI_METRICS_MAX_SERIES` in the binary.
- **Single source for family default base URLs** (design audit A1, the #196 drift class). The
  proxy's own hard-coded defaults had drifted from the catalog: Gemini without `/v1beta` — in
  `default_base_url`, the `SANDHI_GEMINI_KEY` env registration, and the typed-runtime fixtures —
  meaning a default-config Gemini call POSTed to `…/models/{model}:generateContent` with no
  version segment and 404'd on every call; Cohere sat on the legacy `api.cohere.ai` domain.
  Family defaults now live once on `FamilyFacts`
  (`ProviderFamily::default_base_url()`), consumed by the proxy's `default_base_url`, the
  standalone env registrations, and both bindings' `provider()` dispatch, with a new test
  pinning them to the catalog descriptors so the copies cannot drift silently again.
- **The default no-store sink is bounded** (design audit A3). When `SANDHI_STORE` is unset, the
  standalone proxy's usage sink was an unbounded `Mutex<Vec<UsageEvent>>` — the default
  no-config deployment grew memory monotonically (~19 allocations per event, forever).
  `InMemorySink` is now a ring retaining the newest events (default 10 000, tunable via
  `SANDHI_MEMORY_SINK_MAX`), counting evictions and logging them at powers of two exactly like
  `BufferedSink` — no bound ships unobservable (TD-0014's rule). `InMemorySink::new()` keeps its
  signature; `with_capacity` is additive.

### Internal

- **Node typed-error parity closed for real** (TD-0021 P1, #203): `SandhiProviderError` is
  now rewired on every provider-boundary path (`completeJson`, `streamJson` setup,
  `TypedEventStream.read`), with an `instanceof` conformance test; binding-internal
  validation errors deliberately stay ordinary `Error`s (the class distinction between
  provider and binding failures is the point). TD-0008's scorecard row and follow-up C
  closed with citations.
- **Single-source client-facing error construction** (TD-0021 P3, #206): one `IngressError`
  type owns status, code, dialect rendering, and the redaction decision; the default
  constructors are redacted and full detail is the explicit named opt-in, so a future error
  path cannot leak an upstream body by omission. All 29 call sites and the existing
  dialect-shaping tests unchanged.
- **Store/stats hygiene bundle** (design audit A5/A6/A7; zero behavior change): the ledger's
  settled-spend and reserved SUMs are now index-only scans — a covering index
  `(scope, settled, settled_at, actual, ceiling, expires_at)` replaces the two-column
  `(scope, settled)` index whose matching rows each cost a table fetch, so admission work no
  longer grows with the scope's settled history (row retention itself stays TD-0024's);
  asserted by an `EXPLAIN QUERY PLAN` test, not by trusting the DDL. `RunCostTreeV1` assembly is
  linear (a parent→children index replaces the per-node full-key rescan — the O(n²) in steps);
  the assembled tree is byte-identical, pinned by the existing orphan/cycle/double-count tests.
  `idx_vkeys_hash` is dropped (the `secret_hash UNIQUE` constraint already maintains that index —
  it was pure write amplification), `hex_encode` is table-driven instead of per-byte `format!`
  with a FIPS known-answer vector pinning the encoding, and `MeteredProvider`'s doc now states
  its audience (embedders via the bindings) and its deliberately different no-estimate semantics
  vs the proxy's `RequestAccounting`. One-time cost worth naming: the first open of a populated
  store builds the covering index with a table scan proportional to lifetime reservations —
  bounded, once, and exactly the growth TD-0024 exists to cap.
- **Pin automation takes its no-op path** (follow-up to the #194 repair, caught by the post-merge
  verification dispatch): the gate compared a v-prefixed crates.io latest (`v0.8.0`) against the
  bare manifest pin (`0.8.0`) — never equal, so an already-current pin fell through to the bump
  branch and failed there; and the bump script only rewrote the historical git `tag = "vX.Y.Z"`
  form, while the manifest has carried a crates.io `version = "0.8.0"` pin since #188. Versions
  are now normalized bare at both sources and the script rewrites either shape it finds. The
  pre-push verification also gains `--features sentinelpass-ipc`: the pin is an optional
  dependency, so the plain `cargo check -p sandhi-store` compiled none of it. Adversarial review
  of the fix added two corrections: the check now runs *before* the commit and stages the
  refreshed workspace `Cargo.lock` (the automated branch would otherwise ship a manifest/lock
  mismatch), and the automated PR body lost its backticks — inside the double-quoted `--body`
  they were shell command substitution, re-running the build mid-argument and emptying the body.

## [0.4.0] — 2026-09-01

The attribution-integrity patch. One user-facing fix — the FFI's `provider()` dispatch silently
dropped `headers_json` for the four non-OpenAI families — plus the Rust API correction that fix
required (a breaking change to a published crate, hence the minor bump). The InferFlux corpus
also gains its cache-split regression fixtures, and the sentinelpass protocol-pin automation
(reintroduced in #191) actually works now.

### Fixed

- **FFI static-header parity for the four families** (#196, TD-0022 D3 follow-up). Both bindings'
  `provider()` dispatch accepted `headers_json` and silently dropped it on the
  `anthropic`/`gemini`/`cohere`/`ollama` branches. That is not an abstract gap: gateway consumers
  (victor) preserve the provider slug while pointing `base_url` at the proxy, so every non-OpenAI
  family in gateway mode lost `x-sandhi-run-id`/`x-sandhi-session` — no run cost tree, no session
  affinity, no error anywhere. Per-call headers (`wire_headers_json`) were never affected. Pinned
  per family by Rust factory-threading wiremock tests and live-local-server tests in both bindings;
  the `TRANSPORT_OWNED_HEADERS` strip (credential/framing names) still guards every
  caller-supplied set, verified end to end. Scope unchanged: cohere/ollama still have no proxy
  ingress dialect — this fixes header transport, not dialect admission.

### Changed

- **Breaking (Rust, `sandhi-providers`)**: `ProviderRuntime::{anthropic, gemini, cohere, ollama}`
  now take a `headers: http::HeaderMap` parameter (mirroring `openai_compat`), and set it on the
  transport config. `transport()` already applied `config.headers` to every adapter — only the
  factories and the FFI seam dropped it. Workspace-internal callers updated mechanically; external
  consumers pass `HeaderMap::new()`.

### Internal

- **InferFlux cache-split regression fixtures** (#195): real captures from a live `inferfluxd`
  (whole prompt cached: fresh input 0, `cache_read_tokens` 50, billable 74) — the proof of
  ADR-0008's "the split lights up automatically" claim, with zero runtime changes.
- **Protocol-pin automation repaired** (#191 → #194): the scheduled job had never succeeded — the
  regex expected a crates.io `version =` pin where the manifest carries a git `tag =` form (and the
  v-prefix asymmetry would have corrupted the pin it bumped), the build step used a cargo feature
  the crate never declared, and the push ran before verification with no git credentials. All
  fixed; the bump script round-trips clean.

## [0.3.0] — 2026-08-31

The connection-defence release. TD-0014 P3 lands the connection-level half of the data-plane
design: a hard cap on concurrent connections, a slowloris deadline that is guaranteed rather
than incidental, and a graceful drain that actually closes hung streams. Alongside it, the
co-design asks from the InferFlux integration (ADR-0008) ship: session identity derived from
standard SDK signals, per-call transport context on the typed seam (TD-0022), upstream
traceparent passthrough, and request-id correlation minted at admission. The `sandhi` operator
CLI now ships in every release archive. Design record: ADR-0008 (InferFlux admission) and
TD-0022 join ADR-0006/0007 + TD-0014…0021.

### Added

- **Connection-level defence** (TD-0014 P3, #181; gaps G03, G19). The proxy now bounds its
  transport surface explicitly: `SANDHI_MAX_CONNECTIONS` (default 1024) sheds concurrent
  connections beyond the cap, `SANDHI_HEADER_READ_TIMEOUT_SECS` (default 30, previously
  whatever hyper's current default happened to be) closes slowloris partial-heads, and the
  per-connection read buffer is bounded at 256 KiB. Served with hyper's HTTP/1 builder
  directly — hyper-util's auto builder sniffs for an h2c preface before arming any timer,
  which exempted silent connections from every timeout (an adversarial-review finding,
  demonstrated as a full-traffic wedge). Cleartext h2c ingress is therefore refused until
  TD-0017 introduces h2 with its own timeouts.
- **`ConnCtx` + trusted-proxy resolution** (#181): `SANDHI_TRUSTED_PROXIES` (CIDR allowlist;
  default empty — trust no one). `X-Forwarded-For` is believed only for connections from
  allowlisted peers, resolved per request; peers are canonicalized so v4-mapped IPv6 shares
  buckets and allowlist entries with their v4 form.
- **A drain that closes** (#181): connection tasks are owned (JoinSet + hyper-util
  GracefulShutdown); at the grace deadline hung streams are aborted instead of lingering as
  detached tasks holding slots, leases, and upstream connections. `serve()` embedders get the
  same protections — the plain path now delegates to the graceful one.
- **Observability for all of it** (#181): `sandhi_connections_open` (gauge) and
  `sandhi_connections_shed_total` (counter) at `/metrics`.
- **Session identity from standard SDK signals** (ADR-0005 D7, #174): a drop-in OpenAI or
  Anthropic SDK client now gets session attribution without sending `x-sandhi-session` —
  explicit header, then OpenAI `user`, then Anthropic `metadata.user_id`, then a stable hash
  of the cacheable prefix.
- **Per-call wire headers on the typed seam** (TD-0022, #177): transport context can be
  attached per call instead of per cached handle, which unblocks step-level cost-tree nodes
  (`x-sandhi-step-id`) for FFI consumers.
- **Request-id correlation** (ADR-0008 D6, #179): request ids are minted at admission (every
  call, not only clients that send `idempotency-key`) and correlated with the upstream.
- **Upstream `traceparent` passthrough** (#175): the transparent plane's header allowlist
  passes an upstream-echoed W3C traceparent, restoring response-to-span linkage (`tracestate`
  stays stripped).
- **Native SentinelPass daemon IPC vault backend** (#176): `SANDHI_VAULT_BACKEND=sentinelpass`
  can speak the daemon protocol natively through the published `sentinelpass-protocol` v0.8.0
  contract crate — read + write support with explicit locked vs not-found errors; deletes stay
  unsupported by design until upstream entry ownership exists. The backend is behind
  `sandhi-store`'s non-default `sentinelpass-ipc` feature with an explicit CLI fallback. The
  missing proxy-level feature forwarding used by release binaries is corrected under Unreleased.
- **InferFlux admitted as OpenAI-compat catalog data** (ADR-0008, #173): the self-hosted
  inference server is reachable through the OpenAI codec — one catalog row plus its
  session-affinity header fact, not a new family — and the decision record ships with it.
- **Design record** (#166): ADR-0006 (layer boundary: Sandhi stays L7, with the G01–G30 gap
  register), ADR-0007 (embeddings not admitted; the prototype branch formally parked), and
  TD-0014…0021 with phase tables written as failing tests.

### Changed

- **`SANDHI_MAX_IN_FLIGHT_AI_REQUESTS` bounds streams, not just handler futures** (TD-0014 P2,
  #169): the admission slot is held for the whole response body — released on completion,
  client disconnect, or drain abort — so simultaneously open model streams are finally capped
  by the knob named after them. Default raised 64 → 128 with the reasoning recorded.
- **`SANDHI_MAX_CONNECTIONS_PER_IP` is opt-in (default off)** (#181): it counts the peer at
  accept time, so behind a load balancer or NAT every connection shares one IP. Set it when
  directly exposed (or after configuring `SANDHI_TRUSTED_PROXIES`); `0` disables.

### Fixed

- **Long generations were silently undercounted** (TD-0014 P1, #167): the 64 KiB sniff budget
  truncated OpenAI Responses' `response.completed` frame — the frame carrying the usage — so
  leases settled on byte estimates. The stream-line ceiling is now sized above real frames on
  both planes, with tests written red first (three of six decoders had no boundary-invariance
  coverage at all; the translation-plane half was itself caught by adversarial review).
- **Hung streams survived the grace deadline** (TD-0014 P3, #181; found by adversarial review
  of #169): fixed by the connection-task ownership above, with an upstream-EOF regression test.
### Security

- The security (cargo-deny advisories) and codegen-drift gates now actually execute on the
  self-hosted runners (#168) — both had never run there and failed on a missing toolchain,
  which is better than the silent skip that preceded it.
- The python-binding job isolates its import on self-hosted runners (#180): a stale
  user-site `sandhi-gateway` could shadow the freshly built wheel and fail only
  catalog-dependent tests.

## [0.2.1] — 2026-08-31

The packaging release. No product code changed: the binary release archives now ship **both**
workspace binaries — the `sandhi-proxy` server and the `sandhi` operator CLI — under unchanged
archive names, so [anvai-labs/homebrew-tap](https://github.com/anvai-labs/homebrew-tap) can
install the operator CLI too.

### Fixed

- **Release archives include the `sandhi` operator CLI** (`bin: sandhi-proxy, sandhi` in the
  archive job). Archives before this release carried only the server binary, which left the
  tap formula unable to install the CLI.
  ([#172](https://github.com/anvai-labs/sandhi/pull/172))

## [0.2.0] — 2026-08-31

The resource-safety release. The proxy's runtime hardening ships — bounded request bodies,
bounded background queues, graceful draining, explicit transport timeouts, and declarative
desired-state configuration — and stream metering gets honest about its bounds: decoding is
bounded and linear on **both** planes (TD-0014 P1), admission slots are now held for the whole
stream body rather than released at first byte (TD-0014 P2), and three silent undercounting
paths are fixed. The default `SANDHI_MAX_IN_FLIGHT_AI_REQUESTS` changes from **64 to 128**, with
the reasoning recorded; operators who pinned the variable are unaffected by the default move.
Design record: [ADR-0006](docs/adr/0006-layer-boundary-and-protocol-scope.md) (layer boundary +
the G01–G30 gap register) and TD-0014…0021.

### Added

- **Declarative desired-state configuration** (#165). `SANDHI_CONFIG` points at a committed
  `sandhi.json`; `GET /admin/config` previews the diff and `POST /admin/config/apply` executes
  it. Additive-only by design — apply never deletes or revokes anything absent from the file —
  and no secrets in the file: credentials and webhook URLs are referenced by *environment
  variable name* (`secret_env`) and resolved at apply time. Ships with
  [`config/sandhi.json`](config/sandhi.json) and `scripts/quickstart.sh`.
- **Bounded background persistence** (#165): the usage sink and the alert `last_fired_at` mirror
  each sit behind fixed-capacity, single-writer queues that drop and count under pressure
  instead of allocating without bound or blocking a request task, with deadline-bounded drain
  on shutdown.
- **`sandhi_streams_open` gauge** (#169): streaming response bodies currently open, exported at
  `/metrics`. TD-0014 D6 — no resource bound ships unobservable.
- **Explicit transport timeout knobs** on the typed runtime and declarative config
  (`timeout_secs`, `stream_idle_timeout_secs`; #165), alongside the existing decorator
  resilience.
- **Design record for the data plane** (#166): ADR-0006 settles the layer-boundary question
  (Sandhi stays L7; breadth at L5/L6/L7, never L3/L4) and carries the **G01–G30 gap register**
  — one owning document per gap — with ADR-0007 (embeddings not admitted; the branch formally
  parked) and TD-0014…0021, each with phase tables written as failing tests.

### Changed

- **`SANDHI_MAX_IN_FLIGHT_AI_REQUESTS` now bounds what its name says** (TD-0014 P2, #169; gap
  G02). The old tower concurrency limit released its slot when the handler future resolved —
  at *first byte* for SSE — so every simultaneously open stream (upstream connection, budget
  lease, task, decoder buffers) ran outside the limit. Admission slots are now held by the
  response **body** via a custom admission layer, released on completion or client disconnect,
  and refused calls hold no slot. **Default 64 → 128**: 64 was calibrated when a slot meant a
  handler future; it now means a minutes-long stream. A refused call's failure mode is
  unchanged (dialect-shaped 429-class error); an unpinned deployment that relied on unbounded
  streams will now shed load at the limit instead of queueing without bound — which is the
  fix, not a regression.
- **Stream decoding is bounded and linear on both planes** (TD-0014 P1, #167; gap G01). The six
  typed streaming decoders shared the raw plane's two pre-TD-0006 defects — an unbounded line
  buffer and a quadratic rescan — so a newline-free upstream stream grew a per-request `Vec`
  without bound. All decoders (and the raw sniffer) now share one `LineSplitter` with an
  amortised-compaction head offset; total work per chunk is linear in bytes, asserted through
  a work counter rather than timing.
- **A hard ceiling on a single stream line**: a line exceeding `MAX_STREAM_LINE_BYTES` (8 MiB)
  with no newline is a last-resort guard — the typed plane errors loudly
  (`ProviderError::Transport`), the raw plane drops the pending line and keeps forwarding
  (#167).
- **Multi-replica topology is refused at startup** rather than silently multiplying limits
  (#165): `SANDHI_REPLICA_COUNT != 1` asserts with the reasoning inline, until a shared ledger
  backend passes the TD-0007 conformance suite.

### Fixed

- **Long generations were silently undercounted on the default transparent plane** (#167).
  The 64 KiB sniff budget truncated OpenAI Responses' `response.completed` SSE frame — the
  frame carrying the usage, which a long generation pushes past 128 KiB — after which nothing
  parsed and the lease settled on a byte estimate. Reproduced and fixed: the raw plane now
  shares the stream-line ceiling and still yields its usage. Any deployment metering long
  generations on `/v1/responses` (and large-frame families generally) was affected.
- **A newline-less upstream stream no longer grows memory without bound or scan quadratically**
  (#167). Reachable on the cross-family translation path; operators can register arbitrary
  `base_url`s through the vault, so upstream bytes are not trusted input.
- **Ollama's NDJSON `done` frame without a trailing newline now yields `Finish`** (#169). The
  trailing remainder was dropped silently; it is now flushed through the same decode path, with
  per-chunk event ordering preserved.
- **Streaming responses no longer escape the stream-line ceiling on the translation plane**
  (#169) — the bound is pinned end-to-end on both the transparent and translation planes, after
  adversarial review demonstrated the original test left the translation twin unpinned.

### Security

- `h2` updated for [RUSTSEC-2026-0258](https://github.com/advisories/GHSA) (#163).
- The `security` (cargo-deny advisories) and `codegen-drift` CI gates actually run on the
  self-hosted runners now — both had never executed there and failed on missing toolchain
  (#168). Owner PRs route to the private runners with an owner-approved gate (#163, #160, #161).

### Housekeeping

- The gap register's open items are resolved against cited code, with factual corrections found
  by an independent fact-check (#166): catalog scope in CLAUDE.md, the G22 node-error parity
  row, and the h2 feature-unification claim (closed: `h2` is not in the non-dev graph).
- Dependency bump: `time` 0.3.55, `async-trait`, `futures-core`, `futures-util` (#159).

## [0.1.6] — 2026-08-05

Maintenance release: placeholder-version hygiene and repo cleanup. No API, wire-contract, or
runtime behavior change — the chat contract minor is unchanged from 0.1.5.

### Changed

- Reset the committed placeholder versions from `0.1.2` to `0.0.0` across the workspace package,
  both bindings, and the internal crate-dependency requirements (#153). Versions are derived from
  the git tag at release (`cargo set-version`), per [RELEASING.md](RELEASING.md); `0.0.0` is the
  documented set-at-release placeholder, so this aligns the code with the docs and stops local/dev
  builds from reporting a misleading `0.1.2`.

### Fixed

- Reconciled `bindings/python/Cargo.lock` with the manifests (the already-declared `tracing`
  dependency) so `--locked` builds stay green (#153).

### Housekeeping

- Ignore the runtime `usage.db` SQLite artifact (`usage.db*`) so it cannot be accidentally
  committed (#154).

## [0.1.5] — 2026-08-02

The observability + meter-trust release: first-party **OTel/OTLP export** of the GenAI semantic
conventions (TD-0011 P3) completes the telemetry story atop a **hardened, drift-defended meter**
(scopes 1–4), per-key rate limiting is enforced (TD-0012), and the **agent-run cost tree** ships
(#149).

### Added

- **The agent-run cost tree is persisted and queryable** (ADR-0005 D7, #149). The proxy had
  stamped `run_id`/`step_id`/`parent_id` on every usage event since D7 landed — and the durable
  store silently dropped them at insert. The three identity columns are now persisted (additive
  migration + `idx_usage_run`; rows written before this release have NULL identity forever — the
  data was never stored, so there is nothing to backfill), and the tree is served three ways:
  `GET /admin/usage/run/{run_id}` (admin-gated `RunCostTreeV1`: per-step own spend + subtree
  rollups, orphan parents surfacing as roots, cycle-safe), `?by=run` on the existing usage
  endpoint, and `sandhi usage --run <run_id>` in the CLI. The fold is defined once in
  `sandhi-core` (`run-cost-tree.v1.schema.json`, contract minor **6**); store SQL only filters,
  pinned by test.
- **Attribution is key-authoritative, fail-loud** (ADR-0004 D4, #149). The usage event has always
  carried the *resolved virtual key's* subject/group; `x-sandhi-subject-id`/`x-sandhi-group-id`
  request headers (never previously read) are now admitted only as a byte-exact echo of the key's
  binding — anything else is a dialect-shaped **403** placed before the rate limit and the
  reservation, so a spoof holds no lease, records no spend, and emits no usage event. The admin
  bearer compare now delegates to `subtle::ConstantTimeEq` (no new lockfile crate).

### Fixed

- **Docs no longer claim rate limits are unenforced** (TD-0012 P2). Six places still said "stored,
  not enforced" after P1 shipped — README (twice), SECURITY.md's out-of-scope list, CLAUDE.md, the
  `sandhi keys share --rate` help, and the `VirtualKey::rate_limit_per_min` field doc. All corrected,
  and each now carries the caveat that matters operationally: the limiter is **per process**, so with
  N replicas the effective limit is N × the configured value. An operator reads that in `--help` at
  the moment they set the limit, not afterwards in a design doc.
- **`rate_limit_per_min` is enforced** (TD-0012 P1). It had been accepted by `sandhi vkeys share`,
  persisted, and returned by the admin API since TD-0003 — and read nowhere in the request path. An
  operator could set a limit, see it echoed back, and be told nothing when it did not apply.

  Enforcement is a per-key **token bucket** (refill `limit/60` per second, capacity `limit`), not a
  per-minute counter — a fixed window admits `2 ×` the limit across a boundary. A throttled request
  is refused **before** the budget reservation, so it consumes no lease, records no spend and emits
  no usage event; the 429 is rendered in the caller's dialect and carries **`Retry-After`**, without
  which a well-behaved SDK retries immediately and turns a throttle into a hot loop. Buckets are
  evicted after 10 idle minutes — an order of magnitude past a full refill, so eviction can never
  grant extra headroom.

  **Single-node semantics:** the limiter is in-memory, so with N replicas the effective limit is
  `N × limit` — the same limitation the enforcement ledger has, and it shares TD-0007's eventual
  shared backend rather than inventing a second story.

- **Metering-correctness hardening (scopes 1–4, #134–#140)** — the meter the observability story
  rests on was made trustworthy. `billable_parts` saturates and a `u64_at` clamp bounds the
  reservation ceiling; the DeepSeek/Anthropic prompt-cache split is read at the source and an
  observable guards `cached > prompt`; `ParsedUsage::apply` is non-destructive so a partial can no
  longer overwrite a final; Cohere stops emitting zero-valued fields. Virtual-key expiry compares
  RFC-3339 instants, not strings. The durable store gained per-connection `busy_timeout` + WAL,
  observable emit-failure counters, and a background lease-reclaim sweep. A Block-capped scope's
  unbounded output is routed through the translation plane instead of passing through
  transparently. The Node budget API is widened u32 → i64. `hash_secret` is documented as a
  high-entropy index and the dashboard warns on its exposure. #141 aligns the decision log with
  what shipped.

### Added

- **Operator guidance for telemetry** (TD-0011 P4) — README gains an "Operating it" section: log
  filtering via `SANDHI_LOG`, a Prometheus scrape config including the admin bearer the endpoint
  requires, and the four alerts worth having (capacity leaking via settle failures, enforcement
  silently off via fail-open admissions, callers being refused, and upstream latency degrading).
  Each expression was checked against a series the code actually emits, rather than written from
  memory.

- **Release verification** — `scripts/verify-release.py` plus a `verify` job that runs after the
  publish steps and checks each **registry** for the tag's version rather than trusting job status.
  The publish steps `exit 0` when their credential is absent, so a job can report success while
  shipping nothing; that is intentional for an unconfigured target (npm, pending a Node client) but
  the same guard would hide a broken publish. Expectation is derived from which secrets are
  configured, so an intentional skip is *reported* rather than silently passing. Two failure modes
  it exists to prevent, both of which already produced wrong conclusions: crates.io rejects requests
  without a `User-Agent` and returns an error that reads like "not published", and PyPI's JSON API
  lags an upload by up to a minute — so the script sends a UA and retries before reporting absence.

- **`GET /metrics`** (TD-0011 P2) — Prometheus text exposition for the gateway's own behaviour:
  calls by provider/model/dialect/**plane**/outcome, neutral token counters per kind (including the
  settled `billable` quantity), duration and TTFT histograms with buckets chosen for model calls,
  and enforcement counters for denials, fail-open admissions, lease reclaims and durable-settle
  failures. Gated exactly like the dashboard (ADR-0004 D4) — admin bearer when a token is
  configured — because traffic shape and model mix are commercially interesting.

  Two deliberate properties: the label set is a **type**, so an unbounded dimension
  (`subject_id`, `session_id`, a `vk:*` budget scope) is *unrepresentable* rather than merely
  discouraged; and the `billable` counter is handed the same quantity the ledger settled rather
  than recomputed, so a dashboard cannot disagree with a charge. The registry is hand-rolled — a
  few atomics and a text formatter — adding **no new dependency**.
- **First-party telemetry** (TD-0011 P1) — `sandhi-core`, `-providers` and `-store` now emit through
  the `tracing` facade and install **no** subscriber; the `sandhi-proxy` binary installs one
  (stderr, filtered by `SANDHI_LOG` / `RUST_LOG`). A host that links the libraries in-process
  captures Sandhi's events in its own logging with no Sandhi-side configuration and no second
  runtime, which is what the boundary is for — a compile-time test asserts the libraries cannot
  depend on `tracing-subscriber`, so a future patch cannot hijack a host's logging.

  The events are chosen for what no sidecar could compute: **plane selection**
  (transparent vs translation — the ADR-0004 adoption signal), **reservation denials**,
  **fail-open admissions** (a `Warn`-policy admit during a ledger outage previously looked like
  ordinary traffic), **lease reclaims** (the crash-recovery signal), and **durable-settle
  failures** (which leave capacity reserved until the lease expires).

  Telemetry deliberately does **not** repeat caller attribution: per-subject accounting has a
  bounded home in the usage aggregate, and a test asserts the request path logs no virtual key,
  no upstream credential, and no `subject_id`/`session_id`/`virtual_key_id`.

- **OTLP export of `gen_ai.*` spans + metrics** (TD-0011 P3, #143) — a default-off `otel-otlp`
  cargo feature pushes the OpenTelemetry GenAI semantic conventions to a collector over OTLP/HTTP
  (opentelemetry 0.32): one `gen_ai` operation span per chat call (input / output /
  cache-creation / cache-read / reasoning tokens, provider, model, **finish reason**) plus the
  `gen_ai.client.token.usage`, `gen_ai.client.operation.duration`, and
  `gen_ai.server.time_to_first_token` metrics. It layers beside `/metrics` (both can run at once).
  Only the proxy binary takes the OpenTelemetry deps — the D1 compile-time guard now forbids them
  in the library crates, and a CI guard asserts the default build's `cargo tree` stays free of
  them.

  The attribution boundary is **stricter than `/metrics`**: exported spans and metrics never carry
  `subject_id`/`group_id`/`session_id`/`virtual_key_id`/`request_id` (OTLP sends them off-process,
  past the trust boundary), and never a cost. The `gen_ai` span is built directly via the OTel
  Tracer API through a closed attribute allowlist — the `tracing_opentelemetry` bridge is
  deliberately **not** installed, since it would bridge the proxy's `tracing::` events (which carry
  `scope` = `vk:<id>`) into exported spans. A red test drives a request carrying the full
  attribution set through the dispatch→finalize chokepoint and asserts none of it leaks. #144 adds
  the operator guidance + a collector config; #145 adds `gen_ai.response.finish_reasons`.

- **Live parser-conformance harness** (#142) — `#[ignore]`d, env-gated tests that make one real
  call per provider and run the result through the *shipped* parser, asserting the counts are
  sane. The drift detector: it surfaces a provider renaming or moving a usage field before users
  see wrong bills — the complement to the captured-corpus mock tests, which pin known shapes but
  cannot detect drift.

## [0.1.4] — 2026-07-26

The adoption release: all three major vendor SDKs now work against the proxy **unmodified**, proven in CI by driving the vendors' own clients (TD-0010), and the usage aggregate becomes a versioned contract type shared by the proxy, the store and both bindings (TD-0009).

### Added

- **Model discovery per dialect** (TD-0010 D3) — `GET /v1/models` in OpenAI *and* Anthropic
  shape (the credential presentation identifies the client, since both SDKs use that path) and
  `GET /v1beta/models` for Gemini. The listing is the key's **permitted** models: the upstream
  catalog intersected with the virtual key's allowlist, so a scoped key discovers exactly what it
  may call instead of meeting a 403 at call time. Discovery is authenticated, because it reveals
  which models a credential can use. `.models.list()` now works unmodified on all three SDKs
  (LangChain, LiteLLM health checks and most chat UIs call it before anything else).
- **Cross-family Gemini translation** (TD-0010 D4b) — a Gemini client may now resolve to *any*
  upstream. D4a admitted Gemini on the transparent plane only and refused cross-family with a 501,
  because its decode was accounting-grade and re-encoding from it would silently drop tools, inline
  media and safety settings. The decode is now faithful — the mirror of the adapter's request
  encoder — and responses are rendered back in Gemini's shape (`candidates[]`, `usageMetadata`,
  `functionCall.args` as an object rather than the OpenAI-family JSON string), so a `google-genai`
  client talking to an OpenAI upstream never learns the difference. Gemini fields with no neutral
  equivalent (`safetySettings`, `cachedContent`, `responseSchema`, `topP`) are preserved in
  `extensions` instead of being dropped.
  - **Known limitation:** a *streamed* tool call is not rendered in Gemini's shape. Gemini has no
    partial-function-call frame — it sends one complete `functionCall` part — while the canonical
    stream reports start / argument-deltas / end. Emitting those as text would corrupt the client's
    parse, so nothing is emitted; non-streaming tool calls translate fully.
- **Gemini ingress dialect** (TD-0010 D4a) — `POST /v1beta/models/{model}:generateContent` and
  `:streamGenerateContent`, authenticated with the `x-goog-api-key` header. A `google-genai`
  client now points its `base_url` at Sandhi unmodified. Gemini is the first dialect whose model
  and streaming choice live in the **path** rather than the body, which reaches the model
  allowlist, the reservation, and the upstream URL.
  - Admitted on the **transparent plane only**: a Gemini client must resolve to a Gemini upstream,
    where the body is forwarded byte-for-byte and metered in flight. Cross-family is **refused**
    (501, Google's error shape) rather than translated from an accounting-grade decode that would
    silently drop tools, inline media and safety settings (D4b will lift this).
  - The documented `?key=` query form is **not** accepted — it would put a live virtual key into
    URLs, access logs and crash reports. Stated as a gap in the README matrix instead.
  - `SANDHI_GEMINI_KEY` / `SANDHI_GEMINI_BASE` register a Gemini upstream.

- **SDK-conformance suite** (TD-0010 D5) — `tests/sdk-conformance/` starts the real `sandhi-proxy`
  binary against a mock upstream and drives it with the **vendors' own clients**
  (`openai-python`, `anthropic-python`), asserting that pointing `base_url` at Sandhi with a
  virtual key needs no other client change. It also asserts the virtual key never reaches the
  provider and that the real upstream credential is substituted server-side. Every other test in
  this repo hand-rolls the request, which is how an Anthropic ingress that no stock SDK could
  authenticate against shipped unnoticed; this suite is verified to catch that defect by reverting
  the fix and watching it fail. Gated in CI as a required check, and the README's compatibility
  matrix is now backed by it.
- **`include_native_response` request gate** — opt out of native-body emission per request
  (G8, additive within v1). ([#90](https://github.com/anvai-labs/sandhi/pull/90))
- **Upstream request ids from more vendors** — Moonshot's `Msh-Request-Id` with a `cf-ray`
  fallback, then generalised so the request-id header is a **spec transport fact** rather than a
  vendor branch in shared code. ([#91](https://github.com/anvai-labs/sandhi/pull/91),
  [#92](https://github.com/anvai-labs/sandhi/pull/92))
- **`SANDHI_ANTHROPIC_BASE`** — base-URL override for the Anthropic upstream, symmetric with the
  long-standing `SANDHI_OPENAI_BASE`. Without it the Anthropic upstream could only ever be the
  public API: no Anthropic-compatible gateway, no local mock, and no way to test that path.


- **In-process usage snapshots on both bindings** (TD-0009 P2) — `Gateway.usage_snapshot_json()`
  (Python) / `Gateway.usageSnapshotJson()` (Node) fold the events the gateway recorded into
  `UsageAggregateV1` rows for one attribution dimension (`subject`/`user`, `group`, `provider`,
  `model`, `key`/`virtual_key`, `session`, `total`), closing the gap where the in-process path —
  the one Victor uses — had no aggregation surface at all. The fold is `sandhi-core`'s, the same
  one the proxy, the CLI and the dashboard read, so the two shapes cannot disagree; no binding
  links `sandhi-store`, so the wheels stay SQLite-free. An optional `cap` bounds distinct keys
  before the rest fold into `"(overflow)"` (default 1024) — per-key detail is lost, the sum never
  is. Python and Node assert byte-identical snapshots against one shared corpus
  (`bindings/fixtures/usage-snapshot-parity.json`), so parity fails in CI rather than in review.

### Fixed

- **Client-facing failures are rendered in the caller's dialect** (TD-0010 D2, completed). Beyond
  the auth paths below, a missing upstream registration and both transparent-plane failures
  returned a bare `{"error": "<string>"}` on vendor routes — unparseable by the SDK that made the
  call, which defeats its own error handling. All client-facing paths now use the dialect
  renderer. Sandhi's **operator** API (`/admin/*`, `/catalog/models`, `/dashboard/api/*`) keeps
  its flat envelope on purpose: it is consumed by the `sandhi` CLI, not by a vendor SDK, and has
  no client dialect to render.
- **Auth failures are rendered in the caller's dialect** (TD-0010 D2, auth slice). A missing,
  expired or unknown virtual key returned a flat `{"error": "<string>"}` that two of the three
  SDKs cannot parse, and its text told every client to send `Authorization: Bearer` — advice that
  is wrong for Anthropic (`x-api-key`) and Gemini (`x-goog-api-key`). The 401 now uses each
  dialect's envelope and names that vendor's own scheme.


- **The Anthropic SDK works unmodified against `/v1/messages`** (TD-0010 D1). The proxy read the
  client's virtual key from exactly one place — `Authorization: Bearer` — while the official
  Anthropic SDK authenticates with `x-api-key`, so `anthropic.Anthropic(base_url=…,
  api_key="vk_…")` got a **401** and the drop-in promise held only for OpenAI clients. Credential
  extraction now belongs to the **ingress dialect**, which owns the whole client-facing contract
  rather than just the body schema: `/v1/messages` accepts `x-api-key` (preferred) **and**
  `Authorization: Bearer`; `/v1/chat/completions` and `/v1/responses` stay Bearer-only, so no
  cross-vendor auth scheme is invented. Existing Bearer clients are unaffected, and missing or
  malformed credentials still fail closed with a 401.

## [0.1.3] — 2026-07-24

The enforcement release: budget enforcement moves off the volatile in-memory
ledger onto a **durable lease ledger** (crash-safe, calendar-windowed), and the
proxy gains a **transparent-metering plane** that forwards same-family traffic
byte-for-byte instead of re-encoding it.

> Tagged from `main` after the `develop → main` promotion PR merges.

### Added — enforcement (ADR-0005)

- **Lease-based enforcement ledger** — the trait plus an in-memory
  implementation: reserve a conservative *ceiling*, settle by lease id.
  ([#54](https://github.com/anvai-labs/sandhi/pull/54))
- **Enforcement integration in the proxy** — ceiling reservation, `billable()`
  settle, partial-on-disconnect, and identity (D1/D4/D7).
  ([#57](https://github.com/anvai-labs/sandhi/pull/57))
- **Durable SQLite enforcement ledger** — spend, caps, and in-flight leases
  survive a restart; dangling leases are reclaimed (D2/D5, Phase 3).
  ([#58](https://github.com/anvai-labs/sandhi/pull/58))
- **Ledger windows + policy + windowed spend** — spend measured over
  calendar-aligned daily/monthly/total windows, block/warn policy, and per-tier
  fail-open/closed on a backend error (D5/D6).
  ([#62](https://github.com/anvai-labs/sandhi/pull/62))

### Added — data plane (ADR-0004 / TD-0006)

- **Data-plane raw forwarder** — `RawForwarder`, bounded `metered_passthrough`
  (O(1) memory), and a `ProviderFamily` accessor.
  ([#56](https://github.com/anvai-labs/sandhi/pull/56))
- **Same-family `RawForwarder` on `ProviderHandle`** and a public metered
  raw-forward entry point (TD-0006 enablers).
  ([#59](https://github.com/anvai-labs/sandhi/pull/59),
  [#60](https://github.com/anvai-labs/sandhi/pull/60))
- **Transparent-metering plane** — same-family byte passthrough in the proxy,
  metered without re-encoding (ADR-0004 D1).
  ([#61](https://github.com/anvai-labs/sandhi/pull/61))

### Added — metering

- **Latency + reasoning-token fields on `UsageEvent`** — `duration_ms`,
  `time_to_first_token_ms`, and `reasoning_tokens`, measured at the adapter
  boundary by `MeteredProvider` (TTFT on the first delivered stream item,
  duration at the Drop-guarded emit). Reasoning tokens are parsed where a
  provider reports them separately (OpenAI Chat + Responses
  `*_tokens_details.reasoning_tokens`, Gemini `thoughtsTokenCount`); Anthropic
  folds thinking into `output_tokens`, matching the `billable()` folding
  invariant. **Additive within wire-contract v1** — the fields are optional and
  skipped when absent, so existing consumers stay byte-identical; `sandhi-store`
  migrates with an idempotent `ALTER`.
  ([#68](https://github.com/anvai-labs/sandhi/pull/68))

### Added — catalog

- **Seed compat vendor lineups + Node catalog parity** (TD-0004).
  ([#49](https://github.com/anvai-labs/sandhi/pull/49))

### Added — project & community

- **CHANGELOG.md** (Keep a Changelog), **SECURITY.md** (private reporting via
  GitHub Security Advisories), **CODE_OF_CONDUCT.md** (Contributor Covenant
  2.1), GitHub issue templates, and a pull-request template.

### Changed

- **Neutral identity + one `billable()`** — contract-level identity and a single
  cache-inclusive billable primitive that budgets meter on, plus security
  quick-wins. **Wire-affecting:** the `usage-event.v1` and `chat-request.v1`
  schema digests changed (ADR-0005 D4/D7, ADR-0004 D4). The later
  `usage-event.v1` additions in [#68](https://github.com/anvai-labs/sandhi/pull/68)
  are optional-and-skipped, so they are **not** breaking.
  ([#55](https://github.com/anvai-labs/sandhi/pull/55))
- **Enforcement repointed onto the durable lease ledger** — `ProxyLedger` is
  durable and crash-safe when `SANDHI_STORE` is set, volatile in-memory
  otherwise (ADR-0005 step 2).
  ([#63](https://github.com/anvai-labs/sandhi/pull/63))

### Documentation

- **ADR-0005** — pressure-tested enforcement-correctness design (lease ledger,
  reserve-ceiling → settle-`billable`, calendar windows, dangling-lease reclaim,
  per-tier fail-open/closed).
  ([#52](https://github.com/anvai-labs/sandhi/pull/52))
- **TD-0007** — enforcement-ledger backends: contract, conformance suite, and
  backend choice. ([#64](https://github.com/anvai-labs/sandhi/pull/64))
- TD-0004 B–D converged with TD-0005/TD-0006 into one execution plan, then
  stitched to the ADR-0005 corrections; ADR-0004/TD-0005/README/CLAUDE.md
  reconciled with TD-0003 P2+P4 landed.
  ([#50](https://github.com/anvai-labs/sandhi/pull/50),
  [#51](https://github.com/anvai-labs/sandhi/pull/51),
  [#53](https://github.com/anvai-labs/sandhi/pull/53))

### Known limitations

- Per-minute **rate limits** are stored but **not enforced**; enforcement is
  **proxy-only** (the in-process bindings do not enforce).
- No shared/HA (Redis) ledger backend yet — a single-node SQLite ledger only.
- Ingress dialects are `/v1/chat/completions`, `/v1/messages`, and
  `/v1/responses`; there is no Gemini or Cohere ingress dialect.
- The dashboard read endpoints are **unauthed by design** (masked values only,
  self-hosted trust).

### Also in this release (documented after the tag was cut)

These landed before `v0.1.3` was tagged but were still filed under `[Unreleased]` at the time; recorded here so the release notes match what shipped.

### Added

- **Contract governance guards** (TD-0008 A) — `chat_contract_version()` exported from both
  bindings, a `stream_event_variant_tag()` exhaustive match so adding a `ChatStreamEventV1`
  variant fails compilation until a consumer decision is recorded, a census test cross-checking
  the tag list against the checked-in schema, and a test pinning the chat/usage version equality
  that consumer handshakes rely on. ([#73](https://github.com/anvai-labs/sandhi/pull/73))
- **Upstream request id on provider errors** — `ProviderErrorV1.request_id` was permanently
  `None`, dropping the identifier provider escalations are keyed on. It is now extracted from
  `x-request-id` / `request-id` / `anthropic-request-id` and appended to `Display`, so existing
  consumer logs quote it with no consumer change.
  ([#75](https://github.com/anvai-labs/sandhi/pull/75))
- **`SandhiProviderError` for Node** — Node consumers had to string-sniff `Error` messages to tell
  a provider error from a binding failure (the gap #69 closed for Python). The shim now raises a
  typed class carrying the parsed `ProviderErrorV1` at both provider-error surfaces, while
  binding-internal errors pass through untouched. Shim re-exports resynced with the addon.
  ([#76](https://github.com/anvai-labs/sandhi/pull/76))


- **`sandhi_core::billable_parts()`** — the single D4 formula over raw components, shared by
  `billable()`, `UsageEvent::billable_tokens()`, and the store's SQL.
- **Aggregates expose the full split.** `Bucket` gains `cache_creation_tokens`,
  `reasoning_tokens`, and an exact `billable_tokens`, surfaced in the dashboard table and
  `sandhi usage`. The SQL sums the D4 quantity **per row** — the reasoning fold is a per-call
  decision, so summing the columns first and folding afterwards gives a different, wrong answer;
  a conformance test pins the SQL against the Rust formula and asserts the naive form differs.

### Fixed

- **One billable definition everywhere.** ADR-0005 D4 defines the billable quantity as fresh
  input + the cache split + output (+ unfolded reasoning), and the proxy settled on it — but two
  other paths still used a narrower `tokens_in + tokens_out`, so the same call was counted
  differently depending on who asked:
  - the **in-process bindings** recorded the narrow number into the budget ledger, under-counting
    every cache read (a call with 40 fresh-input / 60 cache-read / 20 output recorded 60 while
    the proxy charged 120 — **2× under-count** on cache-heavy traffic);
  - the **dashboard and `sandhi usage`** ranked and displayed the narrow number, so an operator
    reconciling against a cap saw less than the ledger had actually charged.

  `UsageEvent::billable_tokens()` now returns the D4 quantity, and both it and `billable()`
  route through one shared `billable_parts()` so they cannot drift.

  > **Behaviour change:** in-process spend recorded via the Python/Node `Gateway` increases for
  > any call with cache reads/writes or separately-reported reasoning tokens. Budgets tightened
  > accordingly — a cap that was silently admitting more than it should now enforces as written.
  > Proxy enforcement is unchanged; it was already correct.

### Security

- **Dashboard reads are gated by default** (ADR-0004 D4). When an admin token is configured,
  `/dashboard` and `/dashboard/api/*` now require the admin bearer; `SANDHI_DASHBOARD_PUBLIC=1`
  restores the previous open, masked-only behaviour, and endpoints stay open when no admin token
  exists (there is no credential to present).
  ([#77](https://github.com/anvai-labs/sandhi/pull/77))
- **Client-facing provider errors are redacted by default** — code, HTTP status, request id, and a
  canonical short message. An upstream body can echo prompt fragments or infrastructure detail, so
  it is no longer returned to the client unless `SANDHI_ERROR_DETAIL=full` opts a single-tenant
  deployment in. Server-side logs always carry the full error.
  ([#77](https://github.com/anvai-labs/sandhi/pull/77))

## [0.1.2] — 2026-07-23

The operator release: keys, budgets, and attribution become operable from a CLI,
an admin API, and a dashboard.

### Added

- **Typed provider runtime** — `ProviderRuntime` / `ProviderHandle` normalize the
  neutral `ChatRequestV1` through per-family codecs (TD-0002).
  ([#38](https://github.com/anvai-labs/sandhi/pull/38))
- **`/v1/responses` ingress** over the canonical `ChatRequestV1`.
  ([#39](https://github.com/anvai-labs/sandhi/pull/39))
- **Gemini OAuth/ADC** bearer auth scheme.
  ([#40](https://github.com/anvai-labs/sandhi/pull/40))
- **Operator P1** — credential vault, virtual keys, admin API, and the `sandhi`
  CLI (TD-0003). ([#42](https://github.com/anvai-labs/sandhi/pull/42))
- **Operator P2** — budget windows, warn policy, reservation, and alerts.
  ([#46](https://github.com/anvai-labs/sandhi/pull/46))
- **Operator P4** — dashboard (keys / budgets / attribution / alerts) and
  **model-allowlist enforcement** (`vk.permits_model` in the request path).
  ([#47](https://github.com/anvai-labs/sandhi/pull/47))
- **Catalog TD-0004 Phase A** — curated model data + discovery surface.
  ([#44](https://github.com/anvai-labs/sandhi/pull/44))

### Fixed

- **`crates publish`** — `allow-dirty` (`set-version` dirties the tree) and
  dispatchable crates re-publish.
  ([#37](https://github.com/anvai-labs/sandhi/pull/37))

### Documentation

- **TD-0003** operator-surface spec (keys, virtual keys, budgets, attribution)
  and **TD-0004** catalog + unified governance dual-mode core; ADR/TD/README
  reconciled with code reality, adding the two-plane and declarative-policy
  designs. ([#41](https://github.com/anvai-labs/sandhi/pull/41),
  [#43](https://github.com/anvai-labs/sandhi/pull/43),
  [#45](https://github.com/anvai-labs/sandhi/pull/45))

## [0.1.1] — 2026-07-21

The decorator + QA release: metering and resilience become composable decorators
over any `Provider`, and the usage parsers gain a fixture-backed test corpus.

### Added

- **`MeteredProvider` decorator** — metering with Drop-guarded stream metering;
  the caller still assembles the `UsageEvent` (adapters never fabricate
  attribution). ([#35](https://github.com/anvai-labs/sandhi/pull/35))
- **Per-call timeouts** — `Timeout` taxonomy, `TimeoutConfig`, and idle policing
  in the resilience decorator.
  ([#31](https://github.com/anvai-labs/sandhi/pull/31))
- **Binding transport parity** — async `complete()` and `stream()` for Python and
  Node, plus the host-language provider escape hatches (`register_provider` /
  `registerProvider`) (ADR-0047 D10 steps 3a–3d).
- **TD-0001 QA corpus** — Anthropic usage-extraction fixtures, an
  OpenAI/Gemini/Cohere/Ollama usage corpus, a differential test oracle, and the
  `typify` narrow-model pilot.
  ([#18](https://github.com/anvai-labs/sandhi/pull/18),
  [#19](https://github.com/anvai-labs/sandhi/pull/19),
  [#20](https://github.com/anvai-labs/sandhi/pull/20),
  [#21](https://github.com/anvai-labs/sandhi/pull/21))
- **Binding FFI-glue coverage** — `scripts/coverage-bindings.sh` gates
  `bindings/*/src/lib.rs` at ≥85% lines (Python + Node).
- **Path-filtered CI** — docs-only changes skip the compile/coverage/binding
  jobs. ([#17](https://github.com/anvai-labs/sandhi/pull/17))

### Changed

- **Proxy metering via `MeteredProvider`** — the proxy adopts the decorator
  stack; the Python transport gains resilience.
  ([#33](https://github.com/anvai-labs/sandhi/pull/33))

### Fixed

- **Release pipeline** — pre-create the GitHub Release before uploading binaries
  (fixes "release not found").
  ([#12](https://github.com/anvai-labs/sandhi/pull/12))
- **Binding coverage** — requires a pyo3-compatible venv (guard + `COV_PYTHON`),
  builds with `maturin build` + `pip install`, and the binding jobs now trigger
  on a coverage-script change (paths-filter gap).

### Documentation

- **ADR-0002** — `sandhi-providers` scope + modality-admission discipline (the
  ≥2-consumer bar applies to *new* modalities, not chat adoption).
- **ADR-0003** — provider-adapter authoring + codegen, with the TD-0001 QA
  tracker. ([#16](https://github.com/anvai-labs/sandhi/pull/16))

## [0.1.0] — 2026-07-19

The first published release: the metering core, live provider transport, the
inline reverse-proxy, the durable store, and both language bindings.

### Added

- **`sandhi-core` metering engine** — usage accounting with the prompt-cache
  split, the `UsageEvent` wire type + `Sink`, virtual-key resolution, and
  budget/rate-limit types. Attribution (`subject_id` / `group_id` /
  `session_id`) rides outside the cached prompt.
- **Live HTTP transport** — OpenAI-compatible and Anthropic adapters with
  streaming SSE pass-through.
- **Resilience decorator** — retry + circuit breaker wrapping any `Provider`.
  ([#2](https://github.com/anvai-labs/sandhi/pull/2))
- **Gemini / Cohere / Ollama adapters** — plus the `FnProvider` escape hatch and
  more usage parsers. ([#6](https://github.com/anvai-labs/sandhi/pull/6))
- **`sandhi-proxy`** — the inline reverse-proxy gate: virtual keys, budgets,
  metering, and streaming pass-through.
- **`sandhi-store`** — durable SQLite sink plus the self-hosted usage
  **dashboard** at `/dashboard`.
  ([#8](https://github.com/anvai-labs/sandhi/pull/8))
- **Python in-process middleware** (`sandhi_gateway`) — the usage parsers moved
  into `sandhi-core` (they are metering primitives, not transport).
  ([#1](https://github.com/anvai-labs/sandhi/pull/1))
- **Node napi binding** (`@anvai-labs/sandhi`).
  ([#3](https://github.com/anvai-labs/sandhi/pull/3))
- **Host escape hatch** — `register_parser` callback (Python) + `meter_tokens`
  (both). ([#7](https://github.com/anvai-labs/sandhi/pull/7))
- **Unified tag-driven release pipeline** — binaries + PyPI + crates.io + npm.
  ([#4](https://github.com/anvai-labs/sandhi/pull/4))
- **CI gates** — a ≥75% line-coverage gate (`cargo-llvm-cov`) folded into
  `CI Success`, the no-attribution commit hooks, and `CODEOWNERS`.

### Changed

- **Python wheels target CPython 3.11+** (`abi3-py311`); EOL 3.9/3.10 dropped.
  ([#9](https://github.com/anvai-labs/sandhi/pull/9),
  [#10](https://github.com/anvai-labs/sandhi/pull/10))

[Unreleased]: https://github.com/anvai-labs/sandhi/compare/v0.20.0...HEAD
[0.21.0]: https://github.com/anvai-labs/sandhi/compare/v0.20.0...v0.21.0
[0.20.0]: https://github.com/anvai-labs/sandhi/compare/v0.19.0...v0.20.0
[0.19.0]: https://github.com/anvai-labs/sandhi/compare/v0.18.0...v0.19.0
[0.18.0]: https://github.com/anvai-labs/sandhi/compare/v0.17.1...v0.18.0
[0.17.1]: https://github.com/anvai-labs/sandhi/compare/v0.17.0...v0.17.1
[0.17.0]: https://github.com/anvai-labs/sandhi/compare/v0.16.2...v0.17.0
[0.16.2]: https://github.com/anvai-labs/sandhi/compare/v0.16.1...v0.16.2
[0.16.1]: https://github.com/anvai-labs/sandhi/compare/v0.16.0...v0.16.1
[0.16.0]: https://github.com/anvai-labs/sandhi/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/anvai-labs/sandhi/compare/v0.14.1...v0.15.0
[0.14.1]: https://github.com/anvai-labs/sandhi/compare/v0.14.0...v0.14.1
[0.14.0]: https://github.com/anvai-labs/sandhi/compare/v0.13.0...v0.14.0
[0.13.0]: https://github.com/anvai-labs/sandhi/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/anvai-labs/sandhi/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/anvai-labs/sandhi/compare/v0.10.1...v0.11.0
[0.10.1]: https://github.com/anvai-labs/sandhi/compare/v0.10.0...v0.10.1
[0.10.0]: https://github.com/anvai-labs/sandhi/compare/v0.9.1...v0.10.0
[0.9.1]: https://github.com/anvai-labs/sandhi/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/anvai-labs/sandhi/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/anvai-labs/sandhi/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/anvai-labs/sandhi/compare/v0.6.1...v0.7.0
[0.6.1]: https://github.com/anvai-labs/sandhi/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/anvai-labs/sandhi/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/anvai-labs/sandhi/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/anvai-labs/sandhi/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/anvai-labs/sandhi/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/anvai-labs/sandhi/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/anvai-labs/sandhi/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/anvai-labs/sandhi/compare/v0.1.6...v0.2.0
[0.1.4]: https://github.com/anvai-labs/sandhi/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/anvai-labs/sandhi/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/anvai-labs/sandhi/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/anvai-labs/sandhi/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/anvai-labs/sandhi/releases/tag/v0.1.0
