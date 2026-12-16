"""Read-only validation of a deployed RustGrid MCP HTTPS resource."""
import argparse
import getpass
import http.client
import json
import sys
import warnings
from urllib.parse import urlsplit
from uuid import UUID

VERSION = "2025-11-25"
LIMIT = 1024 * 1024


def check(ok, stage):
    if not ok:
        raise SystemExit("FAIL: " + stage)


def probe(resource, issuer, origin, ticket, credential):
    url = urlsplit(resource)
    check(url.scheme == "https" and url.hostname and url.path.startswith("/")
          and "@" not in url.netloc and not url.query and not url.fragment,
          "expected HTTPS resource without userinfo, query or fragment")
    metadata = "/.well-known/oauth-protected-resource" + url.path.removesuffix("/")
    headers = {"Origin": origin, "Accept": "application/json, text/event-stream",
               "Content-Type": "application/json"}

    def send(method, path, frame, expected, extra=None):
        conn = http.client.HTTPSConnection(url.hostname, url.port, timeout=30)
        try:
            conn.request(method, path, json.dumps(frame) if frame else None,
                         {**headers, **(extra or {})})
            response = conn.getresponse()
            stage = (frame or {}).get("method", method)
            check(response.status == expected, f"{stage} HTTP {response.status}, expected {expected}")
            body = response.read(LIMIT + 1)
            check(len(body) <= LIMIT, "oversized response")
            return response, json.loads(body) if expected == 200 else None
        finally:
            conn.close()

    def rpc(method, number, **params):
        return dict(jsonrpc="2.0", id=number, method=method, params=params)

    init = rpc("initialize", 1, protocolVersion=VERSION, capabilities={},
               clientInfo={"name": "rustgrid-smoke", "version": "1"})
    _, doc = send("GET", metadata, None, 200)
    check(doc["resource"] == resource and doc["authorization_servers"] == [issuer]
          and "rustgrid:read" in doc["scopes_supported"], "OAuth metadata")
    response, _ = send("POST", url.path, init, 401)
    challenge = response.getheader("WWW-Authenticate", "")
    check(f'resource_metadata="https://{url.netloc}{metadata}"' in challenge
          and 'scope="rustgrid:read"' in challenge, "OAuth challenge")
    send("POST", url.path, init, 403, {"Origin": "https://untrusted.invalid"})
    print("PASS: resource, issuer, challenge and origin policy")
    token = credential()
    check(token and token.isascii() and all(32 < ord(c) < 127 for c in token), "invalid token")
    headers["Authorization"] = "Bearer " + token
    response, start = send("POST", url.path, init, 200)
    session = response.getheader("MCP-Session-Id")
    check(session and str(UUID(session)) == session, "session ID")
    headers.update({"MCP-Session-Id": session, "MCP-Protocol-Version": VERSION})
    try:
        check(start["id"] == 1 and start["result"]["protocolVersion"] == VERSION, "protocol")
        send("POST", url.path, dict(jsonrpc="2.0", method="notifications/initialized"), 202)
        listing = rpc("tools/list", 2)
        _, reply = send("POST", url.path, listing, 200)
        tools = reply["result"]["tools"]
        check(reply["id"] == 2 and all(t["annotations"]["readOnlyHint"] is True for t in tools)
              and "get_ticket" in {t["name"] for t in tools}, "read-only discovery")

        def read(ref, n):
            frame = rpc("tools/call", n, name="get_ticket", arguments={"ticket": ref})
            _, result = send("POST", url.path, frame, 200)
            check(result["id"] == n and not result["result"].get("isError"), "ticket read")
            return json.loads(result["result"]["content"][0]["text"])

        row = read(ticket, 3)
        check(row["project_key"] == ticket and row == read(str(UUID(row["id"])), 4),
              "key and UUID equivalence")
    finally:
        send("DELETE", url.path, None, 204)
    send("POST", url.path, listing, 404)
    print("PASS: authenticated discovery, exact ticket read, UUID and session teardown")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("resource", "issuer", "origin", "ticket"):
        parser.add_argument("--" + name, required=True)
    args = parser.parse_args()
    warnings.simplefilter("error", getpass.GetPassWarning)
    try:
        probe(**vars(args), credential=lambda: getpass.getpass("OAuth access token: "))
    except Exception as error:
        sys.exit("FAIL: " + type(error).__name__)
