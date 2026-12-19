"""Exercise the STDIO probe with a local child, without network or credentials."""
import contextlib
import importlib.util
import io
from pathlib import Path
import sys
import unittest

spec = importlib.util.spec_from_file_location(
    "mcp_smoke", Path(__file__).with_name("mcp-smoke.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)

FAKE = """
import json
import sys
import time

for line in sys.stdin:
    frame = json.loads(line)
    if "id" not in frame:
        continue
    if len(sys.argv) > 1 and frame["method"] == "tools/list":
        print("private diagnostic", file=sys.stderr, flush=True)
        time.sleep(20)
    print(json.dumps({"jsonrpc": "2.0", "id": frame["id"],
                      "result": "private reply"}), flush=True)
"""


class ExchangeTests(unittest.TestCase):
    def exchange(self, *args, timeout):
        return smoke.exchange(
            [sys.executable, "-c", FAKE, *args],
            [{"id": 1, "method": "initialize"},
             {"method": "notifications/initialized"},
             {"id": 2, "method": "tools/list"}],
            {1: "initialize", 2: "tools/list"},
            timeout,
        )

    def test_times_replies_separately_and_exits_on_eof(self):
        log = io.StringIO()
        with contextlib.redirect_stderr(log):
            self.assertEqual([1, 2], [reply["id"] for reply in self.exchange(timeout=5)])
        self.assertRegex(log.getvalue(), r"initialize: \d+ ms\ntools/list: \d+ ms\n")
        self.assertNotIn("private", log.getvalue())

    def test_discovery_timeout_identifies_phase_without_echoing_payload(self):
        log = io.StringIO()
        with contextlib.redirect_stderr(log):
            with self.assertRaisesRegex(RuntimeError, r"^timeout waiting for tools/list$"):
                self.exchange("stall", timeout=2)
        self.assertRegex(log.getvalue(), r"^initialize: \d+ ms\n$")
        self.assertNotIn("private", log.getvalue())


if __name__ == "__main__":
    unittest.main()
