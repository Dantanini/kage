"""Guard the dependency and construction sites for outbound TLS."""

import re
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def test_telegram_openssl_is_vendored():
    manifest = tomllib.loads((ROOT / "Cargo.toml").read_text())
    openssl_targets = 'cfg(not(any(target_os = "windows", target_vendor = "apple")))'
    openssl = manifest["target"][openssl_targets]["dependencies"]["openssl"]
    assert "vendored" in openssl["features"]


def test_client_construction_uses_http_module():
    direct_client = re.compile(
        r"\b(?:Client|ClientBuilder)\s*::\s*(?:new|default|builder)\s*\("
    )
    bypasses = []
    for path in (ROOT / "src").rglob("*.rs"):
        if path == ROOT / "src/http.rs":
            continue
        production = path.read_text().split("#[cfg(test)]", 1)[0]
        if "reqwest" not in production:
            continue
        for lineno, line in enumerate(production.splitlines(), 1):
            if direct_client.search(line.split("//", 1)[0]):
                bypasses.append(f"{path.relative_to(ROOT)}:{lineno}")
    assert not bypasses, bypasses
