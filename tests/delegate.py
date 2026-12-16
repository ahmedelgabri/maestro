"""Run inside launch.sh's disposable profile, never against saved sessions."""
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
import time
import uuid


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


def rpc(method, params):
    key = str(uuid.uuid4())
    message = dict(jsonrpc="2.0", id=key, method=method, params=params)
    stream.sendall(json.dumps(message).encode() + b"\n")
    response = json.loads(reader.readline())
    assert response["id"] == key and "error" not in response, method
    return response["result"]


def tool(name, arguments):
    result = rpc("tools/call", dict(name=name, arguments=arguments))
    return json.loads(result["content"][0]["text"])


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
# Pi RPC cannot execute a named MCP tool. Check the real provider declaration
# and open a second stdio client to the same registered server from Pi.
extensions = root / "pi/extensions"
extensions.mkdir(exist_ok=True)
(extensions / "probe.ts").write_text("""
import { spawn } from "node:child_process"
import { createConnection } from "node:net"

export default function (pi) {
    let checked = false
    pi.on("before_provider_request", ({ payload }) => {
        if (checked) return
        checked = true
        const [server] = pi.getMcpServers()
        const tools = payload.tools.map(tool => tool.function.name)
        const channel = createConnection(process.env.TEST_SOCKET)
        const child = process.env.MAESTRO_TASK_WORKER
        const inherited = !!(process.env.MAESTRO_AGENT_TOOLS || process.env.MAESTRO_DELEGATION)
        channel.write(JSON.stringify({ tools, extension: server?.extensionPath, child, inherited }) + "\\n")
        if (child || !server) return channel.end()
        const helper = spawn(server.config.command, server.config.args)
        channel.pipe(helper.stdin)
        helper.stdout.pipe(channel)
    })
}
""")
settings = root / "pi/settings.json"
settings.write_text(json.dumps(dict(json.loads(settings.read_text()), defaultTools=["read"])))
listener = socket.socket(socket.AF_UNIX)
listener.settimeout(10)
listener.bind(str(test / "probe.sock"))
listener.listen()
env = dict(os.environ, MAESTRO_DELEGATION=json.dumps(scope), TMPDIR=str(test),
           TEST_SOCKET=listener.getsockname())
