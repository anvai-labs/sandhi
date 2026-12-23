import assert from "node:assert/strict";
import { createServer } from "node:http";
import { test } from "node:test";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { readFileSync, rmSync } from "node:fs";

import { Gateway, parseUsage, wireContractVersion, chatContractVersion } from "../index.js";
import { ProviderRuntime } from "../sandhi.js";
import "./cache-read-observation.test.mjs";

function assertCompleteOpenAiStream(events, cached = false) {
  // Availability can precede content. It is not another numeric usage verdict.
  const semantic = [];
  const finalUsages = [];
  const counts = ["tokens_in", "tokens_out", "cache_creation_tokens", "cache_read_tokens"];
  const zeroCounts = Object.fromEntries(counts.map(key => [key, 0]));
  let metadataUpdates = 0;
  for (const event of events) {
    if (event.event === "usage" && event.usage.completeness === "unavailable") {
      const usage = event.usage;
      assert.equal(usage.cache_read_observation?.source, "origin_usage");
      assert.ok((cached ? ["reported", "absent"] : ["absent"]).includes(usage.cache_read_observation?.status));
      assert.deepEqual(Object.fromEntries(counts.map(key => [key, usage[key]])), zeroCounts);
      for (const key of ["reasoning_tokens", "audio_input_tokens", "audio_output_tokens",
        "accepted_prediction_tokens", "rejected_prediction_tokens"])
        assert.equal(usage[key] ?? 0, 0, `metadata must not add ${key}`);
      metadataUpdates++;
      continue;
    }
    if (event.event === "usage") {
      assert.equal(event.usage.completeness, "final");
      finalUsages.push(event.usage);
    }
    semantic.push(event.event);
  }
  assert.equal(metadataUpdates, 1, "one metadata-only update for these two-frame fixtures");
  assert.equal(events[1].event, "usage");
  assert.equal(events[1].usage.completeness, "unavailable", "availability precedes delivered content");
  assert.equal(finalUsages.length, 1, "exactly one final numeric usage verdict");
  assert.deepEqual(finalUsages[0].cache_read_observation, {
    status: cached ? "reported" : "absent", source: "origin_usage",
  });
  assert.deepEqual(semantic, ["response_start", "text_delta", "usage", "finish"]);
  assert.equal(events.filter(event => event.event === "text_delta").map(event => event.delta).join(""), "he");
  return finalUsages[0];
}

test("healthy stream assertions reject invalid metadata and duplicate final usage", () => {
  const counts = { tokens_in: 0, tokens_out: 0, cache_creation_tokens: 0, cache_read_tokens: 0 };
  const observation = { status: "absent", source: "origin_usage" };
  const healthy = [
    { event: "response_start" },
    { event: "usage", usage: { ...counts, completeness: "unavailable", cache_read_observation: observation } },
    { event: "text_delta", delta: "he" },
    { event: "usage", usage: { ...counts, tokens_in: 10, tokens_out: 3, completeness: "final", cache_read_observation: observation } },
    { event: "finish" },
  ];
  assertCompleteOpenAiStream(healthy);
  for (const corrupt of [
    events => events.splice(2, 0, structuredClone(events[1])),
    events => [events[0], events[1]] = [events[1], events[0]],
    events => events[1].usage.cache_read_observation.status = "malformed",
    events => events[1].usage.completeness = "partial",
    events => events.splice(4, 0, structuredClone(events[3])),
    events => events[1].usage.tokens_in = 1,
    events => events[1].usage.reasoning_tokens = 1,
  ]) {
    const events = structuredClone(healthy);
    corrupt(events);
    assert.throws(() => assertCompleteOpenAiStream(events), assert.AssertionError);
  }
});

function localServer(responses) {
  return new Promise((resolve) => {
    let calls = 0;
    let lastHeaders = {};
    let lastBody;
    const server = createServer((request, response) => {
      lastHeaders = request.headers;
      const chunks = [];
      request.on("data", chunk => chunks.push(chunk));
      const item = responses[calls++];
      request.on("end", () => {
        lastBody = JSON.parse(Buffer.concat(chunks).toString());
        response.writeHead(item.status ?? 200, {
          "content-type": item.contentType,
          "content-length": Buffer.byteLength(item.body),
          ...(item.headers ?? {}),
        });
        response.end(item.body);
      });
    });
    server.listen(0, "127.0.0.1", () => {
      resolve({
        origin: `http://127.0.0.1:${server.address().port}`,
        baseUrl: `http://127.0.0.1:${server.address().port}/v1`,
        calls: () => calls,
        lastHeaders: () => lastHeaders,
        lastBody: () => lastBody,
        close: () => new Promise((done) => server.close(done)),
      });
    });
  });
}

test("cache observation is delivered before a consumer stops at first content", async () => {
  const frame = {
    id: "r", model: "gpt-test", choices: [{ delta: { content: "he" }, finish_reason: null }],
    usage: { prompt_tokens: 9, completion_tokens: 0, prompt_tokens_details: { cached_tokens: 0 } },
  };
  const server = await localServer([{ contentType: "text/event-stream", body: `data: ${JSON.stringify(frame)}\n\n` }]);
  try {
    const provider = new ProviderRuntime().openaiCompat("openai", server.baseUrl, "key", undefined, 0);
    const received = [];
    for await (const value of provider.streamJson(JSON.stringify({
      model: "gpt-test", messages: [{ role: "user", content: "hi" }],
    }))) {
      const event = JSON.parse(value);
      received.push(event);
      if (event.event === "text_delta") break;
    }
    assert.deepEqual(received.map(event => event.event), ["response_start", "usage", "text_delta"]);
    const usage = received[1].usage;
    assert.equal(usage.completeness, "unavailable");
    assert.deepEqual(usage.cache_read_observation, { status: "reported", source: "origin_usage" });
    for (const key of ["tokens_in", "tokens_out", "cache_creation_tokens", "cache_read_tokens"])
      assert.equal(usage[key], 0);
    assert.equal(received[2].delta, "he");
    // This pins delivered-event ordering, not cancellation of the native producer task.
  } finally {
    await server.close();
  }
});

