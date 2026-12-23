"""Python binding gates for the typed provider runtime and metering facade."""

from __future__ import annotations

import asyncio
import json
import os
import pathlib
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

import pytest
import sandhi_gateway as sg


def _assert_complete_openai_stream(events, *, cached=False):
    """Keep metadata-only updates separate from the one final numeric verdict."""
    semantic = []
    final_usages = []
    counts = ("tokens_in", "tokens_out", "cache_creation_tokens", "cache_read_tokens")
    zero_counts = dict.fromkeys(counts, 0)
    metadata_updates = 0
    for event in events:
        if event["event"] == "usage" and event["usage"]["completeness"] == "unavailable":
            usage = event["usage"]
            observation = usage["cache_read_observation"]
            assert observation["source"] == "origin_usage"
            assert observation["status"] in (("reported", "absent") if cached else ("absent",))
            assert {key: usage[key] for key in counts} == zero_counts
            for key in ("reasoning_tokens", "audio_input_tokens", "audio_output_tokens",
                        "accepted_prediction_tokens", "rejected_prediction_tokens"):
                value = usage.get(key)
                assert value is None or (type(value) is int and value == 0)
            metadata_updates += 1
            continue
        if event["event"] == "usage":
            assert event["usage"]["completeness"] == "final"
            final_usages.append(event["usage"])
        semantic.append(event["event"])
    assert metadata_updates == 1
    assert events[1]["event"] == "usage"
    assert events[1]["usage"]["completeness"] == "unavailable"
    assert len(final_usages) == 1
    assert final_usages[0]["cache_read_observation"] == {
        "status": "reported" if cached else "absent", "source": "origin_usage"
    }
    assert semantic == ["response_start", "text_delta", "usage", "finish"]
    assert "".join(event["delta"] for event in events if event["event"] == "text_delta") == "he"
    return final_usages[0]


@pytest.mark.parametrize("corruption", [
    "duplicate_metadata", "wrong_position", "malformed", "partial", "second_final",
    "changed_counts", "reasoning",
])
def test_complete_stream_assertions_reject_invalid_usage(corruption):
    counts = dict.fromkeys(("tokens_in", "tokens_out", "cache_creation_tokens", "cache_read_tokens"), 0)
    observation = {"status": "absent", "source": "origin_usage"}
    events = [
        {"event": "response_start"},
        {"event": "usage", "usage": {**counts, "completeness": "unavailable", "cache_read_observation": observation.copy()}},
        {"event": "text_delta", "delta": "he"},
        {"event": "usage", "usage": {**counts, "tokens_in": 10, "tokens_out": 3,
                                      "completeness": "final", "cache_read_observation": observation.copy()}},
        {"event": "finish"},
    ]
    _assert_complete_openai_stream(events)
    if corruption == "duplicate_metadata":
        events.insert(2, events[1])
    elif corruption == "wrong_position":
        events[0], events[1] = events[1], events[0]
    elif corruption == "malformed":
        events[1]["usage"]["cache_read_observation"]["status"] = "malformed"
    elif corruption == "partial":
        events[1]["usage"]["completeness"] = "partial"
    elif corruption == "second_final":
        events.insert(4, events[3])
    elif corruption == "changed_counts":
        events[1]["usage"]["tokens_in"] = 1
    else:
        events[1]["usage"]["reasoning_tokens"] = 1
    with pytest.raises(AssertionError):
        _assert_complete_openai_stream(events)


def _start_server(handler_cls):
    """Start an HTTPServer on an ephemeral port with ``handler_cls`` (serves forever)."""
    server = HTTPServer(("127.0.0.1", 0), handler_cls)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def _standard_chat_sse(frames):
    """Build complete standard Chat chunks with a distinct totals event."""
    events=[]
    for original in frames:
        frame={**original, "object":"chat.completion.chunk"}
        choices=[{"index":index, **choice} for index,choice in enumerate(frame.get("choices",[]))]
        frame["choices"]=choices
        usage=frame.pop("usage",None)
        if choices or usage is None:
            events.append(frame)
        if usage is not None:
            events.append({"object":"chat.completion.chunk","choices":[],"usage":usage})
    return ("".join(f"data: {json.dumps(event)}\n\n" for event in events)+"data: [DONE]\n\n").encode()


def test_cache_observation_precedes_consumer_stopping_at_first_content():
    frame = {"id": "r", "model": "gpt-test",
             "choices": [{"delta": {"content": "he"}, "finish_reason": None}],
             "usage": {"prompt_tokens": 9, "completion_tokens": 0,
                       "prompt_tokens_details": {"cached_tokens": 0}}}
    body = f"data: {json.dumps(frame)}\n\n".encode()

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    server = _start_server(Handler)
    try:
        provider = sg.ProviderRuntime().openai_compat(
            "openai", f"http://127.0.0.1:{server.server_port}/v1", "key", max_retries=0
        )

        async def consume():
            received = []
            request = json.dumps({"model": "gpt-test", "messages": [{"role": "user", "content": "hi"}]})
            async for value in provider.stream_json(request):
                event = json.loads(value)
                received.append(event)
                if event["event"] == "text_delta":
                    break
            return received

        received = asyncio.run(consume())
        assert [event["event"] for event in received] == ["response_start", "usage", "text_delta"]
        usage = received[1]["usage"]
        assert usage["completeness"] == "unavailable"
        assert usage["cache_read_observation"] == {"status": "reported", "source": "origin_usage"}
        assert all(usage[key] == 0 for key in (
            "tokens_in", "tokens_out", "cache_creation_tokens", "cache_read_tokens"
        ))
        assert received[2]["delta"] == "he"
        # Delivered-event ordering, not cancellation of the native producer task.
    finally:
        server.shutdown()
        server.server_close()


