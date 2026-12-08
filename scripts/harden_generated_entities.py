#!/usr/bin/env python3
"""Keep secrets out of generated entities: a Model holding one must not derive Debug or serialize it."""

from __future__ import annotations

import re
import sys
from pathlib import Path

ENTITY_DIR = Path("src/models/_entities")
SECRET_NAMES = (
    "access_token",
    "api_key",
    "api_token",
    "authorization",
    "client_secret",
    "id_token",
    "password",
    "private_key",
    "refresh_token",
    "secret",
    "service_key",
    "signing_key",
    "token",
    "webhook_secret",
)
SKIP = "#[serde(skip_serializing)]"

MODEL = re.compile(
    r"#\[derive\((?P<derive>[^)]*)\)\](?P<attrs>(?:\s*#\[[^\n]*\])*)\s*pub struct Model\s*\{(?P<body>.*?)\n\}",
    re.DOTALL,
)
FIELD = re.compile(
    r"^(?P<skip>[ \t]*" + re.escape(SKIP) + r"\n)?(?P<indent>[ \t]*)(?P<decl>pub\s+(?P<name>\w+)\s*:)",
    re.MULTILINE,
)


def is_secret(name: str) -> bool:
    return any(name == word or name.endswith("_" + word) for word in SECRET_NAMES)


def harden(source: str, path: Path) -> str:
    model = MODEL.search(source)
    if model is None:
        leaks = [m["name"] for m in FIELD.finditer(source) if is_secret(m["name"])]
        if leaks:
            raise ValueError(f"{path}: no Model to harden for secret fields: {', '.join(leaks)}")
        return source
    if not any(is_secret(m["name"]) for m in FIELD.finditer(model["body"])):
        return source

    def guard(field: re.Match[str]) -> str:
        if not is_secret(field["name"]):
            return field.group(0)
        return f"{field['indent']}{SKIP}\n{field['indent']}{field['decl']}"

    derives = [item.strip() for item in model["derive"].split(",")]
    derive = ", ".join(item for item in derives if item and item != "Debug")
    body = FIELD.sub(guard, model["body"])
    return (
        source[: model.start()]
        + f"#[derive({derive})]"
        + model["attrs"]
        + source[model.end("attrs") : model.start("body")]
        + body
        + source[model.end("body") :]
    )


def main() -> int:
    for path in sorted(ENTITY_DIR.glob("*.rs")):
        original = path.read_text()
        hardened = harden(original, path)
        if harden(hardened, path) != hardened:
            raise ValueError(f"{path}: hardening is not stable")
        if hardened != original:
            path.write_text(hardened)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ValueError) as error:
        print(f"entity hardening failed: {error}", file=sys.stderr)
        raise SystemExit(1)