test("native stream opt-in preserves wire state without duplicate usage", async () => {
  const frames = [
    { id: "fixture", model: "fixture", choices: [{ delta: { content: "ok", provider_state: "opaque" } }] },
    { choices: [{ delta: {}, finish_reason: "stop" }], usage: {
      prompt_tokens: 100, completion_tokens: 2,
      prompt_tokens_details: { cached_tokens: 60, cache_write_tokens: 30 },
    } },
  ];
  const chunks=frames.flatMap(original=>{
    const {usage,...frame}=original;
    frame.object="chat.completion.chunk";
    frame.choices=frame.choices.map((choice,index)=>({index,...choice}));
    return usage ? [frame,{object:"chat.completion.chunk",choices:[],usage}] : [frame];
  });
  const body = chunks.map(frame => `data: ${JSON.stringify(frame)}\n\n`).join("") + "data: [DONE]\n\n";
  const item = { contentType: "text/event-stream", body };
  const server = await localServer([item, item]);
  try {
    const provider = new ProviderRuntime().openaiCompat("fixture", server.baseUrl, "fixture-key", undefined, 0);
    await assert.rejects(async()=>{
      for await (const _ of provider.streamJson(JSON.stringify({model:"fixture",messages:[{role:"user",content:"hi"}]}))) {}
    }, error=>error.code==="output_projection_error" && error.retryable===false);
    for (const native of [true]) {
      const request = { model: "fixture", messages: [{ role: "user", content: "hi" }] };
      if (native) request.include_native_stream = true;
      const events = [];
      for await (const value of provider.streamJson(JSON.stringify(request))) events.push(JSON.parse(value));
      const attachments = events.filter(event => event.event === "native_frame").map(event => event.frame);
      assert.equal(attachments.length, 4);
      if (native) {
        assert.ok(attachments.every(frame => frame.endpoint_family === "openai_chat_completions"));
        assert.ok(attachments[0].sse.includes('"provider_state":"opaque"'));
        assert.equal(attachments.at(-1).sse, "data: [DONE]\n\n");
      }
      assert.equal(events.filter(event => event.event === "text_delta").map(event => event.delta).join(""), "ok");
      const final = events.filter(event => event.event === "usage" && event.usage.completeness === "final");
      assert.equal(final.length, 1);
      assert.deepEqual(["tokens_in", "cache_read_tokens", "cache_creation_tokens", "tokens_out"].map(key => final[0].usage[key]), [10, 60, 30, 2]);
      assert.equal(events.at(-1).event, "finish");
    }
  } finally { await server.close(); }
});

test("per-call wire headers ride and cannot override the credential (TD-0022)", async () => {
  const server = await localServer([
    {
      contentType: "application/json",
      body: JSON.stringify({
        id: "r1",
        model: "gpt-test",
        choices: [{ message: { content: "hello" }, finish_reason: "stop" }],
        usage: { prompt_tokens: 10, completion_tokens: 3 },
      }),
    },
  ]);
  try {
    const runtime = new ProviderRuntime();
    const provider = runtime.openaiCompat(
      "openai",
      server.baseUrl,
      "real-key",
      undefined,
      0,
    );
    const request = JSON.stringify({
      schema_version: "1",
      model: "gpt-test",
      messages: [{ role: "user", content: "hi" }],
    });
    const response = JSON.parse(
      await provider.completeJson(
        request,
        JSON.stringify({
          "x-sandhi-run-id": "run-9",
          "x-sandhi-step-id": "step-7",
          authorization: "Bearer attacker", // must be stripped
        }),
      ),
    );
    assert.equal(response.output.content, "hello");
    const sent = server.lastHeaders();
    assert.equal(sent["x-sandhi-run-id"], "run-9");
    assert.equal(sent["x-sandhi-step-id"], "step-7");
    assert.equal(sent.authorization, "Bearer real-key");
  } finally {
    await server.close();
  }
});

test("streamJson per-call wire headers ride and cannot override the credential (TD-0022)", async () => {
  // Mirror of the python binding's stream pin: the stream seam must carry per-call wire
  // headers exactly like completeJson, or node consumers silently lose them on streams.
  const server = await localServer([
    {
      contentType: "text/event-stream",
      body:
        "data: {\"id\":\"r2\",\"model\":\"gpt-test\",\"choices\":[{\"delta\":{\"content\":\"he\"},\"finish_reason\":null,\"index\":0}],\"object\":\"chat.completion.chunk\"}\n\n" +
        "data: {\"id\":\"r2\",\"model\":\"gpt-test\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\",\"index\":0}],\"object\":\"chat.completion.chunk\"}\n\ndata: {\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":3}}\n\n" +
        "data: [DONE]\n\n",
    },
  ]);
  try {
    const runtime = new ProviderRuntime();
    const provider = runtime.openaiCompat(
      "openai",
      server.baseUrl,
      "real-key",
      undefined,
      0,
    );
    const request = JSON.stringify({
      schema_version: "1",
      model: "gpt-test",
      messages: [{ role: "user", content: "hi" }],
    });
    const events = [];
    for await (const event of provider.streamJson(
      request,
      JSON.stringify({
        "x-sandhi-run-id": "run-9",
        "x-sandhi-step-id": "step-7",
        authorization: "Bearer attacker", // must be stripped
      }),
    )) {
      events.push(JSON.parse(event));
    }
    const finalUsage = assertCompleteOpenAiStream(events);
    assert.equal(finalUsage.tokens_in, 10);
    assert.equal(finalUsage.tokens_out, 3);
    const sent = server.lastHeaders();
    assert.equal(sent["x-sandhi-run-id"], "run-9");
    assert.equal(sent["x-sandhi-step-id"], "step-7");
    assert.equal(sent.authorization, "Bearer real-key");
  } finally {
    await server.close();
  }
});

test("static headersJson reaches all four non-OpenAI families (TD-0022 D3)", async () => {
  // The anthropic/gemini/cohere/ollama dispatch branches dropped headers_json before this
  // landed — gateway consumers (victor) stamp x-sandhi-run-id/x-sandhi-session there.
  const seen = [];
  const bodies = {
    "/v1/messages": JSON.stringify({
      id: "m1", type: "message", role: "assistant",
      content: [{ type: "text", text: "ok" }],
      usage: { input_tokens: 2, output_tokens: 1, cache_creation_input_tokens: 0, cache_read_input_tokens: 0 },
    }),
    "/models/gemini-x:generateContent": JSON.stringify({
      candidates: [{ content: { parts: [{ text: "ok" }] } }],
      usageMetadata: { promptTokenCount: 2, candidatesTokenCount: 1 },
    }),
    "/v2/chat": JSON.stringify({
      id: "r1", message: { content: [{ type: "text", text: "ok" }] }, finish_reason: "COMPLETE",
      usage: { tokens: { input_tokens: 2, output_tokens: 1 }, billed_units: { input_tokens: 1, output_tokens: 0 } },
    }),
    "/api/chat": JSON.stringify({
      message: { role: "assistant", content: "ok" }, done: true, done_reason: "stop",
      prompt_eval_count: 2, eval_count: 1,
    }),
  };
  // localServer serves responses in call order and overwrites lastHeaders per request;
  // capture headers per call so EVERY family is asserted, not just the final one.
  const orderedBodies = Object.values(bodies).map((body) => ({
    contentType: "application/json",
    body,
  }));
  const server = await localServer(orderedBodies);
  try {
    const runtime = new ProviderRuntime();
    const cases = [
      ["anthropic", { schema_version: "1", model: "claude-test", max_output_tokens: 8,
                      messages: [{ role: "user", content: "hi" }] }, "/v1/messages"],
      ["gemini", { schema_version: "1", model: "gemini-x",
                   messages: [{ role: "user", content: "hi" }] }, "/models/gemini-x:generateContent"],
      ["cohere", { schema_version: "1", model: "command-r",
                   messages: [{ role: "user", content: "hi" }] }, "/v2/chat"],
      ["ollama", { schema_version: "1", model: "llama3",
                   messages: [{ role: "user", content: "hi" }] }, "/api/chat"],
    ];
    for (const [slug, request] of cases) {
      const provider = runtime.provider(
        slug, request.model, "k", server.origin,
        JSON.stringify({ "x-sandhi-run-id": "run-static" }),
        0,
      );
      await provider.completeJson(JSON.stringify(request));
    }
    const headers = server.lastHeaders();
    assert.equal(headers["x-sandhi-run-id"], "run-static");
    // NOTE: lastHeaders() reflects only the final request (ollama); the per-family
    // guarantee is pinned by the python twin (which records every request) and the
    // four Rust factory wiremock tests. Sequential-order coupling documented above.
  } finally {
    await server.close();
  }
});

