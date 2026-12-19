#!/usr/bin/env python3
"""Exercise the actual STDIO server without configuring a client or printing data."""
import argparse
import json
import queue
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path


def check(ok, message):
    if not ok:
        raise RuntimeError(message)


def exchange(command, frames, phases, timeout):
    deadline = time.monotonic() + timeout
    output = queue.SimpleQueue()
    replies = []

    def collect(stream):
        try:
            for line in stream:
                output.put(line)
        finally:
            output.put(None)

    def receive(phase):
        try:
            return output.get(timeout=max(0, deadline - time.monotonic()))
        except queue.Empty:
            raise RuntimeError("timeout waiting for " + phase) from None

    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as child:
        reader = threading.Thread(target=collect, args=(child.stdout,), daemon=True)
        reader.start()
        try:
            for frame in frames:
                seq = frame.get("id")
                phase = phases[seq] if seq is not None else "initialized notification"
                started = time.monotonic()
                # Every request fits in an empty pipe, including a caller-supplied ticket ID.
                wire = (json.dumps(frame) + "\n").encode()
                check(len(wire) <= 512, "oversized smoke request for " + phase)
                try:
                    child.stdin.write(wire)
                    child.stdin.flush()
                except BrokenPipeError:
                    raise RuntimeError("server closed input during " + phase) from None
                if seq is not None:
                    line = receive(phase)
                    check(line is not None, "server exited before " + phase)
                    reply = json.loads(line)
                    check(type(reply.get("id")) is int and reply["id"] == seq,
                          "unexpected response ID for " + phase)
                    print(f"{phase}: {(time.monotonic() - started) * 1000:.0f} ms",
                          file=sys.stderr)
                    replies.append(reply)
            child.stdin.close()
            check(receive("stdout EOF") is None, "unexpected trailing response")
            try:
                status = child.wait(timeout=max(0, deadline - time.monotonic()))
            except subprocess.TimeoutExpired:
                raise RuntimeError("timeout waiting for server exit") from None
            check(status == 0, "server exited unsuccessfully")
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
            reader.join(timeout=1)
    return replies


def smoke(binary, config, ticket):
    frames = []
    methods = {}
    phases = {}

    def request(method, *, phase=None, **params):
        seq = len(methods) + 1
        methods[seq] = method
        phases[seq] = phase or method
        frames.append(dict(jsonrpc="2.0", id=seq, method=method, params=params))
        return seq

    version = "2025-11-25"
    init = request("initialize", protocolVersion=version, capabilities={},
                   clientInfo={"name": "rustgrid-smoke", "version": "1"})
    frames.append(dict(jsonrpc="2.0", method="notifications/initialized"))
    inventory = request("tools/list")
    status = request("tools/call", phase="credential status",
                     name="rustgrid_status", arguments={})
    bad = request("tools/call", phase="invalid argument check",
                  name="rustgrid_status", arguments={"unexpected": True})
    if ticket:
        lookup = request("tools/call", phase="ticket read",
                         name="get_ticket", arguments={"ticket": ticket})
    ping = request("ping")
    command = [binary, "--config", str(config), "mcp", "serve"]
    replies = {}
    for obj in exchange(command, frames, phases, timeout=100 if ticket else 15):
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
