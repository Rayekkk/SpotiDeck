# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
# Copyright (c) 2026 Rayek

"""DeckyKit-RS's diff_side.py with one more step: `{"exec": [program, args...], "input": n}` runs a program of the
fake world (fakeworld.py: the browser, the phone, a scenario change) with the answer of step n (1-based) on stdin and
answers its exit code and output. Everything else is diff_side's.

    side.py python|rust <target> <steps.json> <answers.json>     (DRL_DIFF_SIDE names diff_side.py)
"""

import asyncio
import importlib.util
import json
import os
import subprocess
import sys

spec = importlib.util.spec_from_file_location("diff_side", os.environ["DRL_DIFF_SIDE"])
diff_side = importlib.util.module_from_spec(spec)
spec.loader.exec_module(diff_side)


async def run_step(side, step, answers):
    if "exec" in step:
        given = json.dumps(answers[step["input"] - 1]) if step.get("input") else ""
        done = await asyncio.to_thread(subprocess.run, step["exec"], input=given, capture_output=True, text=True,
                                       timeout=60)
        return {"code": done.returncode, "stdout": done.stdout.splitlines()}
    return await diff_side.run_step(side, step)


async def main():
    kind, target, steps_file, out_file = sys.argv[1:5]
    with open(steps_file) as f:
        steps = json.load(f)
    side = diff_side.Python(target) if kind == "python" else diff_side.Rust(target)
    await side.start()
    answers = []
    for step in steps:
        answers.append(await run_step(side, step, answers))
    await side.stop()
    with open(out_file, "w") as f:
        json.dump({"answers": answers, "events": side.events}, f)


if __name__ == "__main__":
    asyncio.run(main())