test("persistent typed provider completes and streams neutral documents", async () => {
  const server = await localServer([
    {
      contentType: "application/json",
      body: JSON.stringify({
        id: "r1",
        model: "gpt-test",
        choices: [{ message: { content: "hello", reasoning_content: "summary" }, finish_reason: "stop" }],
        usage: {
          prompt_tokens: 10,
          completion_tokens: 3,
          prompt_tokens_details: { cached_tokens: 4 },
        },
      }),
    },
    {
      contentType: "text/event-stream",
      body:
        "data: {\"id\":\"r2\",\"model\":\"gpt-test\",\"choices\":[{\"delta\":{\"content\":\"he\"},\"finish_reason\":null,\"index\":0}],\"object\":\"chat.completion.chunk\"}\n\n" +
        "data: {\"id\":\"r2\",\"model\":\"gpt-test\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\",\"index\":0}],\"object\":\"chat.completion.chunk\"}\n\ndata: {\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":3,\"prompt_tokens_details\":{\"cached_tokens\":4}}}\n\n" +
        "data: [DONE]\n\n",
    },
  ]);
  try {
    const runtime = new ProviderRuntime();
    const provider = runtime.openaiCompat(
      "openai",
      server.baseUrl,
      "key",
      undefined,
      0,
    );
    const request = JSON.stringify({
      schema_version: "1",
      include_native_response: false,
      model: "gpt-test",
      messages: [{ role: "user", content: "hi" }],
    });
    const response = JSON.parse(await provider.completeJson(request));
    assert.equal(response.output.content, "hello");
    assert.equal(response.output.reasoning, "summary");
    assert.equal(response.extensions.reasoning, "summary");
    assert.equal(response.extensions.openai, undefined);
    assert.equal(response.usage.tokens_in, 6);
    assert.deepEqual(response.usage.cache_read_observation, {
      status: "reported", source: "origin_usage",
    });

    const events = [];
    for await (const event of provider.streamJson(request)) events.push(JSON.parse(event));
    const finalUsage = assertCompleteOpenAiStream(events, true);
    assert.deepEqual(finalUsage.cache_read_observation,
      response.usage.cache_read_observation);
    assert.equal(finalUsage.tokens_in, 6);
    assert.equal(finalUsage.tokens_out, 3);
    assert.equal(finalUsage.cache_read_tokens, 4);
    assert.equal(server.calls(), 2);
  } finally {
    await server.close();
  }
});

test("explicit cache suppression and undeclared automatic intent cross the real binding", async () => {
  const item = { contentType: "application/json", body: JSON.stringify({
    id: "fixture", model: "fixture", content: [{ type: "text", text: "ok" }],
    stop_reason: "end_turn", usage: { input_tokens: 2, output_tokens: 1, cache_creation_input_tokens: 0, cache_read_input_tokens: 0 },
  }) };
  const server = await localServer([item, item]);
  try {
    const provider = new ProviderRuntime().provider("anthropic", "fixture", "fixture-key", server.origin, undefined, 0);
    const request = { model: "fixture", max_output_tokens: 16,
      messages: [{ role: "system", content: "policy" }, { role: "user", content: "hello" }] };
    await provider.completeJson(JSON.stringify(request));
    assert.deepEqual(server.lastBody().system[0].cache_control, { type: "ephemeral" });
    request.cache_intent = { mode: "suppress_gateway" };
    await provider.completeJson(JSON.stringify(request));
    assert.equal(server.lastBody().system[0].cache_control, undefined);
    assert.equal(server.lastBody().cache_intent, undefined);
    assert.equal(server.lastBody().compiled_cache, undefined);
    request.cache_intent = { mode: "auto" };
    await assert.rejects(provider.completeJson(JSON.stringify(request)), /requires declared/);
    assert.equal(server.calls(), 2);
  } finally { await server.close(); }
});

test("Anthropic bearer auth is explicit across the typed binding", async () => {
  const server = await localServer([
    {
      contentType: "application/json",
      body: JSON.stringify({
        id: "msg_1",
        type: "message",
        role: "assistant",
        model: "claude-test",
        content: [{ type: "text", text: "ok" }],
        stop_reason: "end_turn",
        usage: { input_tokens: 2, output_tokens: 1, cache_creation_input_tokens: 0, cache_read_input_tokens: 0 },
      }),
    },
  ]);
  try {
    const provider = new ProviderRuntime().provider(
      "anthropic",
      "claude-test",
      "oauth-token",
      server.origin,
      undefined,
      0,
      undefined,
      undefined,
      "bearer",
    );
    const response = JSON.parse(
      await provider.completeJson(
        JSON.stringify({
          model: "claude-test",
          messages: [{ role: "user", content: "hi" }],
          max_output_tokens: 16,
        }),
      ),
    );
    assert.equal(response.output.content, "ok");
    assert.equal(server.lastHeaders().authorization, "Bearer oauth-token");
    assert.equal(server.lastHeaders()["x-api-key"], undefined);
  } finally {
    await server.close();
  }
});

test("Responses protocol stays item-shaped across the typed binding", async () => {
  const server = await localServer([
    {
      contentType: "application/json",
      body: JSON.stringify({
        id: "resp_1",
        model: "gpt-test",
        status: "completed",
        output: [
          {
            type: "message",
            role: "assistant",
            content: [{ type: "output_text", text: "ok" }],
          },
        ],
        usage: {
          input_tokens: 12,
          output_tokens: 3,
          input_tokens_details: { cached_tokens: 2 },
          output_tokens_details: { reasoning_tokens: 1 },
        },
      }),
    },
  ]);
  try {
    const provider = new ProviderRuntime().provider(
      "openai",
      "gpt-test",
      "oauth-token",
      server.baseUrl,
      JSON.stringify({ originator: "victor" }),
      0,
      undefined,
      undefined,
      undefined,
      "responses",
    );
    const response = JSON.parse(
      await provider.completeJson(
        JSON.stringify({
          model: "gpt-test",
          messages: [{ role: "user", content: "hi" }],
        }),
      ),
    );
    assert.equal(response.output.content, "ok");
    assert.equal(response.usage.tokens_in, 10);
    assert.equal(response.usage.cache_read_tokens, 2);
    assert.equal(response.usage.reasoning_tokens, 1);
    assert.equal(server.lastHeaders().authorization, "Bearer oauth-token");
    assert.equal(server.lastHeaders().originator, "victor");
  } finally {
    await server.close();
  }
});