def test_native_stream_opt_in_preserves_wire_state_without_duplicate_usage():
    frames = [
        {"id": "fixture", "model": "fixture", "choices": [{"delta": {"content": "ok", "provider_state": "opaque"}}]},
        {"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {
            "prompt_tokens": 100, "completion_tokens": 2,
            "prompt_tokens_details": {"cached_tokens": 60, "cache_write_tokens": 30}}},
    ]
    body = _standard_chat_sse(frames)

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    server = _start_server(Handler)
    try:
        provider = sg.ProviderRuntime().openai_compat(
            "fixture", f"http://127.0.0.1:{server.server_port}/v1", "fixture-key", max_retries=0
        )

        async def consume(native):
            request = {"model": "fixture", "messages": [{"role": "user", "content": "hi"}]}
            if native:
                request["include_native_stream"] = True
            return [json.loads(value) async for value in provider.stream_json(json.dumps(request))]

        with pytest.raises(sg.SandhiProviderError) as refused:
            asyncio.run(consume(False))
        assert json.loads(str(refused.value))["code"] == "output_projection_error"
        assert json.loads(str(refused.value))["retryable"] is False
        for native in (True,):
            events = asyncio.run(consume(native))
            attachments = [event["frame"] for event in events if event["event"] == "native_frame"]
            assert len(attachments) == 4
            if native:
                assert all(frame["endpoint_family"] == "openai_chat_completions" for frame in attachments)
                assert '"provider_state": "opaque"' in attachments[0]["sse"]
                assert attachments[-1]["sse"] == "data: [DONE]\n\n"
            assert "".join(event["delta"] for event in events if event["event"] == "text_delta") == "ok"
            final = [event["usage"] for event in events if event["event"] == "usage" and event["usage"]["completeness"] == "final"]
            assert len(final) == 1
            assert [final[0][key] for key in ("tokens_in", "cache_read_tokens", "cache_creation_tokens", "tokens_out")] == [10, 60, 30, 2]
            assert events[-1]["event"] == "finish"
    finally:
        server.shutdown()
        server.server_close()


def test_explicit_cache_suppression_and_undeclared_automatic_intent_cross_real_binding():
    seen = []
    encoded = json.dumps({"id": "fixture", "model": "fixture", "content": [{"type": "text", "text": "ok"}],
                          "stop_reason": "end_turn", "usage": {"input_tokens": 2, "output_tokens": 1, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}}).encode()

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            seen.append(json.loads(self.rfile.read(int(self.headers["content-length"]))))
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

        def log_message(self, *_args):
            pass

    server = _start_server(Handler)
    try:
        provider = sg.ProviderRuntime().provider("anthropic", "fixture", "fixture-key",
            base_url=f"http://127.0.0.1:{server.server_port}", max_retries=0)

        async def run():
            request = {"model": "fixture", "messages": [{"role": "system", "content": "policy"},
                       {"role": "user", "content": "hello"}], "max_output_tokens": 16}
            await provider.complete_json(json.dumps(request))
            request["cache_intent"] = {"mode": "suppress_gateway"}
            await provider.complete_json(json.dumps(request))
            request["cache_intent"] = {"mode": "auto"}
            with pytest.raises(sg.SandhiProviderError, match="requires declared"):
                await provider.complete_json(json.dumps(request))

        asyncio.run(run())
        assert len(seen) == 2
        assert seen[0]["system"][0]["cache_control"] == {"type": "ephemeral"}
        assert "cache_control" not in seen[1]["system"][0]
        assert all("cache_intent" not in body and "compiled_cache" not in body for body in seen)
    finally:
        server.shutdown()
        server.server_close()


def test_contract_discovery_and_schemas():
    assert sg.wire_contract_version() == "1"
    assert (
        sg.provider_spec("kimi", "kimi-k3")["base_url"] == "https://api.moonshot.ai/v1"
    )
    descriptor = json.loads(sg.provider_descriptor_json("claude"))
    assert descriptor["slug"] == "anthropic"
    assert descriptor["endpoint_family"] == "anthropic_messages"
    assert all("encoding" not in model["thinking"] for model in descriptor["models"])
    schema = json.loads(sg.chat_contract_schema_json("chat-request.v1"))
    assert "cache_intent" in schema["properties"]
    assert "compiled_cache" not in schema["properties"]
    assert schema["title"] == "ChatRequestV1"


def test_catalog_serves_curated_model_data():
    """TD-0004: curated model facts for native + seeded compat vendors; no pricing."""
    anthropic = json.loads(sg.provider_models_json("anthropic"))
    fable = next(m for m in anthropic if m["id"] == "claude-fable-5")
    assert fable["max_input_tokens"] == 1_000_000
    assert "price" not in fable
    # Seeded compat vendors resolve through aliases too.
    grok = json.loads(sg.provider_models_json("grok"))
    assert any(m["id"] == "grok-4" for m in grok)
    for slug, expected in [
        ("deepseek", "deepseek-flash"),
        ("deepseek", "deepseek-v4-pro"),
        ("mistral", "mistral-large-latest"),
        ("zai", "glm-4.6"),
        ("zai", "glm-5.3-flash"),
        ("zai", "glm-5.4"),
        ("qwen", "qwen3-max"),
        ("groq", "llama-3.3-70b-versatile"),
        ("cerebras", "llama-3.3-70b"),
    ]:
        models = json.loads(sg.provider_models_json(slug))
        assert any(m["id"] == expected for m in models), slug
    deepseek = {model["id"]: model for model in json.loads(sg.provider_models_json("deepseek"))}
    for model_id, vision in [("deepseek-flash", True), ("deepseek-v4-pro", False)]:
        model = deepseek[model_id]
        assert model["max_input_tokens"] == 1_048_576
        assert model["max_output_tokens"] == 393_216
        assert model["capabilities"]["vision"] is vision
        assert model["capabilities"]["reasoning"] is True
        assert model["thinking"]["effort"]["values"] == ["low", "high", "max"]
        assert "encoding" not in model["thinking"]
        assert "reasoning_effort_values" not in model.get("extensions", {})
        assert "default_temperature" not in model
    # Z.AI GLM-5.3-Flash and GLM-5.4 are reasoning-only (docs.z.ai: "thinking.type
    # only supports enabled"): 1M context, 128K output, multimodal input.
    zai = {model["id"]: model for model in json.loads(sg.provider_models_json("zai"))}
    for model_id in ("glm-5.3-flash", "glm-5.4"):
        model = zai[model_id]
        assert model["max_input_tokens"] == 1_000_000
        assert model["max_output_tokens"] == 131_072
        assert model["capabilities"]["vision"] is True
        assert model["capabilities"]["reasoning"] is True
        # The sanitized projection omits a false `can_disable` entirely.
        assert model["thinking"].get("can_disable", False) is False
        assert model["thinking"]["effort"]["default"] == "max"
        assert "default_temperature" not in model
    # Aggregators stay empty (dynamic hosting catalogs -- live discovery).
    assert json.loads(sg.provider_models_json("openrouter")) == []
    # Self-hosted InferFlux: model ids are operator config server-side, never vendor facts.
    assert json.loads(sg.provider_models_json("inferflux")) == []
    with pytest.raises(KeyError):
        sg.provider_models_json("acme-unknown")


