# Controlled slow commit: accounting waits on the released server

*Request identifiers are aliases; recorded measurements are unchanged.*

## Public CI occurrence without diagnostics

The `main` push `b96c4ce`, the 0.28.2 catalogue-only promotion, failed the
[first attempt](https://github.com/anvai-labs/sandhi/actions/runs/51407473515/job/158842693113)
of its SDK conformance job: 1 failed, 861 passed, 3 skipped. The Rust test
`real_sdk_inline_images_ollama` received 502 `accounting unresolved; upstream
may have completed; do not automatically retry` in
`ollama/gemini_generate_content/false`, the seventh of eight cells, after six
passed. The second attempt and both `develop` runs of the same proxy source
passed.

The job log holds no `tracked accounting wait unresolved` record.
`inline_image_sdk` starts its gateway in-process and installed no tracing
subscriber, so the transition and ledger stage were dropped. This increment
gives that gateway, five other tracked gateways (`gateway_peer`,
`qualified_buffered_fidelity`, `reference_ownership`, `routing`,
`cache_read_availability`) and the shared
file-backed test fixture the warning subscriber that parts of `proxy` and
`qualified_typed_streams` already had. Every gateway built on that fixture keeps
the diagnostics too: `text_endpoints`, the operator-API, terminal-stream and
subscription tests among them. The occurrence is therefore
assigned no cause. It matches the client-visible shape of the
[public admission failure](public-ci-admission-timeout-2026-11-12.md) and
remains open alongside it.

## Controlled reproduction

To learn whether slow durable commits alone produce that client-visible
failure, the released Linux server ran as downloaded, not rebuilt:
`sandhi-proxy 0.28.1`, asset `sandhi-proxy-v0.28.1-x86_64-unknown-linux-gnu.tar.gz`,
sha256 `018a811b22c57b284f157083377a3bd2b7134c77476de75eabead346d56241ba`.

- Shared starter on a loopback listener, one OpenAI-compatible stand-in
  upstream on loopback, a fresh store per run and an idle machine inside a
  loopback-only network namespace.
- The shipped standalone configuration: 64 retained owners, 2 s accounting
  wait, 120 s transport deadline.
- An `LD_PRELOAD` shim that sleeps before each `fsync`, the sync the bundled
  SQLite issues, from the 52nd call on. Startup had issued 51.
- One non-streaming `chat/completions` request per run; SIGTERM afterwards.

| Sync held for | HTTP | Wall time | Timed-out wait |
| --- | --- | --- | --- |
| not delayed | 200 | 0.03–0.08 s | none |
| 0.8 s | 200 | 3.24 s | none |
| 1.1 s | 502 | 4.22 s | `terminal_settlement`, `ledger_stage=settle_receipt_call` |
| 1.2 s | 502 | 4.42 s | `terminal_settlement`, `ledger_stage=settle_receipt_call` |
| 2.5 s | 502 | 2.00 s | `admission`, `ledger_stage=reserve_call`, `store_admission_stage=commit` |

Each timed-out record has the shape of the earlier spontaneous reports: the
worker started within 0.2 ms, `ledger_calls=1`, `ledger_busy_returns=0`,
`ledger_backoff_us=0`, `job_stage=running` and `readiness=pending` when the
2 s wait expired. Both failing delays were repeated with the same transition
and stage; the stand-in upstream counted one call at 1.1 s and none at 2.5 s.
The [artifact](artifacts/controlled-slow-commit-2026-12-23.json)
retains the records, sync timelines, call counts and store joins.

## What it shows

- One request made four sequential durable commits before delivery:
  reservation, dispatch authorization, terminal observation and settlement
  receipt. Each was a single sync here.
- The terminal-settlement wait covers two of them. It expires once one sync
  exceeds about half the accounting wait, while admission and authorization
  each tolerate a sync as long as the whole wait. The documented table gives
  every wait the same 2 seconds.
- After the 1.1 s run the client held a non-retryable 502 while the store
  held one terminal observation and one receipt for 11 tokens, with both
  reservations settled. The budget was charged for an answer the client did
  not receive. The model had been called once.
- After the 2.5 s run admission failed before dispatch: one execution intent,
  no terminal observation, no receipt and both reservations settled.
- With the same shim on the changed test binary, the first cell failed and its
  output carried the `admission` / `reserve_call` / `commit` record before the
  client's 502.

## Operator setting

The standalone server now reads `SANDHI_ACCOUNTING_WAIT_MS`, a whole number of
milliseconds from 1 to 30,000 written with digits only, before any store opens;
the default stays 2 s and any other supplied value refuses startup. The server
prints the effective wait when it differs from the default. On storage that
commits this slowly an operator raises the wait instead of losing answered
requests. The default, the failure rule, retries, liability and delivery are
unchanged, and the waits that derive from it grow as documented in
[buffered accounting](../operator/buffered-accounting.md). Embedders already
pass their own wait to `Config::new`.

## Limits

The shim delays a syscall. It is not a measurement of a slow disk and gives no
rate for how often real storage stalls this long. It reproduces a failure
shape, not the cause of any spontaneous occurrence: thread descheduling or
another connection's SQLite writer lock can produce the same fields. The
standalone server shares one file between the enforcement ledger, usage
history and operator tables; the in-process CI gateway has only the ledger.
The 2026-11-12 occurrences and this CI occurrence remain unexplained. A
failure of a capturing gateway is the evidence that can close them.

No default deadline, retry, liability release or delivery rule changed. The
test capture alters no assertion or accounting step.