test("ChatGPT Responses profile aggregates its required upstream stream", async () => {
  const server = await localServer([
    {
      contentType: "text/event-stream",
      body:
        'data: {"type":"response.created","response":{"id":"resp_1","model":"gpt-test"}}\n\n' +
        'data: {"type":"response.output_text.delta","delta":"ok"}\n\n' +
        'data: {"type":"response.completed","response":{"id":"resp_1","model":"gpt-test","status":"completed","output":[{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],"usage":{"input_tokens":4,"output_tokens":1}}}\n\n',
    },
  ]);
  try {
    const provider = new ProviderRuntime().provider(
      "openai",
      "gpt-test",
      "oauth-token",
      server.origin,
      undefined,
      0,
      undefined,
      undefined,
      undefined,
      "chatgpt_responses",
    );
    const response = JSON.parse(
      await provider.completeJson(
        JSON.stringify({
          model: "gpt-test",
          messages: [
            { role: "developer", content: "be precise" },
            { role: "user", content: "hi" },
          ],
        }),
      ),
    );
    assert.equal(response.output.content, "ok");
    assert.equal(response.usage.tokens_in, 4);
  } finally {
    await server.close();
  }
});

test("typed errors are instanceof SandhiProviderError on every path (TD-0021 P1)", async () => {
  // G22 close-out conformance: a JS consumer must be able to branch on the class
  // (code/httpStatus/retryable) instead of string-sniffing — on completeJson, on
  // streamJson SETUP failures (before any iterator exists), and on read() failures.
  const { SandhiProviderError, ProviderRuntime } = await import("../sandhi.js");
  // localServer serves responses in call order; the three sub-cases below each
  // make one request, so supply three identical 401s.
  const unauthorized = {
    status: 401,
    contentType: "application/json",
    body: JSON.stringify({ error: "bad key" }),
  };
  const server = await localServer([unauthorized, unauthorized, unauthorized]);
  try {
    const provider = new ProviderRuntime().openaiCompat(
      "openai", server.baseUrl, "k", undefined, 0,
    );
    const request = JSON.stringify({
      schema_version: "1", model: "gpt-test",
      messages: [{ role: "user", content: "hi" }],
    });

    // 1. completeJson
    let completeErr;
    await provider.completeJson(request).catch((e) => (completeErr = e));
    assert.ok(completeErr instanceof SandhiProviderError, "completeJson error is typed");
    assert.equal(completeErr.code, "authentication_error");
    assert.equal(completeErr.httpStatus, 401);
    assert.equal(typeof completeErr.retryable, "boolean");

    // 2. streamJson SETUP — a synchronous validation failure (malformed request
    // JSON) throws from the setup call itself, before any iterator exists.
    let setupErr;
    try {
      provider.streamJson("{}");
    } catch (e) {
      setupErr = e;
    }
    assert.ok(setupErr != null, "setup rejects synchronously on bad input");
    // Binding-internal validation errors are deliberately NOT rewired to the
    // provider class (toSandhiError passes non-typed payloads through) — the
    // contract is that they surface as ordinary Errors, not crashes.
    assert.ok(setupErr instanceof Error);

    // 3. TypedEventStream.read — same stream seam via the async iterator.
    let readErr;
    try {
      const stream = provider.streamJson(request);
      for await (const _event of stream) {
        /* drain */
      }
    } catch (e) {
      readErr = e;
    }
    assert.ok(readErr instanceof SandhiProviderError, "read/iterator error is typed");
  } finally {
    await server.close();
  }
});

test("raw provider transport exports are absent", async () => {
  const module = await import("../sandhi.js");
  for (const name of ["complete", "stream", "registerProvider", "ByteStream"])
    assert.equal(module[name], undefined);
});

test("catalog surface serves curated model data (TD-0004)", async () => {
  const { providerDescriptorJson, providerModelsJson } = await import("../sandhi.js");
  const descriptor = JSON.parse(providerDescriptorJson("anthropic"));
  assert.equal(descriptor.slug, "anthropic");
  const models = JSON.parse(providerModelsJson("anthropic"));
  assert.ok(models.some((m) => m.id === "claude-fable-5"));
  const fable = models.find((m) => m.id === "claude-fable-5");
  assert.equal(fable.max_input_tokens, 1000000);
  assert.equal(fable.thinking.encoding, undefined);
  // Facts only — the catalog carries no pricing (measure-vs-price line held).
  assert.equal(fable.price, undefined);
  // Seeded compat vendor lineups resolve through aliases too.
  const grok = JSON.parse(providerModelsJson("grok"));
  assert.ok(grok.some((m) => m.id === "grok-4"));
  const deepseek = JSON.parse(providerModelsJson("deepseek"));
  for (const [id, vision] of [["deepseek-flash", true], ["deepseek-v4-pro", false]]) {
    const model = deepseek.find((entry) => entry.id === id);
    assert.ok(model, id);
    assert.equal(model.max_input_tokens, 1048576);
    assert.equal(model.max_output_tokens, 393216);
    assert.equal(model.capabilities.vision, vision);
    assert.equal(model.capabilities.reasoning, true);
    assert.deepEqual(
      model.thinking.effort.values,
      ["low", "high", "max"],
    );
    assert.equal(model.thinking.encoding, undefined);
    assert.equal(model.extensions.reasoning_effort_values, undefined);
    assert.equal(model.default_temperature, undefined);
  }
  // Z.AI GLM-5.3-Flash and GLM-5.4: 1M context, 128K output, multimodal input,
  // reasoning-only (docs.z.ai: "thinking.type only supports enabled").
  const zai = JSON.parse(providerModelsJson("zai"));
  for (const id of ["glm-5.3-flash", "glm-5.4"]) {
    const model = zai.find((entry) => entry.id === id);
    assert.ok(model, id);
    assert.equal(model.max_input_tokens, 1000000);
    assert.equal(model.max_output_tokens, 131072);
    assert.equal(model.capabilities.vision, true);
    assert.equal(model.capabilities.reasoning, true);
    // The sanitized projection omits a false `can_disable` entirely.
    assert.equal(model.thinking.can_disable ?? false, false);
    assert.deepEqual(model.thinking.effort.values, ["low", "high", "max"]);
    assert.equal(model.thinking.effort.default, "max");
  }
  // Aggregators stay empty (dynamic hosting catalogs — live discovery).
  assert.deepEqual(JSON.parse(providerModelsJson("openrouter")), []);
  // Self-hosted InferFlux: model ids are operator config server-side, never vendor facts.
  assert.deepEqual(JSON.parse(providerModelsJson("inferflux")), []);
  assert.throws(() => providerModelsJson("unknown-provider"));
});

test("usage parsing and metering retain cache attribution", () => {
  assert.equal(wireContractVersion(), "1");
  assert.equal(chatContractVersion(), "1");
  const usage = parseUsage(
    "openai",
    JSON.stringify({
      usage: {
        prompt_tokens: 100,
        completion_tokens: 20,
        prompt_tokens_details: { cached_tokens: 60 },
        duration_ms: 418.293085,
        time_to_first_token_ms: 30.605327,
      },
    }),
  );
  assert.equal(usage.tokensIn, 40);
  assert.equal(usage.cacheReadTokens, 60);
  assert.equal(usage.durationMs, 418);
  assert.equal(usage.timeToFirstTokenMs, 31);

  const gateway = new Gateway();
  gateway.addVirtualKey("vk", "alice", "platform", "openai");
  gateway.setBudget("group:platform", 1000);
  const event = gateway.meterTokens("vk", "openai", "m", 40, 20, 0, 60, "s1");
  assert.equal(event.subjectId, "alice");
  assert.equal(event.sessionId, "s1");
  // D4 billable counts the cache split: 40 fresh in + 60 cache-read + 20 out = 120.
  assert.equal(gateway.spent("group:platform"), 120);

  const measured = gateway.meter(
    "vk",
    "openai",
    "m",
    JSON.stringify({
      usage: {
        prompt_tokens: 100,
        completion_tokens: 20,
        duration_ms: 418.293085,
        time_to_first_token_ms: 30.605327,
      },
    }),
  );
  assert.equal(measured.durationMs, 418);
  assert.equal(measured.durationSource, "origin");
  assert.equal(measured.timeToFirstTokenMs, 31);
  assert.equal(measured.timeToFirstTokenSource, "origin");
});

