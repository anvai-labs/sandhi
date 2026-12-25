"""The interpreter must not finalize while a Rust thread can still touch Python objects.

The crash this prevents is rare (about 1 exit in 1,000 on a quiet machine), so these tests check
the barrier itself: an `atexit` hook registered before the import runs after Sandhi's, and must
find no work left.
"""

import contextlib
import os
import socket
import subprocess
import sys
import textwrap
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

CHILD = """
import asyncio, atexit, json, os, sys, threading, time

def report():
    print("left", sg._pending_completions(), "slow" if time.monotonic() - began > 1.5 else "prompt")
    try:
        loop.run_until_complete(call())
    except RuntimeError as error:
        print("refused" if "interpreter exits" in str(error) else repr(error))

def close_stream():
    async def close():
        return await stream.aclose()
    print("closed", loop.run_until_complete(close()))

if sys.argv[3] == "report":
    atexit.register(report)
elif sys.argv[3] == "close":
    atexit.register(close_stream)
import sandhi_gateway as sg

def before():
    global began
    began = time.monotonic()
    print("busy" if sg._pending_completions() else "idle")

atexit.register(before)
handle = sg.ProviderRuntime().openai_compat("openai", sys.argv[1], "synthetic", max_retries=0)
neutral = json.dumps({"model": "fixture", "messages": [
    {"role": "user", "content": [{"type": "text", "text": "ping"}]}]})
native = json.dumps({"model": "fixture", "messages": [{"role": "user", "content": "ping"}]})
calls = {
    "complete_json": lambda: handle.complete_json(neutral),
    "complete_sdk_json": lambda: handle.complete_sdk_json("openai_chat", native),
    "stream_json": lambda: anext(handle.stream_json(neutral)),
    "stream_sdk_json": lambda: anext(handle.stream_sdk_json("openai_chat", native)),
}

async def call():
    return await calls[sys.argv[2]]()

loop = asyncio.new_event_loop()
"""


@contextlib.contextmanager
def silent_origin():
    """Accepts connections and never answers."""
    with socket.create_server(("127.0.0.1", 0)) as server:
        yield f"http://127.0.0.1:{server.getsockname()[1]}"