def test_contract_versions_are_surface_specific():
    assert sg.wire_contract_version() == "1"
    assert sg.chat_contract_version() == "1"


def test_parse_usage_keeps_cache_split_single_sourced():
    response = {
        "usage": {
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 60},
            "duration_ms": 418.293085,
            "time_to_first_token_ms": 30.605327,
        }
    }
    openai = sg.parse_usage(
        "openai",
        json.dumps(response),
    )
    assert openai == {
        "tokens_in": 40,
        "tokens_out": 20,
        "cache_creation_tokens": 0,
        "cache_read_tokens": 60,
        "cache_read_observation": {"status": "reported", "source": "origin_usage"},
        "reasoning_tokens": 0,
        "reasoning_included": True,
        "duration_ms": 418,
        "time_to_first_token_ms": 31,
    }

    gateway = sg.Gateway()
    gateway.add_virtual_key("vk", subject="alice", group="platform", upstream="openai")
    event = gateway.meter("vk", "openai", "m", json.dumps(response))
    assert event["duration_ms"] == 418
    assert event["duration_source"] == "origin"
    assert event["time_to_first_token_ms"] == 31
    assert event["time_to_first_token_source"] == "origin"


def test_persistent_typed_provider_complete_and_stream():
    complete_body = json.dumps(
        {
            "id": "r1",
            "model": "gpt-test",
            "choices": [{"message": {"content": "hello", "reasoning_content": "summary"}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 3,
                "prompt_tokens_details": {"cached_tokens": 4},
            },
        }
    ).encode()
    stream_body = _standard_chat_sse([{'choices': [{'delta': {'content': 'he'}, 'finish_reason': None}],
  'id': 'r2',
  'model': 'gpt-test'},
 {'choices': [{'delta': {}, 'finish_reason': 'stop'}],
  'id': 'r2',
  'model': 'gpt-test',
  'usage': {'completion_tokens': 3,
            'prompt_tokens': 10,
            'prompt_tokens_details': {'cached_tokens': 4}}}])

    class Handler(BaseHTTPRequestHandler):
        calls = 0

        def do_POST(self):  # noqa: N802
            Handler.calls += 1
            body = complete_body if Handler.calls == 1 else stream_body
            content_type = (
                "application/json" if Handler.calls == 1 else "text/event-stream"
            )
            self.send_response(200)
            self.send_header("content-type", content_type)
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    server = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        runtime = sg.ProviderRuntime()
        provider = runtime.openai_compat(
            "openai", f"http://127.0.0.1:{server.server_port}/v1", "key", max_retries=0
        )
        request = json.dumps(
            {
                "schema_version": "1",
                "include_native_response": False,
                "model": "gpt-test",
                "messages": [{"role": "user", "content": "hi"}],
            }
        )

        async def run():
            response = json.loads(await provider.complete_json(request))
            events = [
                json.loads(event) async for event in provider.stream_json(request)
            ]
            return response, events

        response, events = asyncio.run(run())
        assert provider.provider == "openai"
        assert response["output"]["content"] == "hello"
        assert response["output"]["reasoning"] == "summary"
        assert response["extensions"]["reasoning"] == "summary"
        assert "openai" not in response["extensions"]
        assert response["usage"]["tokens_in"] == 6
        assert response["usage"]["cache_read_observation"] == {
            "status": "reported", "source": "origin_usage"
        }
        usage = _assert_complete_openai_stream(events, cached=True)
        assert usage["cache_read_observation"] == response["usage"]["cache_read_observation"]
        assert (usage["tokens_in"], usage["tokens_out"], usage["cache_read_tokens"]) == (6, 3, 4)
        assert Handler.calls == 2
    finally:
        server.shutdown()


def test_per_call_wire_headers_ride_and_cannot_override_the_credential():
    """TD-0022 D1: wire_headers_json is per-call (turn-scoped step ids) and stripped of
    transport-owned names — an Authorization override attempt must never reach the wire."""

    seen_headers: list[dict] = []
    complete_body = json.dumps(
        {
            "id": "r1",
            "model": "gpt-test",
            "choices": [{"message": {"content": "hello"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 3},
        }
    ).encode()
    stream_body = _standard_chat_sse([{'choices': [{'delta': {'content': 'he'}, 'finish_reason': None}],
  'id': 'r2',
  'model': 'gpt-test'},
 {'choices': [{'delta': {}, 'finish_reason': 'stop'}],
  'id': 'r2',
  'model': 'gpt-test',
  'usage': {'completion_tokens': 3, 'prompt_tokens': 10}}])

    class Handler(BaseHTTPRequestHandler):
        calls = 0

        def do_POST(self):  # noqa: N802
            Handler.calls += 1
            seen_headers.append(dict(self.headers.items()))
            body = complete_body if Handler.calls == 1 else stream_body
            content_type = (
                "application/json" if Handler.calls == 1 else "text/event-stream"
            )
            self.send_response(200)
            self.send_header("content-type", content_type)
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    server = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        runtime = sg.ProviderRuntime()
        provider = runtime.openai_compat(
            "openai", f"http://127.0.0.1:{server.server_port}/v1", "real-key", max_retries=0
        )
        request = json.dumps(
            {
                "schema_version": "1",
                "model": "gpt-test",
                "messages": [{"role": "user", "content": "hi"}],
            }
        )
        wire_headers = {
            "x-sandhi-run-id": "run-9",
            "x-sandhi-step-id": "step-7",
            "authorization": "Bearer attacker",  # must be stripped
        }

        async def run():
            complete = json.loads(
                await provider.complete_json(request, json.dumps(wire_headers))
            )
            stream = [
                json.loads(event)
                async for event in provider.stream_json(request, json.dumps(wire_headers))
            ]
            return complete, stream

        response, events = asyncio.run(run())
        assert response["output"]["content"] == "hello"
        usage = _assert_complete_openai_stream(events)
        assert (usage["tokens_in"], usage["tokens_out"]) == (10, 3)
        # Both calls carried the per-call headers; the credential override never landed.
        for sent in seen_headers[:2]:
            sent = {name.lower(): value for name, value in sent.items()}
            assert sent["x-sandhi-run-id"] == "run-9"
            assert sent["x-sandhi-step-id"] == "step-7"
            assert sent["authorization"] == "Bearer real-key"
    finally:
        server.shutdown()


def test_static_headers_json_reaches_all_four_families():
    """TD-0022 D3: the STATIC headers_json (handle construction) reaches the
    anthropic/gemini/cohere/ollama dispatch branches too — gateway consumers stamp
    x-sandhi-run-id/x-sandhi-session there. Before this, those four branches silently
    dropped the argument (victor gateway mode lost run-tree attribution for every
    non-OpenAI family)."""
    from http.server import BaseHTTPRequestHandler, HTTPServer

    seen: list[dict] = []
    # Per-dialect minimal success bodies (path-keyed).
    bodies = {
        "/v1/messages": {"id": "m1", "type": "message", "role": "assistant",
                         "content": [{"type": "text", "text": "ok"}],
                         "usage": {"input_tokens": 2, "output_tokens": 1, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}},
        "/models/gemini-x:generateContent": {
            "candidates": [{"content": {"parts": [{"text": "ok"}]}}],
            "usageMetadata": {"promptTokenCount": 2, "candidatesTokenCount": 1}},
        "/v2/chat": {"id": "r1", "message": {"content": [{"type": "text", "text": "ok"}]},
                     "finish_reason": "COMPLETE",
                     "usage": {"tokens": {"input_tokens": 2, "output_tokens": 1},
                               "billed_units": {"input_tokens": 1, "output_tokens": 0}}},
        "/api/chat": {"message": {"role": "assistant", "content": "ok"}, "done": True,
                      "done_reason": "stop", "prompt_eval_count": 2, "eval_count": 1},
    }

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):  # noqa: N802
            seen.append((self.path, {k.lower(): v for k, v in self.headers.items()}))
            body = json.dumps(bodies[self.path]).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    server = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_port}"
    try:
        runtime = sg.ProviderRuntime()
        statics = json.dumps({"x-sandhi-run-id": "run-static"})
        cases = [
            ("anthropic", {"schema_version": "1", "model": "claude-test",
                           "max_output_tokens": 8,
                           "messages": [{"role": "user", "content": "hi"}]}),
            ("gemini", {"schema_version": "1", "model": "gemini-x",
                        "messages": [{"role": "user", "content": "hi"}]}),
            ("cohere", {"schema_version": "1", "model": "command-r",
                        "messages": [{"role": "user", "content": "hi"}]}),
            ("ollama", {"schema_version": "1", "model": "llama3",
                        "messages": [{"role": "user", "content": "hi"}]}),
        ]
        async def run_all():
            for slug, request in cases:
                provider = runtime.provider(
                    slug, request["model"], "k", base_url=base,
                    headers_json=statics, max_retries=0,
                )
                await provider.complete_json(json.dumps(request))

        asyncio.run(run_all())
        paths = [p for p, _ in seen]
        for slug, path in [("anthropic", "/v1/messages"), ("gemini", "/models/gemini-x:generateContent"),
                           ("cohere", "/v2/chat"), ("ollama", "/api/chat")]:
            assert path in paths, f"{slug}: no request hit {path}"
        for path, headers in seen:
            assert headers.get("x-sandhi-run-id") == "run-static", f"{path}: static header missing"
    finally:
        server.shutdown()


def test_typed_request_validation_fails_before_http():
    provider = sg.ProviderRuntime().openai_compat(
        "openai", "http://127.0.0.1:1/v1", "key"
    )
    with pytest.raises(ValueError, match="tool message requires"):
        provider.complete_json(
            json.dumps(
                {
                    "model": "m",
                    "messages": [
                        {"role": "tool", "content": "missing", "tool_call_id": ""}
                    ],
                }
            )
        )


def test_anthropic_bearer_auth_crosses_typed_ffi_without_api_key_header():
    response_body = json.dumps(
        {
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-test",
            "content": [{"type": "text", "text": "ok"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 2, "output_tokens": 1, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0},
        }
    ).encode()

    class Handler(BaseHTTPRequestHandler):
        headers_seen = None

        def do_POST(self):  # noqa: N802
            Handler.headers_seen = self.headers
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(response_body)))
            self.end_headers()
            self.wfile.write(response_body)

        def log_message(self, *_args):
            pass

    server = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        provider = sg.ProviderRuntime().provider(
            "anthropic",
            "claude-test",
            "oauth-token",
            base_url=f"http://127.0.0.1:{server.server_port}",
            max_retries=0,
            auth_scheme="bearer",
        )
        request = json.dumps(
            {
                "model": "claude-test",
                "messages": [{"role": "user", "content": "hi"}],
                "max_output_tokens": 16,
            }
        )

        async def complete():
            return await provider.complete_json(request)

        response = json.loads(asyncio.run(complete()))

        assert response["output"]["content"] == "ok"
        assert Handler.headers_seen["authorization"] == "Bearer oauth-token"
        assert Handler.headers_seen.get("x-api-key") is None
    finally:
        server.shutdown()