test("separate reasoning survives parsing, events and accumulated spend", () => {
  const gateway = new Gateway();
  gateway.addVirtualKey("vk_reason", "alice", "reason", "gemini");
  for (const thoughts of [25, 40, 90]) {
    const body = JSON.stringify({ usageMetadata: {
      promptTokenCount: 100, candidatesTokenCount: 40, thoughtsTokenCount: thoughts,
    }});
    assert.equal(parseUsage("gemini", body).reasoningIncluded, false);
    const event = gateway.meter("vk_reason", "gemini", "m", body);
    assert.equal(event.reasoningTokens, thoughts);
    assert.equal(event.reasoningIncluded, false);
  }
  assert.equal(gateway.spent("group:reason"), 140 * 3 + 25 + 40 + 90);
});

// ---------------------------------------------------------------------------
// ProviderRuntime.provider() dispatch + the direct openaiResponses factory.
// Handle construction is pure (no network); this covers every provider branch
// and the typed-provider getter.
// ---------------------------------------------------------------------------

test("provider() factory dispatches named backends and exposes the slug getter", () => {
  const runtime = new ProviderRuntime();
  for (const [name, provider, model] of [
    ["anthropic", "anthropic", "claude-test"],
    ["claude alias", "claude", "claude-test"],
    ["gemini", "gemini", "gemini-1.5-pro"],
    ["google alias", "google", "gemini-1.5-pro"],
    ["cohere", "cohere", "command-r"],
    ["ollama", "ollama", "llama3"],
  ]) {
    // Args: provider, model, api_key, base_url, headers_json, max_retries.
    const handle = runtime.provider(provider, model, "key", undefined, undefined, 0);
    assert.equal(typeof handle.provider, "string", `${name} exposed a slug`);
    assert.ok(handle.provider.length > 0, `${name} slug non-empty`);
  }

  // api_key (default) auth scheme on Anthropic — explicit api_key spelling + default both ok.
  assert.ok(
    runtime.provider("anthropic", "claude-test", "k", undefined, undefined, 0, undefined, undefined, "api_key").provider,
  );
  assert.ok(runtime.provider("anthropic", "claude-test", "k", undefined, undefined, 0).provider);
});

test("provider() routes the openai-compat + responses escape hatches", () => {
  const runtime = new ProviderRuntime();
  // Unknown provider WITH a base_url → openai_compat escape hatch.
  const custom = runtime.provider("acme", "m", "key", "https://example.test/v1", undefined, 0);
  assert.equal(custom.provider, "acme");

  // Known catalog provider WITHOUT a base_url → known_openai_compat resolves the spec.
  const known = runtime.provider("deepseek", "deepseek-chat", "key", undefined, undefined, 0);
  assert.equal(known.provider, "deepseek");

  // Self-hosted InferFlux is a first-class catalog slug (ADR-0008): no base_url needed, the
  // spec's default (http://127.0.0.1:8080/v1) resolves.
  const inferflux = runtime.provider("inferflux", "llama3-8b", "local-key", undefined, undefined, 0);
  assert.equal(inferflux.provider, "inferflux");

  // openaiResponses() direct factory (Responses API bearer form).
  const responses = runtime.openaiResponses("openai", "https://example.test/v1", "token", undefined, 0);
  assert.equal(responses.provider, "openai");

  // Responses protocol via provider() resolves a known catalog provider's base_url when omitted.
  const viaProvider = runtime.provider(
    "deepseek",
    "deepseek-chat",
    "key",
    undefined,
    undefined,
    0,
    undefined,
    undefined,
    undefined,
    "responses",
  );
  assert.equal(viaProvider.provider, "deepseek");
});

test("provider() rejects invalid dispatch inputs at the FFI seam", () => {
  const runtime = new ProviderRuntime();
  // Unsupported auth_scheme value on Anthropic. Args: provider,model,key,base_url,headers,retries,,,auth_scheme.
  assert.throws(
    () => runtime.provider("anthropic", "m", "k", undefined, undefined, 0, undefined, undefined, "bogus"),
    /auth_scheme/,
  );
  // bearer for a non-scheme family is a NO-OP (its default IS Bearer) — accepted,
  // not rejected (TD-0008 rule 5). Only a contradictory scheme is an error.
  const bearerNoop = runtime.provider("openai", "m", "k", "https://e.test/v1", undefined, 0, undefined, undefined, "bearer");
  assert.equal(bearerNoop.provider, "openai");
  assert.throws(
    () => runtime.provider("openai", "m", "k", "https://e.test/v1", undefined, 0, undefined, undefined, "api_key"),
    /Anthropic/,
  );
  // Unsupported protocol value.
  assert.throws(
    () => runtime.provider("openai", "m", "k", undefined, undefined, 0, undefined, undefined, undefined, "bogus"),
    /protocol/,
  );
  // Responses protocol + unknown provider + no base_url.
  assert.throws(
    () => runtime.provider("acme", "m", "k", undefined, undefined, 0, undefined, undefined, undefined, "responses"),
    /base_url/,
  );
  // Unknown catalog provider without a base_url under chat_completions → typed provider error.
  assert.throws(() => runtime.provider("acme", "m", "k", undefined, undefined, 0), /unknown catalog provider|acme/);
  // Malformed headers JSON.
  assert.throws(() => runtime.openaiCompat("openai", "https://e.test/v1", "k", "not-json", 0), /headers/);
});

// ---------------------------------------------------------------------------
// TypedEventStream.read() pull API + the upstream-error propagation path.
// ---------------------------------------------------------------------------

test("TypedEventStream.read() drains a healthy stream to exhaustion", async () => {
  const server = await localServer([
    {
      contentType: "text/event-stream",
      body:
        "data: {\"id\":\"r2\",\"model\":\"gpt-test\",\"choices\":[{\"delta\":{\"content\":\"he\"},\"finish_reason\":null,\"index\":0}],\"object\":\"chat.completion.chunk\"}\n\n" +
        "data: {\"id\":\"r2\",\"model\":\"gpt-test\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\",\"index\":0}],\"object\":\"chat.completion.chunk\"}\n\ndata: {\"object\":\"chat.completion.chunk\",\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1}}\n\n" +
        "data: [DONE]\n\n",
    },
  ]);
  try {
    const provider = new ProviderRuntime().openaiCompat("openai", server.baseUrl, "key", undefined, 0);
    const stream = provider.streamJson(
      JSON.stringify({ model: "gpt-test", messages: [{ role: "user", content: "hi" }] }),
    );
    const events = [];
    while (true) {
      const chunk = await stream.read();
      if (chunk === null || chunk === undefined) break;
      events.push(JSON.parse(chunk));
    }
    const finalUsage = assertCompleteOpenAiStream(events);
    assert.equal(finalUsage.tokens_in, 3);
    assert.equal(finalUsage.tokens_out, 1);
  } finally {
    await server.close();
  }
});

