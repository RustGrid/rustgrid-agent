#!/usr/bin/env python3
"""Scan MCP validation evidence for values the redaction checklist forbids.

Reads the named files, or standard input when none is named. Prints one line
per finding as `file N:line: kind`, where N is the position of the file on the
command line, and exits 1 when anything is found. The report can be pasted
into a ticket as it is: it never holds the matched text, a file name or path
(a path can carry an account name or a private label), or a system error
message. A value written as a placeholder such as `<redacted:bearer>`
or `<uuid>` is not a finding. The checklist in docs/mcp-compatibility-matrix.md
remains the rule: a clean scan does not replace reading the evidence.
"""
import argparse
import re
import sys

# A placeholder is anything in angle brackets, or an obvious stand-in word.
PLACEHOLDER = r"(?:<[^<>\s][^<>]*>|REDACTED|redacted|\*{3,}|\.{3}|…|x{6,}|X{6,})"
SECRET = r"[A-Za-z0-9._~+/=-]{8,}"
# A parameter value: long, or mixing letters and digits. Prose such as
# "state: unchanged" is neither.
VALUE = (r"(?:[A-Za-z0-9._~+/=-]{16,}|(?=[A-Za-z._~+/=-]*[0-9])(?=[0-9._~+/=-]*[A-Za-z])"
         r"[A-Za-z0-9._~+/=-]{8,})")
PARAMETERS = ("access_token|refresh_token|id_token|client_secret|code_verifier|"
              "code_challenge|api_key|apikey|password|secret|token|code|state")

RULES = [
    ("bearer token",
     re.compile(r"\bBearer\s+(?!" + PLACEHOLDER + r")" + VALUE + r"(?![A-Za-z0-9_])", re.I)),
    ("authorization header",
     re.compile(r"\b(?:Proxy-)?Authorization\s*[:=]\s*\"?(?:Basic|Digest|Token)\s+(?!"
                + PLACEHOLDER + r")\S{4,}", re.I)),
    ("RustGrid API key", re.compile(r"\brgk_[A-Za-z0-9_-]{8,}")),
    ("GitHub token", re.compile(r"\bgh[pousr]_[A-Za-z0-9]{20,}")),
    ("JSON web token",
     re.compile(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]*")),
    ("private key", re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----")),
    ("OAuth or secret parameter",
     re.compile(r"(?<![A-Za-z0-9])(?:" + PARAMETERS + r")\"?\s*[=:]\s*\"?(?!"
                + PLACEHOLDER + r")" + VALUE, re.I)),
    ("MCP session identifier",
     re.compile(r"\bMCP-Session-Id\"?\s*[:=]\s*\"?(?!" + PLACEHOLDER + r")[A-Za-z0-9-]{8,}",
                re.I)),
    ("cookie",
     re.compile(r"\b(?:Set-)?Cookie\s*:\s*(?!" + PLACEHOLDER + r")\S+", re.I)),
    ("email address",
     re.compile(r"\b[A-Za-z0-9._%+-]+@(?!example\.(?:com|org|net)\b)"
                r"[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}\b")),
    ("local path with an account name",
     re.compile(r"(?:/Users/|/home/|[A-Za-z]:\\Users\\)(?!<|Shared\b|runner\b)[^/\\\s<>\"']+")),
    ("URL with credentials", re.compile(r"\b[a-z][a-z0-9+.-]*://[^/\s:@<>]+:[^/\s@<>]+@", re.I)),
    ("URL with a query string",
     re.compile(r"\bhttps?://[^\s?#<>\"')]+\?(?!" + PLACEHOLDER + r")[^\s<>\"')]+", re.I)),
]


def scan(lines):
    """Yield (line number, kind) for each finding. Never yields the text."""
    for number, line in enumerate(lines, 1):
        seen = set()
        for kind, pattern in RULES:
            if kind not in seen and pattern.search(line):
                seen.add(kind)
                yield number, kind


def main(argv=None, stdin=None, out=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("files", nargs="*", help="evidence files; standard input when omitted")
    args = parser.parse_args(argv)
    out = out or sys.stdout
    findings = 0
    sources = args.files or ["-"]
    for position, name in enumerate(sources, 1):
        if name == "-":
            text = (stdin or sys.stdin).read()
            label = "<stdin>"
        else:
            try:
                with open(name, encoding="utf-8", errors="replace") as handle:
                    text = handle.read()
            except OSError:
                print(f"file {position}: cannot read", file=out)
                return 2
            label = f"file {position}"
        for number, kind in scan(text.splitlines()):
            findings += 1
            print(f"{label}:{number}: {kind}", file=out)
    if findings:
        print(f"FAIL: {findings} finding(s). Redact them before saving or posting.", file=out)
        return 1
    print(f"PASS: no forbidden value found in {len(sources)} source(s).", file=out)
    return 0


if __name__ == "__main__":
    sys.exit(main())