def test_gemini_bearer_auth_crosses_typed_ffi_without_api_key_header():
    response_body = json.dumps(
        {
            "candidates": [{"content": {"parts": [{"text": "ok"}]}}],
            "usageMetadata": {"promptTokenCount": 2, "candidatesTokenCount": 1},
        }
    ).encode()

    class Handler(BaseHTTPRequestHandler):
        headers_seen = None

        def do_POST(self):  # noqa: N802
            Handler.headers_seen = self.headers
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(response_body)))
            self.end_headers()
            self.wfile.write(response_body)

        def log_message(self, *_args):
            pass

    server = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        provider = sg.ProviderRuntime().provider(
            "gemini",
            "gemini-test",
            "adc-token",
            base_url=f"http://127.0.0.1:{server.server_port}",
            max_retries=0,
            auth_scheme="bearer",
        )
        request = json.dumps(
            {
                "model": "gemini-test",
                "messages": [{"role": "user", "content": "hi"}],
            }
        )

        async def complete():
            return await provider.complete_json(request)

        response = json.loads(asyncio.run(complete()))

        assert response["output"]["content"] == "ok"
        assert Handler.headers_seen["authorization"] == "Bearer adc-token"
        assert Handler.headers_seen.get("x-goog-api-key") is None
    finally:
        server.shutdown()