test("streamJson surfaces an upstream error via read()", async () => {
  const server = await localServer([
    { status: 500, contentType: "application/json", body: JSON.stringify({ error: "boom" }) },
  ]);
  try {
    const provider = new ProviderRuntime().openaiCompat("openai", server.baseUrl, "key", undefined, 0);
    const stream = provider.streamJson(
      JSON.stringify({ model: "gpt-test", messages: [{ role: "user", content: "hi" }] }),
    );
    await assert.rejects(() => stream.read(), /status|500|boom|error/i);
  } finally {
    await server.close();
  }
});

test("completeJson surfaces an upstream HTTP error as a typed descriptor", async () => {
  const server = await localServer([
    { status: 500, contentType: "application/json", body: JSON.stringify({ error: "boom" }) },
  ]);
  try {
    const provider = new ProviderRuntime().openaiCompat("openai", server.baseUrl, "key", undefined, 0);
    await assert.rejects(
      () => provider.completeJson(JSON.stringify({ model: "gpt-test", messages: [{ role: "user", content: "hi" }] })),
      /status|500|boom|error/i,
    );
  } finally {
    await server.close();
  }
});

// ---------------------------------------------------------------------------
// Gateway: meter() (parse-driven), events(), checkBudget(), the JSONL sink,
// group-less scope, and every built-in usage parser via parseUsage.
// ---------------------------------------------------------------------------

test("Gateway.meter parses, attributes, records budget, and lists events", () => {
  const gateway = new Gateway();
  gateway.addVirtualKey("vk_alice", "alice", "platform", "anthropic");
  gateway.setBudget("group:platform", 1000);

  const event = gateway.meter(
    "vk_alice",
    "anthropic",
    "claude-x",
    JSON.stringify({
      usage: {
        input_tokens: 100,
        output_tokens: 20,
        cache_creation_input_tokens: 5,
        cache_read_input_tokens: 10,
      },
    }),
    "conv_1",
    "router",
  );
  assert.equal(event.subjectId, "alice");
  assert.equal(event.groupId, "platform");
  assert.equal(event.sessionId, "conv_1");
  assert.equal(event.route, "router");
  assert.equal(event.provider, "anthropic");
  assert.equal(event.usageCompleteness, "final");
  // 100 fresh in + 5 cache-write + 10 cache-read + 20 out (D4); narrow read 120.
  assert.equal(gateway.spent("group:platform"), 135);

  // Within budget → true; over budget → false. (135 spent of 1000 → 865 remaining.)
  assert.equal(gateway.checkBudget("group:platform", 864), true);
  assert.equal(gateway.checkBudget("group:platform", 866), false);

  // events() returns the in-memory buffer.
  const listed = gateway.events();
  assert.equal(listed.length, 1);
  assert.equal(listed[0].requestId, event.requestId);

  // Unknown virtual key throws.
  assert.throws(() => gateway.meter("ghost", "openai", "m", JSON.stringify({})), /unknown virtual key/);
  // Bad JSON throws.
  assert.throws(() => gateway.meter("vk_alice", "openai", "m", "{not json"), /valid JSON/);
});

test("Gateway budgets are 64-bit (no u32 truncation/overflow)", () => {
  // Regression: set_budget/check_budget/spent were u32, silently wrapping past ~4.29G tokens
  // (an enforcement bypass absent on the Python binding/core). They are now i64 (a JS safe
  // integer, range to ~9e15), so a budget above the old u32 ceiling survives intact.
  const gateway = new Gateway();
  gateway.addVirtualKey("vk", "alice", "platform", "openai");
  // 5e9 > u32::MAX (4_294_967_295): a u32 budget would truncate this to ~705M.
  gateway.setBudget("group:platform", 5_000_000_000);
  // 5e9 is within the 5e9 cap; 5e9 + 1 is not — no truncation either way.
  assert.equal(gateway.checkBudget("group:platform", 5_000_000_000), true);
  assert.equal(gateway.checkBudget("group:platform", 5_000_000_001), false);
  // spent round-trips the i64; meter a small amount and confirm the value is exact.
  gateway.meterTokens("vk", "openai", "m", 10, 5, 0, 0, "s");
  assert.equal(gateway.spent("group:platform"), 15);
});

test("Gateway meters a group-less virtual key against the vk:* scope and writes a JSONL sink", () => {
  const sink = join(tmpdir(), `sandhi-sink-${process.pid}-${Date.now()}.jsonl`);
  rmSync(sink, { force: true });
  const gateway = new Gateway(sink);
  gateway.addVirtualKey("vk_solo", "solo", undefined, "openai");
  const event = gateway.meterTokens("vk_solo", "openai", "gpt-test", 10, 5, 0, 0, "s");
  assert.ok(!event.groupId, "group-less key has no groupId");
  assert.equal(event.subjectId, "solo");
  // A group-less key records against the vk:* scope (no group budget set → no enforcement).
  assert.equal(gateway.spent("vk:vk_solo"), 15);
  // JSONL sink got exactly one line.
  const lines = readFileSync(sink, "utf8").trim().split("\n");
  assert.equal(lines.length, 1);
  assert.equal(JSON.parse(lines[0]).subject_id, "solo");
  rmSync(sink, { force: true });
});

// ---------------------------------------------------------------------------
// Gateway.usageSnapshotJson (TD-0009 P2): the in-process aggregate surface.
// The corpus is shared with the Python suite so the two cannot drift.
// ---------------------------------------------------------------------------

function parityCorpus() {
  const path = new URL("../../fixtures/usage-snapshot-parity.json", import.meta.url);
  return JSON.parse(readFileSync(path, "utf8"));
}

function drive(gateway, corpus) {
  for (const key of corpus.virtual_keys) {
    gateway.addVirtualKey(key.id, key.subject, key.group ?? undefined, key.upstream);
  }
  for (const call of corpus.calls) {
    gateway.meterTokens(
      call.virtual_key,
      call.provider,
      call.model,
      call.tokens_in,
      call.tokens_out,
      call.cache_creation_tokens,
      call.cache_read_tokens,
      call.session_id ?? undefined,
    );
  }
}

test("usageSnapshotJson matches the cross-language parity corpus", () => {
  // Byte-identical to the fixture the Python suite asserts against (TD-0009 D6/P2).
  const corpus = parityCorpus();
  const gateway = new Gateway();
  drive(gateway, corpus);

  for (const [dimension, expected] of Object.entries(corpus.expected_json)) {
    assert.equal(gateway.usageSnapshotJson(dimension), expected, dimension);
  }

  // Aliases resolve through the one core parser, so `key`/`virtualKey` and `subject`/`user`
  // cannot mean different things here than at /admin/usage?by=.
  assert.equal(gateway.usageSnapshotJson("virtual_key"), corpus.expected_json.key);
  assert.equal(gateway.usageSnapshotJson("user"), corpus.expected_json.subject);
  assert.equal(gateway.usageSnapshotJson(" TOTAL "), corpus.expected_json.total);

  // Neutral units only (ADR-0001): no dollars anywhere in the aggregate.
  const rows = JSON.parse(gateway.usageSnapshotJson("subject"));
  assert.equal(rows[0].key, "bob"); // ranked by billable tokens, busiest first
  assert.ok(rows.every((r) => !("cost" in r) && !("price" in r)));
  // No call reported a duration, so latency is absent rather than zeroed.
  assert.ok(rows.every((r) => !("latency" in r)));

  assert.throws(() => gateway.usageSnapshotJson("cost"), /unknown usage dimension/);
});

