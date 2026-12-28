#!/usr/bin/env python3
"""Run the same tasks with and without ao and compare what Claude Code reports.

usage: compare.py REPO TASKS.json [--runs N] [--model M]

TASKS.json is a list of {"prompt": "...", "check": "shell command"}. `check`
is optional and decides success (exit 0) in the finished copy of REPO.
Every run is a real, billed Claude Code session on a fresh copy of REPO, with
file edits auto-accepted. Extra CLI flags can be passed in CLAUDE_ARGS.
"""
import argparse, json, os, shlex, shutil, subprocess, sys, tempfile, urllib.request

PROXY = os.environ.get("AO_PROXY", "http://127.0.0.1:8787")


def run(repo, task, with_ao, model):
    env = dict(os.environ)
    if with_ao:
        env["ANTHROPIC_BASE_URL"] = PROXY
        env.pop("AO_DISABLE", None)
    else:
        env.pop("ANTHROPIC_BASE_URL", None)
        env["AO_DISABLE"] = "1"  # turns the hook off
    cmd = ["claude", "-p", task["prompt"], "--output-format", "json",
           "--permission-mode", "acceptEdits"]
    if model:
        cmd += ["--model", model]
    cmd += shlex.split(os.environ.get("CLAUDE_ARGS", ""))
    with tempfile.TemporaryDirectory() as tmp:
        work = os.path.join(tmp, "repo")
        shutil.copytree(repo, work, symlinks=True)
        out = subprocess.run(cmd, cwd=work, env=env, capture_output=True, text=True)
        try:
            r = json.loads(out.stdout)
            cost, turns = float(r["total_cost_usd"]), int(r["num_turns"])
        except (ValueError, KeyError, TypeError):
            sys.exit(f"claude gave no result: {out.stderr.strip() or out.stdout.strip()}")
        ok = not r.get("is_error")
        if ok and task.get("check"):
            ok = subprocess.run(task["check"], shell=True, cwd=work).returncode == 0
    return cost, turns, ok


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("repo")
    p.add_argument("tasks")
    p.add_argument("--runs", type=int, default=3)
    p.add_argument("--model")
    a = p.parse_args()
    with open(a.tasks) as f:
        tasks = json.load(f)
    try:
        urllib.request.urlopen(f"{PROXY}/healthz", timeout=2).close()
    except OSError as e:
        sys.exit(f"no ao proxy at {PROXY} ({e}); start one with `ao proxy`")

    total = {True: [0.0, 0, 0], False: [0.0, 0, 0]}  # cost, turns, passed
    for n in range(a.runs):
        for i, task in enumerate(tasks):
            # Alternate who goes first, so a warm prompt cache favours neither.
            for with_ao in (True, False) if (n + i) % 2 == 0 else (False, True):
                cost, turns, ok = run(a.repo, task, with_ao, a.model)
                t = total[with_ao]
                t[0] += cost
                t[1] += turns
                t[2] += ok
                print(f"run {n + 1} task {i + 1} {'with' if with_ao else 'without':7} "
                      f"${cost:.4f} {turns} turns {'ok' if ok else 'FAILED'}", flush=True)

    count = a.runs * len(tasks)
    for with_ao in (False, True):
        cost, turns, passed = total[with_ao]
        print(f"{'with' if with_ao else 'without':7} ao: ${cost:.4f}, {turns} turns, {passed}/{count} passed")
    if total[False][0]:
        print(f"cost change with ao: {100 * (total[True][0] / total[False][0] - 1):+.1f}%")


if __name__ == "__main__":
    main()