def test_responses_protocol_is_explicit_and_item_shaped_across_typed_ffi():
    response_body = json.dumps(
        {
            "id": "resp_1",
            "model": "gpt-test",
            "status": "completed",
            "output": [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "ok"}],
                }
            ],
            "usage": {
                "input_tokens": 12,
                "output_tokens": 3,
                "input_tokens_details": {"cached_tokens": 2},
                "output_tokens_details": {"reasoning_tokens": 1},
            },
        }
    ).encode()

    class Handler(BaseHTTPRequestHandler):
        request_body = None
        path_seen = None
        headers_seen = None

        def do_POST(self):  # noqa: N802
            Handler.path_seen = self.path
            Handler.headers_seen = self.headers
            Handler.request_body = json.loads(
                self.rfile.read(int(self.headers["content-length"]))
            )
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(response_body)))
            self.end_headers()
            self.wfile.write(response_body)

        def log_message(self, *_args):
            pass

    server = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        provider = sg.ProviderRuntime().provider(
            "openai",
            "gpt-test",
            "oauth-token",
            base_url=f"http://127.0.0.1:{server.server_port}/v1",
            protocol="responses",
            headers_json=json.dumps({"originator": "victor"}),
            max_retries=0,
        )
        request = json.dumps(
            {
                "model": "gpt-test",
                "messages": [{"role": "user", "content": "hi"}],
            }
        )

        async def complete():
            return await provider.complete_json(request)

        response = json.loads(asyncio.run(complete()))
        assert Handler.path_seen == "/v1/responses"
        assert Handler.headers_seen["authorization"] == "Bearer oauth-token"
        assert Handler.headers_seen["originator"] == "victor"
        assert Handler.request_body["input"][0]["type"] == "message"
        assert "messages" not in Handler.request_body
        assert response["output"]["content"] == "ok"
        assert response["usage"]["tokens_in"] == 10
        assert response["usage"]["cache_read_tokens"] == 2
        assert response["usage"]["reasoning_tokens"] == 1
    finally:
        server.shutdown()


def test_chatgpt_responses_profile_aggregates_required_upstream_stream():
    stream_body = (
        'data: {"type":"response.created","response":{"id":"resp_1","model":"gpt-test"}}\n\n'
        'data: {"type":"response.output_text.delta","delta":"ok"}\n\n'
        'data: {"type":"response.completed","response":{"id":"resp_1","model":"gpt-test","status":"completed","output":[{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],"usage":{"input_tokens":4,"output_tokens":1}}}\n\n'
    ).encode()

    class Handler(BaseHTTPRequestHandler):
        request_body = None

        def do_POST(self):  # noqa: N802
            Handler.request_body = json.loads(
                self.rfile.read(int(self.headers["content-length"]))
            )
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("content-length", str(len(stream_body)))
            self.end_headers()
            self.wfile.write(stream_body)

        def log_message(self, *_args):
            pass

    server = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        provider = sg.ProviderRuntime().provider(
            "openai",
            "gpt-test",
            "oauth-token",
            base_url=f"http://127.0.0.1:{server.server_port}",
            protocol="chatgpt_responses",
            max_retries=0,
        )
        request = json.dumps(
            {
                "model": "gpt-test",
                "messages": [
                    {"role": "developer", "content": "be precise"},
                    {"role": "user", "content": "hi"},
                ],
                "temperature": 0.5,
                "max_output_tokens": 20,
            }
        )

        async def complete():
            return await provider.complete_json(request)

        response = json.loads(asyncio.run(complete()))
        assert response["output"]["content"] == "ok"
        assert response["usage"]["completeness"] == "final"
        assert response["usage"]["attempts"] == 1
        assert Handler.request_body["instructions"] == "be precise"
        assert Handler.request_body["store"] is False
        assert Handler.request_body["stream"] is True
        assert "temperature" not in Handler.request_body
        assert "max_output_tokens" not in Handler.request_body
    finally:
        server.shutdown()


def test_raw_provider_transport_surface_is_not_exported():
    for obsolete in ("complete", "stream", "register_provider", "ByteStreamIter"):
        assert not hasattr(sg, obsolete)


def test_gateway_attributes_enforces_and_records_budget():
    gateway = sg.Gateway()
    gateway.add_virtual_key(
        "vk_alice", subject="alice", group="platform", upstream="anthropic"
    )
    gateway.set_budget("group:platform", 1000)
    event = gateway.meter(
        "vk_alice",
        "anthropic",
        "claude-x",
        json.dumps(
            {
                "usage": {
                    "input_tokens": 220,
                    "output_tokens": 80,
                    "cache_creation_input_tokens": 10,
                    "cache_read_input_tokens": 40,
                }
            }
        ),
        session_id="conv_7",
    )
    assert event["subject_id"] == "alice"
    assert event["group_id"] == "platform"
    assert event["session_id"] == "conv_7"
    # ADR-0005 D4 billable: 220 fresh in + 10 cache-write + 40 cache-read + 80 out.
    # The narrow in+out reading was 300, i.e. less than the proxy charges for this call.
    assert gateway.spent("group:platform") == 350
    assert gateway.check_budget("group:platform", 701) is False


# ---------------------------------------------------------------------------
# Provider dispatch + openai_responses factory + FFI-seam validation. Handle
# construction is pure (no network), so these exercise every branch offline.
# ---------------------------------------------------------------------------


def test_provider_factory_dispatches_every_named_backend():
    runtime = sg.ProviderRuntime()
    for provider, model in [
        ("anthropic", "claude-test"),
        ("claude", "claude-test"),
        ("gemini", "gemini-1.5-pro"),
        ("google", "gemini-1.5-pro"),
        ("cohere", "command-r"),
        ("ollama", "llama3"),
    ]:
        handle = runtime.provider(provider, model, "key", max_retries=0)
        assert isinstance(handle.provider, str)
        assert len(handle.provider) > 0

    # Default + explicit api_key auth scheme both valid for Anthropic.
    assert runtime.provider("anthropic", "claude-test", "k", max_retries=0).provider
    assert runtime.provider(
        "anthropic", "claude-test", "k", max_retries=0, auth_scheme="api_key"
    ).provider


def test_provider_routes_openai_compat_and_responses_escape_hatches():
    runtime = sg.ProviderRuntime()
    # Unknown provider WITH a base_url → openai_compat escape hatch (slug echoed back verbatim).
    custom = runtime.provider(
        "acme", "m", "key", base_url="https://example.test/v1", max_retries=0
    )
    assert custom.provider == "acme"

    # Known catalog provider WITHOUT a base_url → known_openai_compat resolves the spec.
    known = runtime.provider("deepseek", "deepseek-chat", "key", max_retries=0)
    assert known.provider == "deepseek"

    # Self-hosted InferFlux is a first-class catalog slug (ADR-0008): no base_url needed,
    # the spec default (http://127.0.0.1:8080/v1) resolves.
    inferflux = runtime.provider("inferflux", "llama3-8b", "local-key", max_retries=0)
    assert inferflux.provider == "inferflux"

    # openai_responses() direct factory.
    responses = runtime.openai_responses(
        "openai", "https://example.test/v1", "token", max_retries=0
    )
    assert responses.provider == "openai"

    # Responses protocol via provider() resolves a known catalog provider's base_url when omitted.
    via_provider = runtime.provider(
        "deepseek", "deepseek-chat", "key", max_retries=0, protocol="responses"
    )
    assert via_provider.provider == "deepseek"


