"""The standalone accounting wait is an operator setting; its default is unchanged.

Real binary, synthetic loopback upstream and disposable durable state. A second
connection holds SQLite's write lock on the store the way a stalled writer does.
"""
from contextlib import contextmanager
import sqlite3
import threading
import time

from test_shutdown import BODY, gated_provider  # noqa: F401 - synthetic provider fixture
from test_starter import starter_gateway, starter_binary  # noqa: F401 - real binary fixtures

# The ledger's own SQLite busy timeout is 5 s and the default accounting wait 2 s, so a
# 3 s hold ends inside the one and after the other. The operator wait is set far above
# the hold: the storage timeout, not the accounting wait, bounds that case.
HELD_SECONDS = 3.0
OPERATOR_WAIT_MS = "10000"
REQUEST_TIMEOUT = 10


@contextmanager
def stalled_writer(database, seconds):
    """Hold the store's write lock from another connection for `seconds`.

    A timer releases it while the request is still waiting. The release cannot wait for
    the request: the request is waiting for the lock. Leaving the context still waits for
    the release, so the server never shuts down against a lock this test holds.
    """
    connection = sqlite3.connect(database, timeout=5, isolation_level=None, check_same_thread=False)
    connection.execute("BEGIN IMMEDIATE")
    released = threading.Event()

    def release():
        connection.execute("ROLLBACK")
        released.set()

    timer = threading.Timer(seconds, release)
    timer.start()
    try:
        yield
    finally:
        released.wait(timeout=seconds + 10)
        timer.join()
        connection.close()


def test_default_wait_gives_up_while_another_writer_holds_the_store(starter_gateway, gated_provider):
    with starter_gateway() as (_, client, database):
        with stalled_writer(database, HELD_SECONDS):
            response = client.post("/v1/chat/completions", json=BODY, timeout=REQUEST_TIMEOUT)
    assert response.status_code == 502, response.text
    assert "accounting unresolved" in response.text
    assert response.headers.get("x-should-retry") == "false"
    assert gated_provider.requests == [], "an admission that timed out must not dispatch"


def test_operator_wait_outlasts_a_writer_released_inside_it(starter_gateway, gated_provider):
    with starter_gateway(extra={"SANDHI_ACCOUNTING_WAIT_MS": OPERATOR_WAIT_MS}) as (_, client, database):
        with stalled_writer(database, HELD_SECONDS):
            response = client.post("/v1/chat/completions", json=BODY, timeout=REQUEST_TIMEOUT)
    assert response.status_code == 200, response.text
    assert len(gated_provider.requests) == 1


def test_operator_wait_shorter_than_the_still_held_writer_still_gives_up(starter_gateway, gated_provider):
    # The setting moves the deadline; it does not remove the failure rule.
    with starter_gateway(extra={"SANDHI_ACCOUNTING_WAIT_MS": "1000"}) as (_, client, database):
        with stalled_writer(database, HELD_SECONDS):
            response = client.post("/v1/chat/completions", json=BODY, timeout=REQUEST_TIMEOUT)
    assert response.status_code == 502, response.text
    assert "accounting unresolved" in response.text
    assert gated_provider.requests == []


def test_the_server_reports_a_wait_that_differs_from_the_default(starter_gateway, tmp_path):
    with starter_gateway(extra={"SANDHI_ACCOUNTING_WAIT_MS": OPERATOR_WAIT_MS}) as (_, client, _):
        port = client.base_url.port
    reported = (tmp_path / f"starter-{port}.log").read_text().splitlines()
    expected = (
        f"sandhi-proxy: accounting wait {OPERATOR_WAIT_MS} ms "
        "(SANDHI_ACCOUNTING_WAIT_MS; default 2000 ms)"
    )
    assert expected in reported

    with starter_gateway() as (_, client, _):
        port = client.base_url.port
    assert "accounting wait" not in (tmp_path / f"starter-{port}.log").read_text()