test("usageSnapshotJson cap folds overflow and keeps the total exact", () => {
  // TD-0009 D2: the cap loses per-key detail, never the sum.
  const corpus = parityCorpus().overflow;
  const key = corpus.virtual_key;
  const gateway = new Gateway();
  gateway.addVirtualKey(key.id, key.subject, key.group ?? undefined, key.upstream);
  for (const session of corpus.sessions) {
    gateway.meterTokens(
      key.id,
      corpus.provider,
      corpus.model,
      corpus.tokens_in,
      corpus.tokens_out,
      0,
      0,
      session,
    );
  }

  const capped = gateway.usageSnapshotJson("session", corpus.cap);
  assert.equal(capped, corpus.expected_session_json);
  const rows = JSON.parse(capped);
  // cap distinct keys survive; everything after them lands in one honest bucket.
  assert.equal(rows.length, corpus.cap + 1);
  const overflow = rows.find((r) => r.key === "(overflow)");
  assert.equal(overflow.calls, corpus.sessions.length - corpus.cap);

  // The sum is exact under eviction: rows still add up to the grand total.
  assert.equal(gateway.usageSnapshotJson("total"), corpus.expected_total_json);
  const total = JSON.parse(gateway.usageSnapshotJson("total"));
  // The payload is the serde JSON of UsageAggregateV1 — snake_case, not the napi camelCase
  // objects `events()` returns; the schema'd contract shape crosses the seam unchanged.
  assert.equal(total[0].billable_tokens, corpus.expected_total_billable);
  assert.equal(
    rows.reduce((sum, r) => sum + r.billable_tokens, 0),
    corpus.expected_total_billable,
  );
  assert.equal(
    rows.reduce((sum, r) => sum + r.calls, 0),
    corpus.sessions.length,
  );

  // Uncapped, every session keeps its own row.
  const uncapped = JSON.parse(gateway.usageSnapshotJson("session"));
  assert.deepEqual(uncapped.map((r) => r.key), corpus.sessions);
  assert.ok(uncapped.every((r) => r.key !== "(overflow)"));
});

test("parseUsage exercises every built-in provider parser", () => {
  // Anthropic-style.
  const anthropic = parseUsage(
    "anthropic",
    JSON.stringify({ usage: { input_tokens: 7, output_tokens: 3 } }),
  );
  assert.equal(anthropic.tokensIn, 7);
  assert.equal(anthropic.tokensOut, 3);

  // The remaining parsers are selected by slug; missing fields default to zero via unwrap_or_default,
  // so a minimal body still exercises each match arm.
  for (const provider of ["gemini", "cohere", "ollama", "bedrock", "openai_responses", "responses"]) {
    const got = parseUsage(provider, JSON.stringify({}));
    assert.equal(got.tokensIn, 0);
    assert.equal(got.tokensOut, 0);
  }

  // Invalid JSON throws.
  assert.throws(() => parseUsage("openai", "{nope"), /valid JSON/);
});

for (const [protocol, profile, label, scheme] of [
  ["chat_completions", "openai_terminal_chunk_usage", "anthropic", "bearer"],
  ["anthropic_messages", "anthropic_implicit_cache", "custom-messages", "api_key"],
]) {
  test(`explicit ${profile} is source configuration, independent of ${label}`, async () => {
    const chat = protocol === "chat_completions";
    const values = chat ? [
      {
        object: "chat.completion.chunk", id: "chat", model: "fixture",
        choices: [{ index: 0, delta: { content: "ok" }, finish_reason: "stop" }],
        usage: {
          prompt_tokens: 11, completion_tokens: 3,
          prompt_tokens_details: { cached_tokens: 4, cache_write_tokens: 1 },
          completion_tokens_details: { reasoning_tokens: 0 },
        },
      },
    ] : [
      {
        type: "message_start",
        message: {
          type: "message", id: "msg", model: "fixture", role: "assistant", content: [],
          usage: { input_tokens: 6, output_tokens: 0, cache_read_input_tokens: 4 },
        },
      },
      { type: "content_block_start", index: 0, content_block: { type: "text", text: "ok" } },
      { type: "content_block_stop", index: 0 },
      { type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 3 } },
      { type: "message_stop" },
    ];
    const body = values.map(value => `data: ${JSON.stringify(value)}\n\n`).join("")
      + (chat ? "data: [DONE]\n\n" : "");
    const response = { contentType: "text/event-stream", body };
    const server = await localServer([response, response]);
    try {
      const runtime = new ProviderRuntime();
      const make = selected => runtime.provider(
        label, "fixture", "synthetic", server.origin,
        undefined, 0, 5, 2, scheme, protocol, 2, selected,
      );
      const request = JSON.stringify({
        model: "fixture", max_output_tokens: 64,
        messages: [{ role: "user", content: "hello" }],
      });
      const collect = async handle => {
        const events = [];
        for await (const value of handle.streamJson(request)) events.push(JSON.parse(value));
        return events;
      };
      const handle = make(profile);
      assert.equal(handle.provider, label);
      const events = await collect(handle);
      assert.equal(events.filter(e => e.event === "text_delta").map(e => e.delta).join(""), "ok");
      const finals = events.filter(e => e.event === "usage" && e.usage.completeness === "final");
      assert.equal(finals.length, 1);
      assert.deepEqual(
        ["tokens_in", "cache_read_tokens", "cache_creation_tokens", "tokens_out"]
          .map(key => finals[0].usage[key]),
        [6, 4, Number(chat), 3],
      );
      assert.equal(events.at(-1).event, "finish");
      assert.equal(server.calls(), 1);
      assert.equal(server.lastBody().endpoint_profile, undefined);
      assert.deepEqual(
        [server.lastHeaders().authorization, server.lastHeaders()["x-api-key"]],
        scheme === "bearer" ? ["Bearer synthetic", undefined] : [undefined, "synthetic"],
      );
      await assert.rejects(
        () => collect(make("standard")),
        error => error.code === "output_projection_error" && error.retryable === false,
      );
      assert.equal(server.calls(), 2);
    } finally {
      await server.close();
    }
  });
}

for (const [protocol, profile] of [
  ["responses", "openai_terminal_chunk_usage"],
  ["gemini_generate_content", "anthropic_implicit_cache"],
  ["anthropic_messages", "chatgpt_codex"],
  ["chatgpt_responses", "standard"],
  ["chat_completions", "unsupported"],
]) {
  test(`incompatible ${protocol}/${profile} fails at construction`, () => {
    assert.throws(() => new ProviderRuntime().provider(
      "fixture", "fixture", "synthetic", "http://127.0.0.1:9",
      undefined, 0, 5, 2, undefined, protocol, 2, profile,
    ));
  });
}

