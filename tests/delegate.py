"""Run inside launch.sh's disposable profile, never against saved sessions."""
import json
import os
from pathlib import Path
import select
import shlex
import shutil
import socket
import sqlite3
import subprocess
import sys
import time
import uuid


def forward():
    # Keep the real Pi process as the worker's direct child. Feed an explicit
    # native bash RPC alongside Maestro's commands; never fabricate a reply.
    pi = os.environ["TEST_PI"]
    if "MAESTRO_TASK_WORKER" not in os.environ:
        read, write = os.pipe()
        if not os.fork():
            os.close(read)
            with open(os.environ["TEST_FIFO"], "rb", buffering=0) as fifo:
                while True:
                    for source in select.select([0, fifo.fileno()], [], [])[0]:
                        data = os.read(source, 65536)
                        if not data:
                            os._exit(0)
                        os.write(write, data)
        os.close(write)
        os.dup2(read, 0)
        os.close(read)
    os.execv(pi, [pi, *sys.argv[2:]])


def action(path, command=None):
    with socket.socket(socket.AF_UNIX) as stream:
        stream.settimeout(10)
        stream.connect(str(path))
        with stream.makefile("rb") as reader:
            status = json.loads(reader.readline())
            assert path.stem == "pi-" + status["worker"]
            assert Path(status["cwd"]).is_relative_to(root)
            if command is None:
                return status
            stream.sendall(json.dumps(command).encode() + b"\n")
            return json.loads(reader.readline())


def tool(name, arguments):
    reply = root / str(uuid.uuid4())
    call = json.dumps(dict(name=name, arguments=arguments))
    command = 'exec "$MAESTRO_BIN" agent-tools "$MAESTRO_SOCKET" --call'
    command += f" > {shlex.quote(str(reply))} <<'END'\n{call}\nEND"
    request = dict(type="bash", id=reply.name, command=command, excludeFromContext=True)
    os.write(fifo, json.dumps(request).encode() + b"\n")
    deadline = time.monotonic() + 15
    while not reply.exists() or not reply.read_bytes().endswith(b"\n"):
        assert time.monotonic() < deadline, name
        time.sleep(0.05)
    return json.loads(reply.read_text())


if sys.argv[1] == "--forward":
    forward()

ma = sys.argv[1]
root = Path(os.environ["HOME"]).resolve().parent
assert root.name.startswith("ma-launch.") and Path.cwd() == root / "project"
state = root / "state/maestro"
assert Path(os.environ["XDG_STATE_HOME"]).resolve() == state.parent
assert Path(os.environ["PI_CODING_AGENT_DIR"]).resolve() == root / "pi"
assert json.loads((root / "pi/models.json").read_text())["providers"]["isolated"]["baseUrl"] == "http://127.0.0.1:1/v1"
scope = dict(project=str(Path.cwd()), files=["sample file.txt"],
             models=dict(pi=dict(provider="isolated", id="offline", effort="off")))
test = root / "delegate"
test.mkdir()
program = test / "pi"
program.write_text(f'#!/bin/sh\nexec python3 {shlex.quote(str(Path(__file__).resolve()))} --forward "$@"\n')
program.chmod(0o700)
pipe = test / "input"
os.mkfifo(pipe)
fifo = os.open(pipe, os.O_RDWR)
env = dict(os.environ, PATH=str(test) + ":" + os.environ["PATH"], TEST_PI=shutil.which("pi"),
           MAESTRO_DELEGATION=json.dumps(scope), TMPDIR=str(test), TEST_FIFO=str(pipe))
worker = subprocess.check_output([ma, "new"], env=env, text=True, timeout=15).strip()
parent = state / ("pi-" + worker.removeprefix("worker:") + ".sock")
try:
    model = action(parent)["model"]
    request = str(uuid.uuid4())
    args = dict(agent="pi", task="Review the example.", access="review", files=scope["files"], request=request)
    assert action(parent, {"Prompt": dict(text="Review.", model=model, skill=None)})
    assert action(parent, {"ParentTool": dict(name="delegate", arguments=args)}) is False
    assert "error" in tool("delegate", dict(args, files=["AGENTS.md"]))
    assert tool("delegate", args)["status"] == "submitted"
    assert "error" in tool("delegate", args)
    with sqlite3.connect(state / "state.sqlite3") as db:
        child_id, = db.execute("SELECT child_worker FROM attempts WHERE task=?", (request,)).fetchone()
        child = state / ("pi-" + child_id + ".sock")
        directory = Path(action(child)["cwd"])
        assert directory.parent == test and not (directory / "AGENTS.md").exists()
        assert action(child, "Abort")
        result = tool("collect", dict(request=request))
        assert result["outcome"] == "cancelled" and result["child"]["conversation"] == child_id
        assert not directory.exists() and not child.exists()
        assert tool("acknowledge", dict(attempt=result["attempt"]))["status"] == "delivered"
        assert tool("collect", dict(request=request))["status"] == "delivered"
finally:
    os.close(fifo)
    assert action(parent.with_suffix(".stop"), "stop")