def test_provider_rejects_invalid_dispatch_inputs_at_the_ffi_seam():
    runtime = sg.ProviderRuntime()
    # Unsupported auth_scheme value.
    with pytest.raises(ValueError, match="auth_scheme"):
        runtime.provider("anthropic", "m", "k", max_retries=0, auth_scheme="bogus")
    # bearer for a non-scheme family is a NO-OP (its default IS Bearer) — accepted,
    # not rejected (TD-0008 rule 5). Only a contradictory scheme is an error.
    handle = runtime.provider(
        "openai",
        "m",
        "k",
        base_url="https://e.test/v1",
        max_retries=0,
        auth_scheme="bearer",
    )
    assert handle.provider == "openai"
    with pytest.raises(ValueError, match="Anthropic"):
        runtime.provider(
            "openai",
            "m",
            "k",
            base_url="https://e.test/v1",
            max_retries=0,
            auth_scheme="api_key",
        )
    # Unsupported protocol value.
    with pytest.raises(ValueError, match="protocol"):
        runtime.provider("openai", "m", "k", max_retries=0, protocol="bogus")
    # Responses protocol + unknown provider + no base_url.
    with pytest.raises(ValueError, match="base_url"):
        runtime.provider("acme", "m", "k", max_retries=0, protocol="responses")
    # Unknown catalog provider without a base_url under chat_completions.
    with pytest.raises(ValueError, match="unknown catalog provider"):
        runtime.provider("acme", "m", "k", max_retries=0)
    # Malformed headers JSON.
    with pytest.raises(ValueError, match="headers"):
        runtime.openai_compat(
            "openai", "https://e.test/v1", "k", headers_json="not-json"
        )


def test_contract_discovery_error_branches():
    # provider_spec: KeyError on an unknown provider; None model returns the default base_url.
    assert sg.provider_spec("kimi")["base_url"]  # None-model branch
    with pytest.raises(KeyError):
        sg.provider_spec("acme-unknown")
    # provider_descriptor_json: KeyError on unknown provider.
    with pytest.raises(KeyError):
        sg.provider_descriptor_json("acme-unknown")
    # chat_contract_schema_json: accepts the full filename and raises KeyError on unknown.
    by_full_name = json.loads(
        sg.chat_contract_schema_json("chat-request.v1.schema.json")
    )
    assert by_full_name["title"] == "ChatRequestV1"
    with pytest.raises(KeyError):
        sg.chat_contract_schema_json("nope.v1")


def _complete_error_handler():
    """A handler that always returns HTTP 500, capturing nothing."""
    body = json.dumps({"error": "boom"}).encode()

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):  # noqa: N802
            self.send_response(500)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    return Handler


def test_complete_json_surfaces_upstream_error_as_typed_descriptor():
    server = _start_server(_complete_error_handler())
    try:
        provider = sg.ProviderRuntime().openai_compat(
            "openai", f"http://127.0.0.1:{server.server_port}/v1", "key", max_retries=0
        )
        request = json.dumps(
            {"model": "gpt-test", "messages": [{"role": "user", "content": "hi"}]}
        )

        async def complete():
            return await provider.complete_json(request)

        with pytest.raises(Exception):  # typed ProviderError → RuntimeError JSON
            asyncio.run(complete())
    finally:
        server.shutdown()


def test_stream_json_surfaces_upstream_error_via_async_iteration():
    server = _start_server(_complete_error_handler())
    try:
        provider = sg.ProviderRuntime().openai_compat(
            "openai", f"http://127.0.0.1:{server.server_port}/v1", "key", max_retries=0
        )
        request = json.dumps(
            {"model": "gpt-test", "messages": [{"role": "user", "content": "hi"}]}
        )

        async def stream():
            return [json.loads(event) async for event in provider.stream_json(request)]

        with pytest.raises(Exception):
            asyncio.run(stream())
    finally:
        server.shutdown()


# ---------------------------------------------------------------------------
# Gateway: meter() (parse-driven), check_budget, events(), custom host parser
# (register_parser), meter_tokens, JSONL sink, group-less scope, and error paths.
# ---------------------------------------------------------------------------


def test_gateway_meter_parses_attributes_records_and_lists_events():
    gateway = sg.Gateway()
    gateway.add_virtual_key(
        "vk_alice", subject="alice", group="platform", upstream="anthropic"
    )
    gateway.set_budget("group:platform", 1000)

    event = gateway.meter(
        "vk_alice",
        "anthropic",
        "claude-x",
        json.dumps(
            {
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "cache_creation_input_tokens": 5,
                    "cache_read_input_tokens": 10,
                }
            }
        ),
        session_id="conv_1",
        route="router",
    )
    assert event["subject_id"] == "alice"
    assert event["group_id"] == "platform"
    assert event["session_id"] == "conv_1"
    assert event["route"] == "router"
    assert event["provider"] == "anthropic"
    assert event["usage_completeness"] == "final"
    assert event["backend"] == "external"
    # 100 fresh in + 5 cache-write + 10 cache-read + 20 out (D4); narrow read 120.
    assert gateway.spent("group:platform") == 135

    # Within/over budget (135 spent of 1000 → 865 remaining).
    assert gateway.check_budget("group:platform", 864) is True
    assert gateway.check_budget("group:platform", 866) is False

    listed = gateway.events()
    assert len(listed) == 1
    assert listed[0]["request_id"] == event["request_id"]

    # Unknown virtual key → KeyError; bad JSON → ValueError.
    with pytest.raises(KeyError):
        gateway.meter("ghost", "openai", "m", json.dumps({}))
    with pytest.raises(ValueError):
        gateway.meter("vk_alice", "openai", "m", "{not json")


