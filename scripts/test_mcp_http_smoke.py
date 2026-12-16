"""No network or real credentials required."""
import json
import unittest
from unittest.mock import Mock, patch

import mcp_http_smoke as smoke

RESOURCE = "https://resource.example/mcp"
ISSUER = "https://issuer.example"
ORIGIN = "https://client.example"
SESSION = "12345678-2222-4333-8444-555555555555"


def response(status, data=None, header=None):
    item = Mock(status=status)
    item.read.return_value = json.dumps(data).encode()
    item.getheader.return_value = header
    return item


class ProbeTests(unittest.TestCase):
    def setUp(self):
        client = patch.object(smoke.http.client, "HTTPSConnection")
        self.conn = client.start().return_value
        self.addCleanup(client.stop)
        metadata = dict(resource=RESOURCE, authorization_servers=[ISSUER],
                        scopes_supported=["rustgrid:read"])
        challenge = 'Bearer resource_metadata="https://resource.example/.well-known/oauth-protected-resource/mcp", scope="rustgrid:read"'
        self.tools = [dict(name="get_ticket", annotations=dict(readOnlyHint=True))]
        ticket = dict(text=json.dumps(dict(project_key="A-1", id=SESSION)))
        self.replies = [
            response(200, metadata), response(401, header=challenge), response(403),
            response(200, dict(id=1, result=dict(protocolVersion=smoke.VERSION)), SESSION),
            response(202), response(200, dict(id=2, result=dict(tools=self.tools))),
            *[response(200, dict(id=i, result=dict(content=[ticket]))) for i in [3, 4]],
            response(204), response(404)
        ]
        self.conn.getresponse.side_effect = self.replies

    def run_probe(self):
        smoke.probe(RESOURCE, ISSUER, ORIGIN, "A-1", lambda: "fixture")

    def test_read_only_lifecycle(self):
        self.run_probe()
        calls = self.conn.request.call_args_list
        self.assertEqual(len(calls), 10)
        for i, call in enumerate(calls):
            method, _, body, headers = call.args
            self.assertEqual("Authorization" in headers, i >= 3)
            self.assertEqual("MCP-Session-Id" in headers, i >= 4)
            if method == "DELETE":
                self.assertEqual(headers["MCP-Session-Id"], SESSION)
            if body and json.loads(body)["method"] == "tools/call":
                self.assertEqual(json.loads(body)["params"]["name"], "get_ticket")

    def test_redirect_cannot_receive_token(self):
        self.conn.getresponse.side_effect = [response(302)]
        with self.assertRaises(SystemExit):
            self.run_probe()
        self.assertEqual(self.conn.request.call_count, 1)

    def test_no_read_after_unsafe_discovery(self):
        self.tools.append(dict(name="update_ticket", annotations=dict(readOnlyHint=False)))
        self.replies[5] = response(200, dict(id=2, result=dict(tools=self.tools)))
        self.replies[6] = response(204)
        with self.assertRaisesRegex(SystemExit, "read-only discovery"):
            self.run_probe()
        self.assertEqual(self.conn.request.call_args.args[0], "DELETE")


if __name__ == "__main__":
    unittest.main()
