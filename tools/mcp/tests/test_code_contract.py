"""Every classic tool and argument must have a reviewed Code Mode mapping."""

import json
from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[3]
SCHEMAS = ROOT / "dist/schemas/mcp/v2"
DECISION = ROOT / "docs/adr/0016-mcp-code-mode.md"
DECLARATIONS = ROOT / "tools/mcp/sp.d.ts"


def fields(schema):
    names = set(schema.get("properties", {}))
    for keyword in ("allOf", "anyOf", "oneOf"):
        for branch in schema.get(keyword, []):
            names.update(fields(branch))
    return names


class CodeContractTests(unittest.TestCase):
    def test_all_classic_inputs_are_accounted_for(self):
        common = json.loads((SCHEMAS / "common.schema.json").read_text())
        classic = {name.removeprefix("splinterm.") for name in common["$defs"]["tool_name"]["enum"]}
        rows = re.findall(
            r"^\| (\w+) \| ([^|]+) \| ([^|]+) \|$", DECISION.read_text(), re.MULTILINE
        )
        self.assertEqual(len(rows), len(classic))
        self.assertEqual({tool for tool, _, _ in rows}, classic)
        declarations = DECLARATIONS.read_text()
        admin = {"sp.admin.authorizationStatus", "sp.admin.audit"}
        for tool, methods, inputs in rows:
            with self.subTest(tool=tool):
                schema = SCHEMAS / "tools" / f"{tool}.input.schema.json"
                mapped = set() if inputs == "—" else set(inputs.split(", "))
                self.assertEqual(mapped, fields(json.loads(schema.read_text())))
                if tool == "request_access":
                    self.assertEqual(methods, "classic only")
                    continue
                for method in methods.split(", "):
                    if method in admin:
                        self.assertIn(method + "(", DECISION.read_text())
                        continue
                    namespace, name = method.split(".")
                    control, api = declarations.split("declare const sp: {")
                    block = {"sp": api, "c": control}[namespace]
                    self.assertRegex(block, rf"(?m)^  {re.escape(name)}(?:<T>)?\(")
