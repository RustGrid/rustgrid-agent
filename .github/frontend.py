"""Check tracked frontend sources and dependencies without installing packages."""
import json
import re
import subprocess
import sys
from pathlib import Path

SOURCES = {
    ".js", ".mjs", ".cjs", ".ts", ".mts", ".cts", ".jsx", ".tsx",
    ".vue", ".html", ".astro", ".svelte", ".mdx",
}
NPM = {"package.json", "package-lock.json", "npm-shrinkwrap.json"}
OTHER_LOCKS = {"pnpm-lock.yaml", "yarn.lock", "bun.lock", "deno.lock"}

# Include scoped adapters and subpath imports, but not Vue's @vue/reactivity.
REACT = re.compile(
    r"^(?:react|react-[\w.-]+|next|@react(?:-[^/]+)?/[^/]+|"
    r"@[^/]+/(?:react(?:-[\w.-]+)?|plugin-react(?:-swc)?|[^/]+-react)|"
    r"[\w.-]+-react)(?:/|$)", re.I
)
MODULE = re.compile(
    r"""(?:\b(?:from|import|require|export)\s*(?:\(\s*)?|\brequire\.resolve\(\s*)["'`]([^"'`]+)["'`]"""
)
RUNTIME = re.compile(
    r"\b(?:ReactDOM\w*\.|React\.(?:createElement|createContext|useState|useEffect|Fragment)\b)"
    r"|<script\b[^>]*\bsrc\s*=\s*['\x22][^'\x22]*[/@]react(?:-dom)?(?:[./@-]|['\x22])", re.I
)


def violations(path, source):
    if path.name in NPM:
        data = json.loads(source)
        packages = data.get("packages", {}) if path.name != "package.json" else {}
        for location, entry in packages.items():
            if "node_modules/" in location:
                name = location.rsplit("node_modules/", 1)[1]
                # Testing Library's pretty-format uses this type inspector without a runtime.
                if name == "react-is" and entry.get("dev") and not entry.get("name"):
                    continue
                if REACT.match(name) or REACT.match(entry.get("name", "")):
                    yield location
        # Ignore optional peer metadata of unrelated packages in a lockfile.
        for section in ("dependencies", "devDependencies", "peerDependencies", "optionalDependencies"):
            for name, spec in data.get(section, {}).items():
                if REACT.match(name) or (isinstance(spec, str) and spec.startswith("npm:") and
                                         REACT.match(re.sub(r"(?<!^)@.*", "", spec[4:]))):
                    yield name
    elif path.name in OTHER_LOCKS:
        if re.search(r"""(?:^|[\s'"/])(?:react|react-dom)(?:@|:|/)""", source, re.M):
            yield "React dependency"
    elif path.suffix.lower() in SOURCES:
        original = source
        source = re.sub(r"(?m)^\s*(?://|\* ).*$", "", source)
        for match in MODULE.finditer(source):
            name = match[1]
            if REACT.match(name) or re.match(r"https?://[^ ]+/react(?:-dom)?(?:@|/|$)", name):
                yield name
        if RUNTIME.search(source):
            yield "React runtime"
        if path.suffix.lower() in {".jsx", ".tsx"} and not re.search(r"@jsxImportSource\s+vue\b", original):
            yield "Use a Vue SFC or explicitly declare Vue JSX"


def self_test():
    for path, source, rejected in [
        ("client.ts", "import { ref } from 'vue'", False),
        ("client.ts", "import('react/jsx-runtime')", True),
        ("client.vue", "import Widget from '@scope/react-widget'", True),
        ("index.html", '<script src="https://cdn.example/react@19"></script>', True),
        ("index.js", "require('react-dom/client')", True),
        ("package.json", '{"dependencies":{"alias":"npm:react@19"}}', True),
        ("package-lock.json", '{"packages":{"node_modules/pkg/node_modules/react":{}}}', True),
        ("package-lock.json", '{"packages":{"node_modules/foo":{"peerDependencies":{"react":"*"}}}}', False),
        ("client.ts", "import { reactive } from '@vue/reactivity'", False),
        ("nested/package.json", '{"devDependencies":{"@vitejs/plugin-react":"*"}}', True),
        ("pnpm-lock.yaml", "  react@19.0.0:", True),
        ("package-lock.json", '{"packages":{"node_modules/react-is":{"dev":true}}}', False),
        ("app.tsx", "export default () => <div />", True),
    ]:
        if bool(list(violations(Path(path), source))) != rejected:
            raise RuntimeError(f"Unexpected policy result for {path}: {source}")


def main():
    self_test()
    tracked = subprocess.check_output(["git", "ls-files", "-z"]).decode().split("\0")
    failed = False
    for name in filter(None, tracked):
        path = Path(name)
        if path.is_symlink() or not path.is_file():
            continue
        if path.suffix.lower() not in SOURCES and path.name not in NPM | OTHER_LOCKS:
            continue
        for reason in sorted(set(violations(path, path.read_text(encoding="utf-8")))):
            print(f"{name}: {reason}")
            failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