@contextlib.contextmanager
def failing_origin():
    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            self.rfile.read(int(self.headers["content-length"]))
            self.send_response(401)
            self.send_header("content-length", "0")
            self.end_headers()

        def log_message(self, *_args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            yield f"http://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()


def run(url, call, body, report="report"):
    env = {key: value for key, value in os.environ.items() if not key.lower().endswith("_proxy")}
    result = subprocess.run(
        [sys.executable, "-c", CHILD + textwrap.dedent(body), url, call, report],
        env=env, capture_output=True, text=True, timeout=30,
    )
    assert (result.returncode, result.stderr) == (0, "")
    return result.stdout.split("\n")[:-1]


# Bare awaitables, because asyncio itself complains about an abandoned Task.
ABANDON = """
async def start():
    return [calls[sys.argv[2]]() for _ in range(8)]
abandoned = loop.run_until_complete(start())
time.sleep(0.05)
"""


@pytest.mark.parametrize("call", ["complete_json", "complete_sdk_json", "stream_json", "stream_sdk_json"])
def test_exit_drops_pending_calls_and_refuses_new_ones(call):
    with silent_origin() as url:
        assert run(url, call, ABANDON) == ["busy", "left 0 prompt", "refused"]


def test_exit_waits_for_completions_that_need_the_interpreter():
    # The calls finish while this thread holds the GIL, so their completions are still queued
    # when the exit begins.
    body = """
    loop.set_exception_handler(lambda *_: None)  # nobody reads the failures
    sys.setswitchinterval(60)
    async def start():
        return [calls[sys.argv[2]]() for _ in range(8)]
    started = loop.run_until_complete(start())
    until = time.monotonic() + 0.5
    while time.monotonic() < until:
        pass
    """
    with failing_origin() as url:
        assert run(url, "complete_json", body) == ["busy", "left 0 prompt", "refused"]


def test_exit_after_a_finished_call_and_with_a_daemon_thread_calling():
    body = """
    def spin():
        own = asyncio.new_event_loop()
        async def forever():
            while True:
                try:
                    await call()
                except sg.SandhiProviderError:
                    pass
        try:
            own.run_until_complete(forever())
        except RuntimeError:
            threading.Event().wait()
    threading.Thread(target=spin, daemon=True).start()
    time.sleep(0.2)
    """
    with failing_origin() as url:
        lines = run(url, "complete_json", body)
        assert lines[1:] == ["left 0 prompt", "refused"]


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs os.fork")
def test_forked_child_does_not_wait_for_work_of_its_parent():
    body = ABANDON + """
import warnings
warnings.simplefilter("ignore")
assert sg._pending_completions()
loop.close()  # macOS: a child cannot use it, not even to close it
child = os.fork()
loop = asyncio.new_event_loop()
if child == 0:
    assert sg._pending_completions() == 0
    sys.exit(0)
began_wait = time.monotonic()
assert os.waitpid(child, 0)[1] == 0
print("child", "slow" if time.monotonic() - began_wait > 1.5 else "prompt")
"""
    with silent_origin() as url:
        lines = run(url, "complete_json", body, report="quiet")
        assert lines[-2:] == ["child prompt", "busy"]


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs os.fork")
@pytest.mark.skipif(
    sys.platform == "darwin",
    reason="a child does not inherit the kqueue of Tokio, which panics when a call needs it",
)
@pytest.mark.parametrize("used_by", ["calls", "stream"])
def test_forked_child_exits_promptly_after_a_call_the_lost_runtime_cannot_finish(used_by):
    body = ABANDON.replace("abandoned = ", "abandoned = " if used_by == "calls" else "#")
    body += 'stream = handle.stream_json(neutral)' + """
import warnings
warnings.simplefilter("ignore")
loop.close()  # macOS: a child cannot use it, not even to close it
child = os.fork()
loop = asyncio.new_event_loop()
if child == 0:
    lost = loop.run_until_complete(start())
    assert sg._pending_completions()
    sys.exit(0)
began_wait = time.monotonic()
assert os.waitpid(child, 0)[1] == 0
print("child", "slow" if time.monotonic() - began_wait > 1.5 else "prompt")
"""
    with silent_origin() as url:
        lines = run(url, "complete_json", body, report="quiet")
        assert lines[-2:] == ["child prompt", "busy" if used_by == "calls" else "idle"]


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs os.fork")
def test_forked_child_that_starts_its_own_runtime_keeps_the_barrier():
    # The refused call must not count as a use of the runtime: it never started.
    body = """
    try:
        handle.complete_json(neutral)
    except RuntimeError as error:
        assert "no running event loop" in str(error)
    else:
        raise AssertionError("expected a refusal without an event loop")
    import warnings
    warnings.simplefilter("ignore")
    loop.close()  # macOS: a child cannot use it, not even to close it
    child = os.fork()
    loop = asyncio.new_event_loop()
    if child:
        assert os.waitpid(child, 0)[1] == 0
    else:
        async def start():
            return [handle.complete_json(neutral) for _ in range(8)]
        abandoned = loop.run_until_complete(start())
    """
    with silent_origin() as url:
        child, parent = ["busy", "left 0 prompt", "refused"], ["idle", "left 0 prompt", "refused"]
        assert run(url, "complete_json", body) == child + parent


def test_a_stream_can_still_be_closed_during_the_exit():
    body = 'stream = handle.stream_sdk_json("openai_chat", native)'
    with silent_origin() as url:
        assert run(url, "stream_sdk_json", body, report="close") == ["idle", "closed None"]


def test_ending_a_subinterpreter_leaves_the_process_working():
    try:
        import _interpreters  # noqa: F401
    except ImportError:
        pytest.importorskip("_xxsubinterpreters")
    body = """
    try:
        import _interpreters as interpreters
        other = interpreters.create("legacy")
    except ImportError:
        import _xxsubinterpreters as interpreters
        other = interpreters.create(isolated=False)
    failure = interpreters.run_string(other, "import sandhi_gateway")
    assert failure is None, failure
    interpreters.destroy(other)
    try:
        loop.run_until_complete(call())
    except sg.SandhiProviderError:
        print("answered")
    """
    with failing_origin() as url:
        lines = run(url, "complete_json", body)
        # The completion of the finished call may or may not still be running at lines[1].
        assert [lines[0], *lines[2:]] == ["answered", "left 0 prompt", "refused"]