def test_gateway_custom_parser_overrides_builtin_and_supports_partial_dicts():
    gateway = sg.Gateway()
    gateway.add_virtual_key("vk_custom", subject="custom")

    calls = []

    def my_parser(response_json):
        calls.append(response_json)
        # Missing keys → parsed_from_pyobj defaults them to 0.
        return {"tokens_in": 50, "tokens_out": 7}

    gateway.register_parser("exotic", my_parser)
    event = gateway.meter("vk_custom", "exotic", "ex-1", json.dumps({"any": "shape"}))
    assert calls and calls[0] == json.dumps({"any": "shape"})
    assert event["tokens_in"] == 50
    assert event["tokens_out"] == 7
    assert event["cache_creation_tokens"] == 0  # missing-key default
    # Group-less key records against the vk:* scope.
    assert gateway.spent("vk:vk_custom") == 57

    # A custom parser that raises → ValueError.
    def bad_parser(_response_json):
        raise RuntimeError("nope")

    gateway.register_parser("broken", bad_parser)
    with pytest.raises(ValueError, match="custom parser"):
        gateway.meter("vk_custom", "broken", "x", "{}")


def test_gateway_meter_tokens_and_jsonl_sink_round_trip():
    sink = tempfile.NamedTemporaryFile(
        prefix="sandhi-sink-", suffix=".jsonl", delete=False
    )
    sink.close()
    os.unlink(sink.name)  # let the binding recreate it
    try:
        gateway = sg.Gateway(sink.name)
        gateway.add_virtual_key("vk_solo", subject="solo", upstream="openai")
        gateway.set_budget("vk:vk_solo", 1000)
        event = gateway.meter_tokens(
            "vk_solo", "openai", "gpt-test", 10, 5, session_id="s"
        )
        assert event["subject_id"] == "solo"
        assert event["group_id"] is None
        assert gateway.check_budget("vk:vk_solo", 1) is True
        assert gateway.check_budget("vk:vk_solo", 1000) is False

        with open(sink.name) as fh:
            lines = [ln for ln in fh.read().splitlines() if ln.strip()]
        assert len(lines) == 1
        assert json.loads(lines[0])["subject_id"] == "solo"
    finally:
        if os.path.exists(sink.name):
            os.unlink(sink.name)


# ---------------------------------------------------------------------------
# Gateway.usage_snapshot_json (TD-0009 P2): the in-process aggregate surface.
# The corpus is shared with the Node suite so the two cannot drift.
# ---------------------------------------------------------------------------

PARITY_FIXTURE = (
    pathlib.Path(__file__).resolve().parents[2] / "fixtures/usage-snapshot-parity.json"
)


def _parity_corpus():
    with open(PARITY_FIXTURE) as fh:
        return json.load(fh)


def _drive(gateway, corpus):
    for key in corpus["virtual_keys"]:
        gateway.add_virtual_key(
            key["id"],
            subject=key["subject"],
            group=key["group"],
            upstream=key["upstream"],
        )
    for call in corpus["calls"]:
        gateway.meter_tokens(
            call["virtual_key"],
            call["provider"],
            call["model"],
            call["tokens_in"],
            call["tokens_out"],
            call["cache_creation_tokens"],
            call["cache_read_tokens"],
            session_id=call["session_id"],
        )


def test_usage_snapshot_matches_the_cross_language_parity_corpus():
    """Byte-identical to the fixture the Node suite asserts against (TD-0009 D6/P2)."""
    corpus = _parity_corpus()
    gateway = sg.Gateway()
    _drive(gateway, corpus)

    for dimension, expected in corpus["expected_json"].items():
        assert gateway.usage_snapshot_json(dimension) == expected, dimension

    # Aliases resolve through the one core parser, so `key`/`virtual_key` and
    # `subject`/`user` cannot mean different things here than at /admin/usage?by=.
    assert gateway.usage_snapshot_json("virtual_key") == corpus["expected_json"]["key"]
    assert gateway.usage_snapshot_json("user") == corpus["expected_json"]["subject"]
    assert gateway.usage_snapshot_json(" TOTAL ") == corpus["expected_json"]["total"]

    # Neutral units only (ADR-0001): no dollars anywhere in the aggregate.
    rows = json.loads(gateway.usage_snapshot_json("subject"))
    assert rows[0]["key"] == "bob"  # ranked by billable tokens, busiest first
    assert all("cost" not in r and "price" not in r for r in rows)
    # No call reported a duration, so latency is absent rather than zeroed.
    assert all("latency" not in r for r in rows)

    with pytest.raises(ValueError, match="unknown usage dimension"):
        gateway.usage_snapshot_json("cost")


def test_usage_snapshot_cap_folds_overflow_and_keeps_the_total_exact():
    """TD-0009 D2: the cap loses per-key detail, never the sum."""
    corpus = _parity_corpus()["overflow"]
    key = corpus["virtual_key"]
    gateway = sg.Gateway()
    gateway.add_virtual_key(
        key["id"], subject=key["subject"], group=key["group"], upstream=key["upstream"]
    )
    for session in corpus["sessions"]:
        gateway.meter_tokens(
            key["id"],
            corpus["provider"],
            corpus["model"],
            corpus["tokens_in"],
            corpus["tokens_out"],
            session_id=session,
        )

    capped = gateway.usage_snapshot_json("session", corpus["cap"])
    assert capped == corpus["expected_session_json"]
    rows = json.loads(capped)
    # cap distinct keys survive; everything after them lands in one honest bucket.
    assert len(rows) == corpus["cap"] + 1
    overflow = next(r for r in rows if r["key"] == "(overflow)")
    assert overflow["calls"] == len(corpus["sessions"]) - corpus["cap"]

    # The sum is exact under eviction: rows still add up to the grand total.
    total = json.loads(gateway.usage_snapshot_json("total"))
    assert gateway.usage_snapshot_json("total") == corpus["expected_total_json"]
    assert total[0]["billable_tokens"] == corpus["expected_total_billable"]
    assert (
        sum(r["billable_tokens"] for r in rows) == corpus["expected_total_billable"]
    )
    assert sum(r["calls"] for r in rows) == len(corpus["sessions"])

    # Uncapped, every session keeps its own row.
    uncapped = json.loads(gateway.usage_snapshot_json("session"))
    assert [r["key"] for r in uncapped] == corpus["sessions"]
    assert all(r["key"] != "(overflow)" for r in uncapped)


