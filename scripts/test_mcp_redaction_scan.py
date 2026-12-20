"""Offline tests of the evidence redaction scan. Samples are built at run time
so that no tracked file holds anything shaped like a credential."""
import importlib.util
import io
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location(
    "mcp_redaction_scan", Path(__file__).with_name("mcp_redaction_scan.py"))
scan = importlib.util.module_from_spec(spec)
spec.loader.exec_module(scan)

FILL = "k" * 32
UUID = "110b3d3f-4118-4d5a-807d-468f420deefd"
JWT = ".".join(["ey" + "J" + "a" * 20, "b" * 20, "c" * 20])
AT = "@"

FORBIDDEN = {
    "bearer token": ["Authorization: Bearer " + FILL, "bearer " + JWT],
    "authorization header": ["Authorization: Basic " + "dXNlcjpwYXNz" * 2],
    "RustGrid API key": ["key is rg" + "k_" + FILL],
    "GitHub token": ["gh" + "p_" + "A" * 36],
    "JSON web token": ["token body " + JWT],
    "private key": ["-----BEGIN " + "PRIVATE KEY-----"],
    "OAuth or secret parameter": [
        "code=" + FILL, "state=" + FILL, '"access_token": "' + FILL + '"',
        "refresh_token=" + FILL, "client_secret: " + FILL, "code=a1b2c3d4", "code_verifier=" + FILL,
        "RUSTGRID_MCP_CLIENT_SECRET=" + FILL, "password = " + FILL,
    ],
    "MCP session identifier": ["MCP-Session-Id: " + UUID, "mcp-session-id=" + UUID],
    "cookie": ["Set-Cookie: sid=" + FILL, "Cookie: a=b"],
    "email address": ["contact person" + AT + "rustgrid.com today"],
    "local path with an account name": [
        "/Users/" + "someone/.config/x.json", "/home/" + "someone/x", "C:\\Users\\" + "someone\\x",
    ],
    "URL with credentials": ["https://user:" + FILL + AT + "host.example/path"],
    "URL with a query string": ["https://mcp.example.com/cb?session=" + UUID],
}

ALLOWED = [
    "Authorization: Bearer <redacted:bearer>",
    "Authorization: Bearer <token>",
    "access_token=<redacted:oauth>",
    "client_secret: REDACTED",
    "MCP-Session-Id: <redacted:session>",
    "Set-Cookie: <redacted:cookie>",
    "Discovery: pass. 17 read tools, no write tools.",
    "get_ticket MCPVAL-1 and get_ticket " + UUID + " return the same record",
    "Denied write: 403 'missing permission comments:create' (2026-12-18T06:37:26Z)",
    "row_version 0, updated_at 2026-12-17T19:38:13.398375Z, 0 comments",
    "rustgrid-agent --config /absolute/path/to/dedicated-config.json mcp serve",
    "/Users/<account>/.config/rustgrid-agent/mcp-val-readonly.json",
    "see https://github.com/RustGrid/rustgrid-agent/pull/223 and https://add.rustgrid.com/tasks/AGENT-78",
    "person" + AT + "example.com is a placeholder address",
    "token_type Bearer, scope rustgrid:read, state unchanged, code path verified",
    "The token is short-lived; the code was redacted; state: unchanged",
    "codex-cli 0.178.0, Claude Code 2.1.347, rustgrid-agent 1.24.0, Darwin 27.2.0 arm64",
    "RUSTGRID_MCP_PROJECT_ID=2c6e1b39-3827-49c5-9853-b01d43a61dfc",
]


class RedactionScan(unittest.TestCase):
    def kinds(self, line):
        return {kind for _, kind in scan.scan([line])}

    def test_each_forbidden_value_is_found_under_its_kind(self):
        for kind, samples in FORBIDDEN.items():
            for sample in samples:
                self.assertIn(kind, self.kinds(sample), f"{kind} sample {samples.index(sample)}")

    def test_every_rule_has_a_sample(self):
        self.assertEqual({kind for kind, _ in scan.RULES}, set(FORBIDDEN))

    def test_placeholders_and_ordinary_evidence_pass(self):
        for line in ALLOWED:
            self.assertEqual(self.kinds(line), set(), line)

    def test_report_names_the_line_and_kind_but_never_the_value_or_the_path(self):
        secret = "rg" + "k_" + FILL
        with tempfile.TemporaryDirectory(prefix="account-name-") as folder:
            clean = Path(folder, "private-label-clean.md")
            clean.write_text("\n".join(ALLOWED), encoding="utf-8")
            dirty = Path(folder, "private-label-dirty.md")
            dirty.write_text("fine\nAuthorization: Bearer " + secret + "\nfine\n", encoding="utf-8")
            absent = Path(folder, "private-label-absent.md")
            out = io.StringIO()
            self.assertEqual(scan.main([str(clean)], out=out), 0)
            self.assertIn("PASS", out.getvalue())
            out = io.StringIO()
            self.assertEqual(scan.main([str(clean), str(dirty)], out=out), 1)
            report = out.getvalue()
            self.assertIn("file 2:2: bearer token", report)
            self.assertIn("file 2:2: RustGrid API key", report)
            self.assertNotIn("file 1:", report)
            self.assertNotIn(secret, report)
            self.assertNotIn(FILL, report)
            unreadable = io.StringIO()
            self.assertEqual(scan.main([str(clean), str(absent)], out=unreadable), 2)
            self.assertEqual(unreadable.getvalue(), "file 2: cannot read\n")
            # Neither report may be traced back to where the evidence lives.
            for text in (out.getvalue(), report, unreadable.getvalue()):
                for private in (folder, "account-name-", "private-label", ".md",
                                "No such file", "Errno", "Error"):
                    self.assertNotIn(private, text)

    def test_standard_input_is_scanned_when_no_file_is_named(self):
        out = io.StringIO()
        code = scan.main([], stdin=io.StringIO("ok\ncode=" + FILL + "\n"), out=out)
        self.assertEqual(code, 1)
        self.assertIn("<stdin>:2: OAuth or secret parameter", out.getvalue())
        self.assertNotIn(FILL, out.getvalue())


if __name__ == "__main__":
    unittest.main()
