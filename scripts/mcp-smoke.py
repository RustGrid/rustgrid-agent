#!/usr/bin/env python3
"""Exercise the actual STDIO server without configuring a client or printing data."""
import argparse
import json
import subprocess
import sys
import tempfile
from pathlib import Path


def check(ok, message):
    if not ok:
        raise RuntimeError(message)


def smoke(binary, config, ticket):
    frames = []
    methods = {}

    def request(method, **params):
        seq = len(methods) + 1
        methods[seq] = method
        frames.append(dict(jsonrpc="2.0", id=seq, method=method, params=params))
        return seq

    version = "2025-11-25"
    init = request("initialize", protocolVersion=version, capabilities={},
                   clientInfo={"name": "rustgrid-smoke", "version": "1"})
    frames.append(dict(jsonrpc="2.0", method="notifications/initialized"))
    inventory = request("tools/list")
    status = request("tools/call", name="rustgrid_status", arguments={})
    bad = request("tools/call", name="rustgrid_status", arguments={"unexpected": True})
    if ticket:
        lookup = request("tools/call", name="get_ticket", arguments={"ticket": ticket})
    ping = request("ping")
    result = subprocess.run(
        [binary, "--config", str(config), "mcp", "serve"],
        input="".join(json.dumps(f) + "\n" for f in frames),
        capture_output=True, text=True, timeout=100 if ticket else 15,
    )
    check(result.returncode == 0, "server exited unsuccessfully")
    replies = {}
    for line in result.stdout.splitlines():
        obj = json.loads(line)
        seq = obj.get("id")
        check(obj.get("jsonrpc") == "2.0" and type(seq) is int and
              seq in methods and seq not in replies, "invalid response envelope")
        check(("error" in obj) == (seq == bad) and ("result" in obj) != (seq == bad),
              "unexpected response for " + methods[seq])
        replies[seq] = obj
    check(replies.keys() == methods.keys(), "missing reply")
    hello = replies[init]["result"]
    check(hello["protocolVersion"] == version and "tools" in hello["capabilities"],
          "protocol negotiation failed")
    tools = replies[inventory]["result"]["tools"]
    names = {tool["name"] for tool in tools}
    check(len(names) == len(tools) and "rustgrid_status" in names, "unexpected tool list")
    for tool in tools:
        check(tool["inputSchema"]["type"] == "object" and
              tool["annotations"]["readOnlyHint"] is True, "unexpected tool permissions")
    check(replies[bad]["error"]["code"] == -32602, "invalid arguments accepted")
    check(replies[ping]["result"] == {}, "ping failed after invalid arguments")

    def payload(seq):
        value = replies[seq]["result"]
        check(not value.get("isError"), "tool returned an error")
        return json.loads(value["content"][0]["text"])

    state = payload(status)
    check(state["readOnly"] is True, "server must start in read-only mode")
    if ticket:
        check(state["credentialsAvailable"] and "get_ticket" in names, "credentials unavailable")
        row = payload(lookup)
        check(ticket in (row.get("project_key"), row.get("key"), row.get("id")),
              "ticket identity mismatch")
    else:
        check(not state["credentialsAvailable"] and names == {"rustgrid_status"},
              "missing configuration exposed privileged tools")
        check(not config.exists(), "unexpected configuration write")
    print("PASS: STDIO negotiation, discovery, status, invalid arguments, ping and EOF" +
          (", authorized ticket lookup" if ticket else ", missing configuration"))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="rustgrid-agent")
    parser.add_argument("--config", type=Path, help="existing local configuration for live read")
    parser.add_argument("--ticket", help="authorized key or UUID for live read")
    opts = parser.parse_args()
    if bool(opts.config) != bool(opts.ticket):
        parser.error("pass --config and --ticket together for a live read")
    try:
        with tempfile.TemporaryDirectory() as tmp:
            smoke(opts.binary, opts.config or Path(tmp) / "missing.json", opts.ticket)
    except (OSError, ValueError, TypeError, KeyError, IndexError, AttributeError,
            RuntimeError, subprocess.TimeoutExpired) as exc:
        # Never echo server output, exceptions containing response bodies or ticket data.
        sys.exit("FAIL: " + (str(exc) if isinstance(exc, RuntimeError) else type(exc).__name__))