def test_parse_usage_exercises_every_builtin_provider_parser():
    anthropic = sg.parse_usage(
        "anthropic", json.dumps({"usage": {"input_tokens": 7, "output_tokens": 3}})
    )
    assert anthropic == {
        "tokens_in": 7,
        "tokens_out": 3,
        "cache_creation_tokens": 0,
        "cache_read_tokens": 0,
        "cache_read_observation": {"status": "absent", "source": "origin_usage"},
        "reasoning_tokens": 0,
        "reasoning_included": True,
        "duration_ms": None,
        "time_to_first_token_ms": None,
    }
    # Remaining parsers are selected by slug; missing fields default to zero via unwrap_or_default,
    # so a minimal body still exercises each match arm.
    for provider in [
        "gemini",
        "cohere",
        "ollama",
        "bedrock",
        "openai_responses",
        "responses",
    ]:
        got = sg.parse_usage(provider, json.dumps({}))
        assert got == {
            "tokens_in": 0,
            "tokens_out": 0,
            "cache_creation_tokens": 0,
            "cache_read_tokens": 0,
            "cache_read_observation": {"status": "absent", "source": "origin_usage"},
            "reasoning_tokens": 0,
            "reasoning_included": None,
            "duration_ms": None,
            "time_to_first_token_ms": None,
        }
    with pytest.raises(ValueError):
        sg.parse_usage("openai", "{nope")


def test_sandhi_provider_error_is_typed_runtime_error():
    """Consumers must be able to branch on the typed class, not string-sniff.

    The message contract: a serialized ProviderErrorV1 JSON payload.
    Subclassing RuntimeError keeps pre-typed consumers working unchanged.
    """
    import sandhi_gateway as sg

    assert hasattr(sg, "SandhiProviderError")
    assert issubclass(sg.SandhiProviderError, RuntimeError)


def test_bearer_auth_scheme_is_a_noop_for_openai_family():
    """A semantically-satisfied request is accepted, not rejected (TD-0008 rule 5).

    Gateway callers (victor TD-0003 P3) present virtual keys as bearer without
    knowing which family they front; Bearer IS the openai-family default.
    Construction-only: no network involved.
    """
    rt = sg.ProviderRuntime()
    handle = rt.provider(
        "openai", "gpt-test", "vk_virtual", base_url="http://127.0.0.1:9", auth_scheme="bearer"
    )
    assert handle.provider == "openai"


def test_contradictory_auth_scheme_still_rejected_with_explanation():
    rt = sg.ProviderRuntime()
    with pytest.raises(ValueError) as excinfo:
        rt.provider(
            "openai", "gpt-test", "key", base_url="http://127.0.0.1:9", auth_scheme="api_key"
        )
    message = str(excinfo.value)
    assert "api_key" in message
    assert "no-op" in message  # the error teaches the contract
def test_separate_reasoning_survives_event_and_aggregate():
    import sandhi_gateway as sg
    gateway = sg.Gateway()
    gateway.add_virtual_key("vk_reason", subject="alice", group="reason", upstream="gemini")
    for thoughts in [25, 40, 90]:
        event = gateway.meter("vk_reason", "gemini", "m", json.dumps({"usageMetadata": {
            "promptTokenCount": 100, "candidatesTokenCount": 40, "thoughtsTokenCount": thoughts,
        }}))
        assert event["reasoning_tokens"] == thoughts
        assert event["reasoning_included"] is False
    assert gateway.spent("group:reason") == 140 * 3 + 25 + 40 + 90


@pytest.mark.parametrize("thoughts", [0, 25, 40, 90])
@pytest.mark.parametrize("provider,included", [("gemini", False), ("openai", True)])
def test_parse_usage_reasoning_survives_custom_parser_roundtrip(provider, included, thoughts):
    body = (
        {"usageMetadata": {
            "promptTokenCount": 100,
            "candidatesTokenCount": 40,
            "thoughtsTokenCount": thoughts,
        }}
        if provider == "gemini" else
        {"usage": {
            "prompt_tokens": 100,
            "completion_tokens": 40,
            "completion_tokens_details": {"reasoning_tokens": thoughts},
        }}
    )
    response_json = json.dumps(body)
    parsed = sg.parse_usage(provider, response_json)
    assert parsed["reasoning_tokens"] == thoughts
    assert parsed["reasoning_included"] is included

    gateway = sg.Gateway()
    gateway.add_virtual_key("vk_alias", subject="alice", group="alias", upstream="alias")
    gateway.register_parser("alias", lambda response: sg.parse_usage(provider, response))
    event = gateway.meter("vk_alias", "alias", "m", response_json)
    assert event["reasoning_tokens"] == (thoughts or None)
    assert event["reasoning_included"] is included
    assert gateway.spent("group:alias") == 140 + (0 if included else thoughts)


def test_stream_setup_timeout_kwarg_bounds_time_to_first_byte():
    """The stream-setup knob is configurable per handle through this binding.

    A server that stalls before response headers is a slow-but-healthy prefill
    stand-in: with a tiny ``stream_setup_timeout_secs`` the stream call must fail
    fast with a typed timeout, while the same server under the default (90s)
    setup budget must complete normally.
    """

    class SlowHeaders(BaseHTTPRequestHandler):
        def do_POST(self):  # noqa: N802
            time.sleep(0.6)
            body = _standard_chat_sse([{'choices': [{'delta': {'content': 'he'}, 'finish_reason': None}],
  'id': 'r1',
  'model': 'gpt-test'},
 {'choices': [{'delta': {}, 'finish_reason': 'stop'}], 'id': 'r1', 'model': 'gpt-test'},
 {'choices': [], 'usage': {'completion_tokens': 1, 'prompt_tokens': 2}}])
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    server = HTTPServer(("127.0.0.1", 0), SlowHeaders)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        runtime = sg.ProviderRuntime()
        base = f"http://127.0.0.1:{server.server_port}/v1"
        request = json.dumps(
            {
                "schema_version": "1",
                "model": "gpt-test",
                "messages": [{"role": "user", "content": "hi"}],
            }
        )

        tight = runtime.openai_compat(
            "openai", base, "key", max_retries=0, stream_setup_timeout_secs=0.1
        )

        async def run_tight():
            async for _event in tight.stream_json(request):  # pragma: no cover
                pass

        start = time.monotonic()
        with pytest.raises(sg.SandhiProviderError) as caught:
            asyncio.run(run_tight())
        assert time.monotonic() - start < 5, "the tight setup budget must fail fast"
        payload = json.loads(str(caught.value))
        assert payload["code"] == "timeout"
        assert caught.value.__class__.__name__ == "SandhiProviderError"

        default = runtime.openai_compat("openai", base, "key", max_retries=0)

        async def run_default():
            return [json.loads(e) async for e in default.stream_json(request)]

        events = asyncio.run(run_default())
        assert any(event["event"] == "finish" for event in events)
    finally:
        server.shutdown()
