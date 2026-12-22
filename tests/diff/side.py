# SPDX-License-Identifier: GPL-3.0-or-later
# Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
# Copyright (c) 2026 Rayek

"""DeckyKit-RS's diff_side.py with more steps:

- `{"exec": [program, args...], "input": n}` runs a program of the fake world (fakeworld.py: the browser, the phone, a
  scenario change) with the answer of step n (1-based) on stdin and answers its exit code and output.
- `{"restart": {name: text}}` unloads the backend, puts these files alone into its settings folder and starts it again.
- `"after": seconds` beside a step of a `parallel` starts it later than the others.

Everything else is diff_side's.

    side.py python|rust <target> <steps.json> <answers.json>     (DRL_DIFF_SIDE names diff_side.py)
"""

import asyncio
import importlib.util
import json
import os
import subprocess
import sys
from pathlib import Path

spec = importlib.util.spec_from_file_location("diff_side", os.environ["DRL_DIFF_SIDE"])
diff_side = importlib.util.module_from_spec(spec)
spec.loader.exec_module(diff_side)


async def run_step(side, step, answers):
    await asyncio.sleep(step.get("after", 0))
    if "parallel" in step:
        return await asyncio.gather(*(run_step(side, s, answers) for s in step["parallel"]))
    if "exec" in step:
        given = json.dumps(answers[step["input"] - 1]) if step.get("input") else ""
        done = await asyncio.to_thread(subprocess.run, step["exec"], input=given, capture_output=True, text=True,
                                       timeout=60)
        return {"code": done.returncode, "stdout": done.stdout.splitlines()}
    return await diff_side.run_step(side, step)


async def restart(side, files):
    await side.lifecycle("unload")
    await side.stop()
    folder = Path(os.environ["DECKY_PLUGIN_SETTINGS_DIR"])
    for path in folder.iterdir():
        path.unlink()
    for name, text in files.items():
        (folder / name).write_text(text)
        (folder / name).chmod(0o600)


async def main():
    kind, target, steps_file, out_file = sys.argv[1:5]
    with open(steps_file) as f:
        steps = json.load(f)
    kind = diff_side.Python if kind == "python" else diff_side.Rust
    side = kind(target)
    await side.start()
    answers, events = [], []
    for step in steps:
        if "restart" in step:
            await restart(side, step["restart"])
            events += side.events
            side = kind(target)
            await side.start()
        answers.append(None if "restart" in step else await run_step(side, step, answers))
    await side.stop()
    with open(out_file, "w") as f:
        json.dump({"answers": answers, "events": events + side.events}, f)


if __name__ == "__main__":
    asyncio.run(main())
