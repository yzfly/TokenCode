#!/usr/bin/env python3
"""Writes the fixtures src/modelicons.rs is tested against, from FreeHand's own modelicons:

- tests/fixtures/model-icons/index.jsonl: modelicons.build() of the scripted catalog and icon set in FreeHand's
  tests/test_model_icons.py (with both, without the catalog, without the icons), one index a line;
- tests/fixtures/model-icons/expected.json: modelicons.icons_for() of names.json with the bundled index.

    python3 tests/differential/model_icons.py --freehand ~/FreeHand --python ~/FreeHand/.venv/bin/python

FreeHand's bundled model-icons.json must be the same file as web/model-icons.json.
"""
from __future__ import annotations

import argparse
import json
import subprocess
from pathlib import Path

HERE = Path(__file__).resolve().parents[1] / "fixtures" / "model-icons"

PROGRAM = r"""
import json, sys
from freehand import modelicons
names, tests = json.loads(sys.argv[1]), open(sys.argv[2], encoding="utf-8").read()
scope = {}
exec(tests[tests.index("CATALOG = {"):tests.index("SVG = ")], scope)
catalog, icons = scope["CATALOG"], scope["ICONS"]
built = [modelicons.build(catalog, icons, "1.0.0"), modelicons.build({}, icons, "1.0.0"),
         modelicons.build(catalog, [], "1.0.0")]
print(json.dumps({"built": built, "icons": modelicons.icons_for(names)}, ensure_ascii=False))
"""


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--freehand", type=Path, required=True, help="a FreeHand checkout")
    parser.add_argument("--python", default="python3", help="an interpreter with FreeHand installed")
    args = parser.parse_args()
    names = json.loads((HERE / "names.json").read_text(encoding="utf-8"))
    out = subprocess.run([args.python, "-c", PROGRAM, json.dumps(names), str(args.freehand / "tests" /
                          "test_model_icons.py")], capture_output=True, text=True, check=True).stdout
    data = json.loads(out)
    (HERE / "index.jsonl").write_text("".join(json.dumps(b) + "\n" for b in data["built"]), encoding="utf-8")
    (HERE / "expected.json").write_text(json.dumps(data["icons"], ensure_ascii=False, indent=1) + "\n",
                                        encoding="utf-8")


if __name__ == "__main__":
    main()