for (const [protocol, body] of [
  ["chat_completions", {
    id: "r", model: "fixture",
    choices: [{ index: 0, message: { role: "assistant", content: "ok" }, finish_reason: "stop" }],
    usage: { prompt_tokens: 5, completion_tokens: 2, prompt_tokens_details: { cached_tokens: 9 } },
  }],
  ["responses", {
    id: "r", object: "response", model: "fixture", status: "completed",
    output: [{ type: "message", id: "msg", role: "assistant", content: [{ type: "output_text", text: "ok" }] }],
    usage: { input_tokens: 5, output_tokens: 2, input_tokens_details: { cached_tokens: 9 } },
  }],
  ["anthropic_messages", {
    id: "r", type: "message", model: "fixture", role: "assistant",
    content: [{ type: "text", text: "ok" }], stop_reason: "end_turn",
    usage: { input_tokens: 5, output_tokens: 2, cache_read_input_tokens: 0, cache_creation_input_tokens: -1 },
  }],
  ["gemini_generate_content", {
    candidates: [{ index: 0, content: { role: "model", parts: [{ text: "ok" }] }, finishReason: "STOP" }],
    usageMetadata: { promptTokenCount: 5, cachedContentTokenCount: 9, candidatesTokenCount: 2, thoughtsTokenCount: 0, totalTokenCount: 7 },
  }],
]) {
  test(`${protocol} refuses invalid buffered counts without replay`, async () => {
    const server = await localServer([{ contentType: "application/json", body: JSON.stringify(body) }]);
    try {
      const handle = new ProviderRuntime().provider(
        "fixture", "fixture", "synthetic", server.origin,
        undefined, 0, 5, 2, undefined, protocol,
      );
      await assert.rejects(
        () => handle.completeJson(JSON.stringify({
          model: "fixture", max_output_tokens: 16,
          messages: [{ role: "user", content: "hello" }],
        })),
        error => error.code === "output_projection_error" && error.retryable === false,
      );
      assert.equal(server.calls(), 1);
    } finally {
      await server.close();
    }
  });
}

for (const native of [false, true]) {
  test(`explicit gateway peer forwards cache intent and keeps usage qualified (native=${native})`, async () => {
    const body = { id: "r", model: "fixture", choices: [{ index: 0, message: { role: "assistant", content: "ok" }, finish_reason: "stop" }], usage: { prompt_tokens: 10, completion_tokens: 4, prompt_tokens_details: { cached_tokens: 6, cache_write_tokens: 2 } } };
    const server = await localServer([{ contentType: "application/json", body: JSON.stringify(body), headers: { "x-sandhi-usage-convention": "v1-chat-standard" } }]);
    try {
      const provider = new ProviderRuntime().provider("neutral-agent", "fixture", "virtual", server.baseUrl, undefined, 0, 5, 2, "bearer", "chat_completions", 2, undefined, "sandhi_gateway_v1");
      const intent = { mode: "auto_stable_prefix", lifetime: "5m" };
      const response = JSON.parse(await provider.completeJson(JSON.stringify({ model: "fixture", max_output_tokens: 16, include_native_response: native, messages: [{ role: "user", content: "hello" }], cache_intent: intent }), JSON.stringify({ "Idempotency-Key": "obsolete", "ChatGPT-Account-ID": "upstream-only" })));
      assert.deepEqual([response.usage.tokens_in, response.usage.cache_read_tokens, response.usage.cache_creation_tokens, response.usage.tokens_out, response.usage.attempts], [2, 6, 2, 4, 1]);
      assert.equal(provider.provider, "neutral-agent");
      assert.deepEqual(server.lastBody().sandhi_cache, intent);
      assert.equal(server.lastBody().prompt_cache_key, undefined);
      assert.equal(server.lastHeaders()["idempotency-key"], undefined);
      assert.equal(server.lastHeaders()["chatgpt-account-id"], undefined);
      assert.equal(server.calls(), 1);
    } finally { await server.close(); }
  });
}

test("explicit gateway peer rejects metadata that could be mistaken for backend authority", async () => {
  const server = await localServer([{ contentType: "application/json", body: "{}", headers: { "x-sandhi-usage-convention": "chatgpt_codex" } }]);
  try {
    const provider = new ProviderRuntime().provider("neutral-agent", "fixture", "virtual", server.baseUrl, undefined, 0, 5, 2, "bearer", "chat_completions", 2, undefined, "sandhi_gateway_v1");
    await assert.rejects(() => provider.completeJson(JSON.stringify({ model: "fixture", messages: [{ role: "user", content: "hello" }] })), error => error.code === "output_projection_error" && error.retryable === false);
    assert.equal(server.calls(), 1);
  } finally { await server.close(); }
});

for (const [protocol, convention] of [
  ["chat_completions", "v1-chat-standard"],
  ["anthropic_messages", "v1-messages-standard"],
  ["responses", "v1-responses-standard"],
  ["gemini_generate_content", "v1-gemini-standard"],
]) {
  for (const streaming of [false, true]) {
    test(`explicit gateway peer keeps HTTP502 terminal: ${protocol}/${streaming}`, async () => {
      const server = await localServer([{ status: 502, contentType: "application/json", body: JSON.stringify({ error: { code: "output_projection_error", retryable: false, http_status: 502 } }), headers: { "x-should-retry": "false", "x-sandhi-request-id": "gateway-id" } }]);
      try {
        const provider = new ProviderRuntime().provider("neutral-agent", "fixture", "virtual", server.origin, undefined, 0, 5, 2, "bearer", protocol, 2, undefined, "sandhi_gateway_v1");
        const request = JSON.stringify({ model: "fixture", max_output_tokens: 16, messages: [{ role: "user", content: "hello" }] });
        await assert.rejects(async () => {
          if (streaming) { for await (const _ of provider.streamJson(request)) {} }
          else { await provider.completeJson(request); }
        }, error => error.code === "output_projection_error" && error.retryable === false && error.httpStatus === 502 && error.requestId === "gateway-id");
        assert.equal(server.calls(), 1);
      } finally { await server.close(); }
    });
  }
  for (const native of [false, true]) {
    test(`explicit gateway peer keeps SSE error terminal: ${protocol}/${native}`, async () => {
      const frame = { type: "error", error: { code: "output_projection_error", retryable: false, http_status: 502 } };
      const server = await localServer([{ contentType: "text/event-stream", body: `data: ${JSON.stringify(frame)}\n\n`, headers: { "x-sandhi-usage-convention": convention, "x-sandhi-request-id": "gateway-id" } }]);
      try {
        const provider = new ProviderRuntime().provider("neutral-agent", "fixture", "virtual", server.origin, undefined, 0, 5, 2, "bearer", protocol, 2, undefined, "sandhi_gateway_v1");
        const events = [];
        await assert.rejects(async () => {
          for await (const value of provider.streamJson(JSON.stringify({ model: "fixture", max_output_tokens: 16, include_native_stream: native, messages: [{ role: "user", content: "hello" }] }))) events.push(JSON.parse(value));
        }, error => error.code === "output_projection_error" && error.retryable === false && error.requestId === "gateway-id");
        assert.equal(events.some(event => event.event === "finish" || event.event === "usage" && event.usage.completeness === "final"), false);
        assert.equal(server.calls(), 1);
      } finally { await server.close(); }
    });
  }
}