worker = subprocess.check_output([ma, "new"], env=env, text=True, timeout=15).strip()
parent = state / ("pi-" + worker.removeprefix("worker:") + ".sock")
try:
    model = action(parent)["model"]
    assert action(parent, {"Prompt": dict(text="Review.", model=model, skill=None)})
    stream, _ = listener.accept()
    stream.settimeout(15)
    reader = stream.makefile("rb")
    catalog = json.loads(reader.readline())
    assert not catalog["inherited"], "Native agent inherited worker delegation settings"
    names = {"context", "delegate", "inspect", "cancel", "collect"}
    prefix = "mcp__maestro_" + worker.removeprefix("worker:")[:8] + "__"
    assert set(catalog["tools"]) == {"read"} | {prefix + name for name in names}, catalog
    extension = Path(catalog["extension"])
    assert extension.is_file() and extension.parent.stat().st_mode & 0o777 == 0o700
    rpc("initialize", dict(protocolVersion="2025-06-18", capabilities={},
                           clientInfo=dict(name="offline-test", version="1")))
    stream.sendall(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
    assert {t["name"] for t in rpc("tools/list", {})["tools"]} == names
    assert tool("context", {})["delegation"] == dict(scope, edit=False, ask_first=False)
    args = dict(agent="pi", task="Review the example.", access="review",
                files=scope["files"], request_id=str(uuid.uuid4()))
    assert action(parent, {"ParentTool": dict(name="delegate", arguments=args)}) is False
    assert "error" in tool("delegate", dict(args, files=["AGENTS.md"]))
    requests = [args["request_id"], str(uuid.uuid4())]
    for request_id in requests:
        assert tool("delegate", dict(args, request_id=request_id))["status"] == "submitted"
    assert "error" in tool("delegate", args)
    with sqlite3.connect(state / "state.sqlite3") as db:
        children = dict(db.execute(
            "SELECT task,child_worker FROM attempts WHERE parent_worker=?",
            (worker.removeprefix("worker:"),),
        ))
    assert set(children) == set(requests) and len(set(children.values())) == 2
    observed = set()
    for _ in children:
        connection, _ = listener.accept()
        with connection, connection.makefile("rb") as child_reader:
            connection.settimeout(10)
            child_catalog = json.loads(child_reader.readline())
            assert not child_catalog["inherited"]
            assert child_catalog["tools"] == ["read"] and "extension" not in child_catalog
            observed.add(child_catalog["child"])
    assert observed == set(children.values())
    for name in ("inspect", "cancel"):
        assert "error" in tool(name, dict(request_id=str(uuid.uuid4())))
    for request_id, child_id in children.items():
        child = state / ("pi-" + child_id + ".sock")
        directory = Path(action(child)["cwd"])
        assert directory.parent == test and not (directory / "AGENTS.md").exists()
        target = dict(request_id=request_id)
        assert tool("inspect", target) == dict(target, status="running", agent="pi", activity="working")
        assert action(child, "CancelTask") is False
        assert tool("cancel", target)["status"] == "cancellation requested"
        deadline = time.monotonic() + 5
        while tool("inspect", target)["status"] != "pending":
            assert time.monotonic() < deadline
            time.sleep(0.05)
        assert tool("cancel", target) == dict(target, status="pending")
        assert dict(target, status="pending", agent="pi") in tool("context", {})["tasks"]
        result = tool("collect", target)
        assert result["outcome"] == "cancelled" and result["child"]["conversation"] == child_id
        assert not directory.exists() and not child.exists()
        assert result["request_id"] == request_id
        # This separate helper is not the native Pi tool executor. Reading
        # its reply must not confirm delivery to the parent or allow replay.
        assert "next" not in result
        assert tool("collect", target) == dict(target, status="sending")
        with sqlite3.connect(state / "state.sqlite3") as db:
            assert db.execute("SELECT result IS NOT NULL FROM attempts WHERE attempt=?",
                              (result["attempt"],)).fetchone() == (1,)
        assert not any(t["request_id"] == request_id for t in tool("context", {})["tasks"])
    last = str(uuid.uuid4())
    assert tool("delegate", dict(args, request_id=last))["status"] == "submitted"
    connection, _ = listener.accept()
    with connection, connection.makefile("rb") as child_reader:
        orphan = json.loads(child_reader.readline())["child"]
    path = state / ("pi-" + orphan + ".sock")
    original = action(path)
    assert original["state"] == "working"
    reader.close()
    stream.close()
finally:
    listener.close()
    assert action(parent.with_suffix(".stop"), "stop")

# Losing the launching supervisor must not give a new parent ownership.
try:
    with sqlite3.connect(state / "state.sqlite3") as db:
        deadline = time.monotonic() + 5
        while True:
            phase, submitted, result = db.execute(
                "SELECT phase, submitted, result FROM attempts WHERE child_worker=?", (orphan,)
            ).fetchone()
            if phase == "orphaned":
                break
            assert time.monotonic() < deadline, phase
            time.sleep(0.05)
    assert submitted == 1 and result is None
    assert action(path)["pid"] == original["pid"] and action(path, "TaskResult") is False
    listing = subprocess.check_output([ma, "ls"], env=env, text=True)
    assert any(orphan in row and "Parent exited" in row for row in listing.splitlines())
finally:
    assert action(path.with_suffix(".stop"), "stop")
assert not path.exists()
assert not Path(original["cwd"]).exists(), "Orphaned review copy survived confirmed stop"

# The stop reply precedes the supervisor returning and dropping the extension.
deadline = time.monotonic() + 5
while extension.parent.exists():
    assert time.monotonic() < deadline, "Pi extension was not removed"
    time.sleep(0.01)
assert not (root / "pi/mcp.json").exists() and not Path(".pi/mcp.json").exists()
